// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Execution context types moved between the e2e harness [`shim`] and [`platform`].
//!
//! Where a real shim/platform pair moves a register-bank style
//! [`ExecutionContext`] across the boundary (see e.g.
//! `litebox_common_linux::PtRegs`), the harness instead uses ordinary Rust
//! types. This allows us to model the behavior of real shims / platforms, while
//! keeping everything in the Rust Abstract Machine and interpretable by Miri.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::marker::PhantomData;
use std::sync::Mutex;

extern crate alloc;

use litebox::fs::{
    Mode, OFlags,
    errors::{CloseError, OpenError, ReadError, WriteError},
};
use litebox::platform::trivial_providers::{TransparentConstPtr, TransparentMutPtr};
use litebox::platform::{RawConstPointer, RawPointerProvider};
use litebox::shim::EnterShim;

use crate::platform::HarnessPlatform;

/// Special `dirfd` value indicating that relative `openat(2)` paths should be
/// resolved against the calling thread's current working directory.
///
/// Mirrors `litebox_common_linux::AT_FDCWD` / `libc::AT_FDCWD`.
pub const AT_FDCWD: i32 = -100;

/// A newtype wrapper around a guest-space raw pointer that conditionally
/// implements [`Send`]/[`Sync`] based on the pointee type `T`.
///
/// The harness's [`HarnessPlatform`] exposes
/// [`TransparentConstPtr`]/[`TransparentMutPtr`] as its raw pointer types.
/// Those types carry only an exposed-provenance address (a `usize`) but also
/// include a `PhantomData<*const T>` / `PhantomData<*mut T>` to track the
/// pointee, which makes them `!Send + !Sync` by default. That's the right
/// default for an in-process pointer, but the harness moves
/// [`ExecutionContext`]s (and so [`Syscall`]s) across thread boundaries — the
/// address itself is fine to send; pointee access on the receiving side is
/// what should be gated on `T: Send/Sync`.
///
/// `UserPtr` re-asserts that contract: it is `Send` iff `T: Send`, and `Sync`
/// iff `T: Sync`, regardless of the underlying pointer type `P`.
#[repr(transparent)]
pub struct UserPtr<P, T: ?Sized> {
    inner: P,
    _phantom: PhantomData<fn() -> T>,
}

impl<P: Copy, T: ?Sized> Clone for UserPtr<P, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<P: Copy, T: ?Sized> Copy for UserPtr<P, T> {}

impl<P: core::fmt::Debug, T: ?Sized> core::fmt::Debug for UserPtr<P, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("UserPtr").field(&self.inner).finish()
    }
}

// SAFETY: `UserPtr` stores only a guest address; sending it across threads is
// safe whenever sending the pointee is safe. Dereferencing on the receiving
// thread is gated by the usual `T: Send`/`T: Sync` constraints, which are
// re-imposed here.
unsafe impl<P, T: Send + ?Sized> Send for UserPtr<P, T> {}
unsafe impl<P, T: Sync + ?Sized> Sync for UserPtr<P, T> {}

impl<P, T: ?Sized> UserPtr<P, T> {
    pub const fn new(inner: P) -> Self {
        Self {
            inner,
            _phantom: PhantomData,
        }
    }

    pub fn into_inner(self) -> P {
        self.inner
    }
}

impl<P: Copy, T: ?Sized> UserPtr<P, T> {
    pub fn get(self) -> P {
        self.inner
    }
}

/// Read-only guest pointer, mirroring the
/// `<Platform as RawPointerProvider>::RawConstPointer<T>` alias used by
/// `litebox_shim_linux` (and `litebox_common_linux::SyscallRequest`).
pub type UserConstPtr<T> = UserPtr<<HarnessPlatform as RawPointerProvider>::RawConstPointer<T>, T>;
/// Writable guest pointer, mirroring the
/// `<Platform as RawPointerProvider>::RawMutPointer<T>` alias used by
/// `litebox_shim_linux`.
pub type UserMutPtr<T> = UserPtr<<HarnessPlatform as RawPointerProvider>::RawMutPointer<T>, T>;

/// The harness execution context.
///
/// This substitutes a register file in a real shim/platform pair.
///
/// It models interactions between the host platform and guests through a series
/// of request/response pairs (e.g., a syscall is a request, a syscall return
/// value is a response).
#[derive(Debug)]
pub enum ExecutionContext {
    /// A request by the guest facing the platform.
    Request(GuestRequest),
    /// A response by the platform towards the guest.
    Response(PlatformResponse),
    /// An action to be taken by the guest, requested from the platform (e.g., signal handler, etc.).
    Action(GuestAction),
}

impl ExecutionContext {
    /// Initial response to the guest, to kick off the state machine.
    pub fn start<F>(guest: F) -> Self
    where
        F: for<'a> FnOnce(&GuestApi<'a>) + Send + 'static,
    {
        ExecutionContext::Action(GuestAction::Start(ThreadEntryPoint(Box::new(guest))))
    }
}

/// A "request" made by the guest to the platform, such as a system call.
#[derive(Debug)]
pub enum GuestRequest {
    /// The guest requests the platform to terminate its current thread. No response expected.
    Exit,
    /// The guest requests the platform to spawn a new thread running
    /// `new_thread_fun`.
    ///
    /// The closure is held behind a [`Mutex<Option<_>>`] for two reasons:
    /// - [`litebox::platform::ThreadProvider::spawn_thread`] takes the parent
    ///   context by shared reference, so the platform cannot move the closure
    ///   out through a `&mut`-style API; interior mutability is required.
    /// - `Mutex` (rather than [`core::cell::Cell`]/[`core::cell::RefCell`])
    ///   keeps [`ExecutionContext`] `Sync`, which matches the trait contract
    ///   and is robust to the context ever being shared across threads.
    ///
    /// The contained `Option` must be `Some` when the request is dispatched and
    /// is taken (set to `None`) by the platform exactly once.
    SpawnThread {
        new_thread_fun: Mutex<Option<ThreadEntryPoint>>,
    },
    /// The guest is making a Linux-like system call.
    ///
    /// The shim handles this in [`EnterShim::syscall`] and writes the result
    /// back into the same [`ExecutionContext`] as
    /// [`ExecutionContext::Response`].
    Syscall(Syscall),
}

/// A Linux-like system call request.
///
/// The variants mirror the shape of
/// [`litebox_common_linux::SyscallRequest`](https://docs.rs/litebox_common_linux):
/// pointers are carried as the harness platform's typed raw-pointer types
/// (wrapped in [`UserPtr`] so the request remains `Send`/`Sync` across guest
/// threads), not as bare `usize` addresses. This lets the harness serve as a
/// soundness stand-in for real shims like `litebox_shim_linux`.
#[derive(Debug)]
pub enum Syscall {
    /// `openat(dirfd, pathname, flags, mode)`. `pathname` points at a
    /// NUL-terminated byte string in guest memory.
    Openat {
        dirfd: i32,
        pathname: UserConstPtr<i8>,
        flags: OFlags,
        mode: Mode,
    },
    /// `close(fd)`.
    Close { fd: i32 },
    /// `read(fd, buf, count)`.
    Read {
        fd: i32,
        buf: UserMutPtr<u8>,
        count: usize,
    },
    /// `write(fd, buf, count)`.
    Write {
        fd: i32,
        buf: UserConstPtr<u8>,
        count: usize,
    },
}

/// A "response" from the platform to the guest, such as the result of a system call.
#[derive(Debug)]
pub enum PlatformResponse {
    /// The result of a [`GuestRequest::Syscall`].
    Syscall(SyscallResult),
}

/// The result of a [`Syscall`], mirroring its variants.
#[derive(Debug)]
pub enum SyscallResult {
    Openat(Result<i32, OpenError>),
    Close(Result<(), CloseError>),
    Read(Result<usize, ReadError>),
    Write(Result<usize, WriteError>),
}

#[derive(Debug)]
pub enum GuestAction {
    /// The initial entry into a guest thread.
    Start(ThreadEntryPoint),
}

/// Newtype wrapper around a thread's entry point function that implements `Debug`
///
/// The body accepts a `&GuestApi<'a>` for any lifetime `'a` (HRTB). This is
/// required because each spawned guest thread builds its own [`GuestApi`] that
/// borrows from a thread-local [`crate::shim::HarnessShim`] (so its lifetime
/// is not knowable at the point the body was constructed).
pub struct ThreadEntryPoint(pub Box<dyn for<'a> FnOnce(&GuestApi<'a>) + Send + 'static>);
impl std::fmt::Debug for ThreadEntryPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ThreadEntryPoint").field(&"FnOnce").finish()
    }
}

/// A handle passed to the guest thread, exposing platform-specific facilities
/// to it, such as a syscall primitive.
///
/// `GuestApi` borrows the per-thread [`crate::shim::HarnessShim`] via a
/// `&dyn EnterShim`, which is what lets it dispatch system calls through
/// [`EnterShim::syscall`] — the same path a real shim would handle them on.
///
/// The lifetime `'shim` is the lifetime of that borrow; in practice it is the
/// lifetime of the `&self` in [`EnterShim::init`], i.e. the duration of a
/// single guest thread's execution.
pub struct GuestApi<'shim> {
    /// Reference to the harness platform, for performing actions such as
    /// spawning threads.
    ///
    /// A strong reference keeps the platform allocation alive for as long as
    /// the guest function (and any thread it lives on) is running. Once all
    /// guest threads have exited, the Arc refcount should drop back to 1.
    platform: Arc<HarnessPlatform>,
    /// The shim hosting the current guest thread, used to dispatch syscalls.
    shim: &'shim (dyn EnterShim<ExecutionContext = ExecutionContext> + 'shim),
    /// Kernel state shared across guest threads, propagated to children on
    /// [`Self::spawn_thread`].
    kernel: Arc<crate::kernel::HarnessKernel>,
}

impl<'shim> GuestApi<'shim> {
    pub(crate) fn new(
        platform: Arc<HarnessPlatform>,
        shim: &'shim (dyn EnterShim<ExecutionContext = ExecutionContext> + 'shim),
        kernel: Arc<crate::kernel::HarnessKernel>,
    ) -> Self {
        Self {
            platform,
            shim,
            kernel,
        }
    }

    /// Spawn a new guest thread that will run `fun`.
    ///
    /// This routes through [`litebox::platform::ThreadProvider::spawn_thread`],
    /// mirroring the path a real shim would take when handling a
    /// `clone(2)`-style syscall: we build a parent-style
    /// [`ExecutionContext::Request`] carrying the new thread's closure and hand
    /// it to the platform, which extracts the closure and spawns the thread.
    ///
    /// Returns once the platform has successfully spawned the OS thread; the
    /// new thread runs concurrently. All threads spawned this way are joined by
    /// [`crate::HarnessRunner::run`] before it returns.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`std::io::Error`] if the OS thread could not be
    /// spawned.
    pub fn spawn_thread<F>(&self, fun: F) -> Result<(), std::io::Error>
    where
        F: for<'a> FnOnce(&GuestApi<'a>) + Send + 'static,
    {
        use litebox::platform::ThreadProvider;

        let parent_ctx = ExecutionContext::Request(GuestRequest::SpawnThread {
            new_thread_fun: Mutex::new(Some(ThreadEntryPoint(Box::new(fun)))),
        });
        let init_thread: Box<dyn litebox::shim::InitThread<ExecutionContext = ExecutionContext>> =
            Box::new(crate::shim::HarnessInitThread {
                platform: Arc::clone(&self.platform),
                kernel: Arc::clone(&self.kernel),
            });

        // TODO: audit this safety doc after reasoning about safety of spawn_thread
        //
        // SAFETY: `parent_ctx` is fully initialized above and well-formed for
        // the harness platform's contract: the `SpawnThread` request's
        // `new_thread_fun` slot contains `Some(_)`.
        unsafe { self.platform.spawn_thread(&parent_ctx, init_thread) }
    }

    /// `openat(AT_FDCWD, path, flags, mode)` — issue an `Openat` system call.
    ///
    /// `path` must point to a NUL-terminated byte string in guest memory,
    /// matching the way a real Linux `openat(2)` syscall receives its
    /// `pathname` argument. The shim recovers it via
    /// [`RawConstPointer::to_cstring`].
    ///
    /// # Panics
    ///
    /// Panics if the shim produces an unexpected response variant, which
    /// would be a harness-internal bug.
    pub fn open(&self, path: *const u8, flags: OFlags, mode: Mode) -> Result<i32, OpenError> {
        let pathname = UserConstPtr::<i8>::new(TransparentConstPtr::<i8>::from_usize(
            path.expose_provenance(),
        ));
        match self.syscall(Syscall::Openat {
            dirfd: AT_FDCWD,
            pathname,
            flags,
            mode,
        }) {
            SyscallResult::Openat(r) => r,
            other => panic!("expected SyscallResult::Openat, got {other:?}"),
        }
    }

    /// `close(fd)` — issue a `Close` system call.
    ///
    /// # Panics
    ///
    /// Panics if the shim produces an unexpected response variant, which
    /// would be a harness-internal bug.
    pub fn close(&self, fd: i32) -> Result<(), CloseError> {
        match self.syscall(Syscall::Close { fd }) {
            SyscallResult::Close(r) => r,
            other => panic!("expected SyscallResult::Close, got {other:?}"),
        }
    }

    /// `read(fd, buf, count)` — issue a `Read` system call.
    ///
    /// `buf` must point to at least `count` writable bytes. Taking a raw
    /// pointer/length pair (rather than a `&mut [u8]`) lets guest threads
    /// share buffers under their own synchronization discipline, which is
    /// useful for exercising race conditions inside the LiteBox core.
    ///
    /// # Panics
    ///
    /// Panics if the shim produces an unexpected response variant, which
    /// would be a harness-internal bug.
    pub fn read(&self, fd: i32, buf: *mut u8, count: usize) -> Result<usize, ReadError> {
        let buf =
            UserMutPtr::<u8>::new(TransparentMutPtr::<u8>::from_usize(buf.expose_provenance()));
        match self.syscall(Syscall::Read { fd, buf, count }) {
            SyscallResult::Read(r) => r,
            other => panic!("expected SyscallResult::Read, got {other:?}"),
        }
    }

    /// `write(fd, buf, count)` — issue a `Write` system call.
    ///
    /// `buf` must point to at least `count` readable bytes. Taking a raw
    /// pointer/length pair (rather than a `&[u8]`) lets guest threads share
    /// buffers under their own synchronization discipline, which is useful
    /// for exercising race conditions inside the LiteBox core.
    ///
    /// # Panics
    ///
    /// Panics if the shim produces an unexpected response variant, which
    /// would be a harness-internal bug.
    pub fn write(&self, fd: i32, buf: *const u8, count: usize) -> Result<usize, WriteError> {
        let buf = UserConstPtr::<u8>::new(TransparentConstPtr::<u8>::from_usize(
            buf.expose_provenance(),
        ));
        match self.syscall(Syscall::Write { fd, buf, count }) {
            SyscallResult::Write(r) => r,
            other => panic!("expected SyscallResult::Write, got {other:?}"),
        }
    }

    /// Common syscall plumbing: build a `Request`, hand it to the shim, and
    /// destructure the `Response`.
    fn syscall(&self, syscall: Syscall) -> SyscallResult {
        let mut ctx = ExecutionContext::Request(GuestRequest::Syscall(syscall));
        let _continue = self.shim.syscall(&mut ctx);
        match ctx {
            ExecutionContext::Response(PlatformResponse::Syscall(result)) => result,
            other => panic!("shim did not produce a Syscall response, got {other:?}"),
        }
    }
}
