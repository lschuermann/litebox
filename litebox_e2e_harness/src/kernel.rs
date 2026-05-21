// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! "Kernel"-side state for the harness.
//!
//! The harness combines the shim and platform into a single crate, but it is
//! useful to keep the *guest-facing* state that a real shim would own (e.g.,
//! file descriptor tables, an in-memory file system) separate from the
//! *platform*-owned state (e.g., thread join handles, the `&'static` reference
//! handed to [`litebox::LiteBox`]).
//!
//! [`HarnessKernel`] is that "kernel" half: it owns the
//! [`litebox::fs::in_mem::FileSystem`] instance for the harness, plus a small
//! integer-keyed file descriptor table that maps Linux-like `i32` fds to
//! LiteBox [`TypedFd`]s. It is wrapped in an [`Arc`] so that every guest
//! thread shares the same kernel state (the harness models a single process
//! with multiple threads).

use alloc::sync::Arc;
use std::collections::HashMap;
use std::sync::Mutex;

extern crate alloc;

use litebox::LiteBox;
use litebox::fd::TypedFd;
use litebox::fs::errors::{CloseError, OpenError, ReadError, WriteError};
use litebox::fs::{FileSystem as _, Mode, OFlags, in_mem};

use crate::platform::HarnessPlatform;

/// The kernel-side state of the harness.
///
/// Holds a single in-memory file system instance and an integer-keyed fd
/// table. Construct once via [`Self::new`] from [`crate::HarnessRunner::new`];
/// the resulting [`Arc<HarnessKernel>`] is threaded through every
/// [`crate::shim::HarnessShim`] / [`crate::GuestApi`] so all guest threads
/// share the same view of the filesystem.
pub struct HarnessKernel {
    /// The in-memory file system backing all guest file I/O.
    ///
    /// Initialized once under root privileges (e.g., to create `/tmp`) and
    /// then accessed exclusively via `&self` methods, which is safe to share
    /// across threads.
    fs: in_mem::FileSystem<HarnessPlatform>,
    /// Maps the integer fd values handed to the guest to the LiteBox-internal
    /// [`TypedFd`] tokens that actually own the underlying file.
    ///
    /// Behind a [`Mutex`] because guest threads may concurrently open/close
    /// fds. The table itself is intentionally small and the critical sections
    /// are short, so a plain mutex is sufficient for the harness.
    fd_table: Mutex<FdTable>,
}

/// Integer fd table: maps an `i32` fd to the underlying [`TypedFd`].
struct FdTable {
    entries: HashMap<i32, TypedFd<in_mem::FileSystem<HarnessPlatform>>>,
    /// Monotonically increasing fd allocator. Fds 0/1/2 are reserved for
    /// stdio (even though the harness does not currently model them), so we
    /// start handing out fds at 3 — same convention as Linux.
    next_fd: i32,
}

impl HarnessKernel {
    /// Construct a new kernel for `litebox`.
    ///
    /// Creates the in-memory file system, then briefly takes root privileges
    /// to seed a permissive `/tmp` directory so guest threads (running as the
    /// default uid=1000) have somewhere to create files.
    pub(crate) fn new(litebox: &LiteBox<HarnessPlatform>) -> Arc<Self> {
        let mut fs = in_mem::FileSystem::new(litebox);
        fs.with_root_privileges(|fs| {
            fs.mkdir("/tmp", Mode::RWXU | Mode::RWXG | Mode::RWXO)
                .expect("failed to seed /tmp in harness kernel");
        });
        Arc::new(Self {
            fs,
            fd_table: Mutex::new(FdTable {
                entries: HashMap::new(),
                next_fd: 3,
            }),
        })
    }

    /// Open a file at `path` with `flags` and `mode`, returning a fresh
    /// integer fd on success.
    pub(crate) fn open(&self, path: &str, flags: OFlags, mode: Mode) -> Result<i32, OpenError> {
        let typed_fd = self.fs.open(path, flags, mode)?;
        let mut table = self.fd_table.lock().unwrap();
        let fd = table.next_fd;
        table.next_fd = table
            .next_fd
            .checked_add(1)
            .expect("HarnessKernel ran out of fds");
        let prev = table.entries.insert(fd, typed_fd);
        debug_assert!(prev.is_none(), "fd allocator handed out a duplicate fd");
        Ok(fd)
    }

    /// Close the integer fd `fd`. Panics if `fd` is not in the table — a
    /// real shim would map this to `EBADF`, but for the bare-minimum scaffold
    /// we treat it as a programmer error.
    pub(crate) fn close(&self, fd: i32) -> Result<(), CloseError> {
        let typed_fd = self
            .fd_table
            .lock()
            .unwrap()
            .entries
            .remove(&fd)
            .unwrap_or_else(|| panic!("HarnessKernel::close: unknown fd {fd}"));
        self.fs.close(&typed_fd)
    }

    /// Read up to `buf.len()` bytes from `fd` into `buf`.
    pub(crate) fn read(&self, fd: i32, buf: &mut [u8]) -> Result<usize, ReadError> {
        let table = self.fd_table.lock().unwrap();
        let typed_fd = table
            .entries
            .get(&fd)
            .unwrap_or_else(|| panic!("HarnessKernel::read: unknown fd {fd}"));
        self.fs.read(typed_fd, buf, None)
    }

    /// Write `buf` to `fd`.
    pub(crate) fn write(&self, fd: i32, buf: &[u8]) -> Result<usize, WriteError> {
        let table = self.fd_table.lock().unwrap();
        let typed_fd = table
            .entries
            .get(&fd)
            .unwrap_or_else(|| panic!("HarnessKernel::write: unknown fd {fd}"));
        self.fs.write(typed_fd, buf, None)
    }
}
