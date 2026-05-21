// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! The harness shim: a minimal [`litebox::shim::EnterShim`] /
//! [`litebox::shim::InitThread`] pair that "runs the guest" by invoking the `FnOnce` carried
//! on the [`ExecutionContext`].
//!
//! The bare-minimum scaffold only implements [`EnterShim::init`] meaningfully; the other
//! entry points (`syscall`, `exception`, `interrupt`, `reenter`) all terminate the thread.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;

extern crate alloc;

use litebox::fs::Mode;
use litebox::fs::OFlags;
use litebox::platform::{RawConstPointer, RawMutPointer};
use litebox::shim::{ContinueOperation, EnterShim, ExceptionInfo, InitThread};

use crate::context::{
    ExecutionContext, GuestAction, GuestApi, GuestRequest, PlatformResponse, Syscall,
    SyscallResult, ThreadEntryPoint, UserConstPtr, UserMutPtr,
};
use crate::kernel::HarnessKernel;
use crate::platform::HarnessPlatform;

/// The harness shim, implementing [`EnterShim`].
///
/// The shim is intentionally tiny: it holds an [`Arc<HarnessPlatform>`] (so it
/// can construct a [`GuestApi`] for the guest body when it enters
/// [`EnterShim::init`]) and an [`Arc<HarnessKernel>`] (so it can service guest
/// system calls in [`EnterShim::syscall`]).
pub struct HarnessShim {
    platform: Arc<HarnessPlatform>,
    kernel: Arc<HarnessKernel>,
    /// Reusable kernel-side scratch buffer for `read` syscalls.
    ///
    /// Each guest thread owns a separate [`HarnessShim`] (constructed in
    /// [`HarnessInitThread::init`]), so this [`RefCell`] is effectively
    /// thread-local even though the shim is used through `&self`.
    ///
    /// Reusing a single allocation across syscalls — rather than calling
    /// `vec![0; count]` on every read — is important for tests that try to
    /// surface data races inside [`crate::context::Syscall::Read`]: a fresh
    /// `Vec` allocation goes through the global allocator's mutex, and that
    /// mutex's release/acquire chain establishes happens-before between
    /// otherwise-unrelated guest threads, which can mask genuine races on
    /// the user buffer from Miri's vector-clock-based race detector.
    read_scratch: RefCell<Vec<u8>>,
}

impl EnterShim for HarnessShim {
    type ExecutionContext = ExecutionContext;

    fn init(&self, ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        // Take the `Start` closure out of the context (replacing it with `Exit`) so that we
        // own it and can invoke it. If the action is not `Start`, that's a programmer error
        // — `init` must only be called once, on a freshly constructed context.
        let owned_ctx = core::mem::replace(ctx, ExecutionContext::Request(GuestRequest::Exit));

        let ExecutionContext::Action(GuestAction::Start(ThreadEntryPoint(body))) = owned_ctx else {
            panic!("Initial ExecutionContext must be GuestAction::Start, not {owned_ctx:?}");
        };

        // `self` (a `&HarnessShim`) coerces to the `&dyn EnterShim` that
        // `GuestApi` needs to dispatch syscalls. The lifetime of `&self` is
        // the duration of this call, which is exactly the duration of the
        // guest body invocation — perfect.
        let api = GuestApi::new(
            Arc::clone(&self.platform),
            self as &dyn EnterShim<ExecutionContext = ExecutionContext>,
            Arc::clone(&self.kernel),
        );
        body(&api);

        ContinueOperation::Terminate
    }

    fn syscall(&self, ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        let result = match ctx {
            ExecutionContext::Request(GuestRequest::Syscall(s)) => self.dispatch_syscall(s),
            other => panic!("HarnessShim::syscall called with non-Syscall context: {other:?}"),
        };
        *ctx = ExecutionContext::Response(PlatformResponse::Syscall(result));
        ContinueOperation::Resume
    }

    fn exception(
        &self,
        _ctx: &mut Self::ExecutionContext,
        _info: &ExceptionInfo,
    ) -> ContinueOperation {
        ContinueOperation::Terminate
    }

    fn interrupt(&self, _ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        ContinueOperation::Terminate
    }
}

impl HarnessShim {
    /// Translate a [`Syscall`] request into a kernel call, dereferencing
    /// guest pointers through the harness platform's
    /// [`RawConstPointer`]/[`RawMutPointer`] APIs (exactly the same way
    /// `litebox_shim_linux` does it).
    fn dispatch_syscall(&self, syscall: &Syscall) -> SyscallResult {
        match *syscall {
            Syscall::Openat {
                dirfd,
                pathname,
                flags,
                mode,
            } => SyscallResult::Openat(self.do_openat(dirfd, pathname, flags, mode)),
            Syscall::Close { fd } => SyscallResult::Close(self.kernel.close(fd)),
            Syscall::Read { fd, buf, count } => SyscallResult::Read(self.do_read(fd, buf, count)),
            Syscall::Write { fd, buf, count } => {
                SyscallResult::Write(self.do_write(fd, buf, count))
            }
        }
    }

    fn do_openat(
        &self,
        _dirfd: i32,
        pathname: UserConstPtr<i8>,
        flags: OFlags,
        mode: Mode,
    ) -> Result<i32, litebox::fs::errors::OpenError> {
        // Mirrors `litebox_shim_linux`'s openat handling: recover the
        // NUL-terminated guest string via `to_cstring()`.
        let c_path = pathname
            .get()
            .to_cstring()
            .expect("HarnessShim::do_openat: invalid pathname pointer");
        let path = c_path
            .to_str()
            .expect("HarnessShim::do_openat: path is not valid UTF-8");
        // `_dirfd` is currently ignored: the in-memory FS only supports
        // absolute paths in this harness. A future change can implement
        // AT_FDCWD-relative resolution.
        self.kernel.open(path, flags, mode)
    }

    fn do_read(
        &self,
        fd: i32,
        buf: UserMutPtr<u8>,
        count: usize,
    ) -> Result<usize, litebox::fs::errors::ReadError> {
        // Read into a per-thread reusable scratch buffer (sized up on demand),
        // then copy out via `RawMutPointer::copy_from_slice` — same shape as
        // `litebox_shim_linux`'s `Read` dispatch.
        //
        // Reusing the buffer (rather than `vec![0; count]` per call) keeps
        // this path free of global allocator traffic during the read, which
        // matters for tests that race two threads through `read()` on
        // overlapping user buffers: without reuse, the allocator's mutex
        // would establish happens-before between consecutive reads and hide
        // the real race on the user buffer from Miri.
        let mut scratch = self.read_scratch.borrow_mut();
        if scratch.len() < count {
            scratch.resize(count, 0);
        }
        let n = self.kernel.read(fd, &mut scratch[..count])?;
        if n > 0 {
            buf.get()
                .copy_from_slice(0, &scratch[..n])
                .expect("HarnessShim::do_read: invalid buffer pointer");
        }
        Ok(n)
    }

    fn do_write(
        &self,
        fd: i32,
        buf: UserConstPtr<u8>,
        count: usize,
    ) -> Result<usize, litebox::fs::errors::WriteError> {
        // Mirror `litebox_shim_linux`'s `Write` dispatch: copy the guest
        // buffer in via `RawConstPointer::to_owned_slice`.
        let bytes = buf
            .get()
            .to_owned_slice(count)
            .expect("HarnessShim::do_write: invalid buffer pointer");
        self.kernel.write(fd, &bytes)
    }
}

/// The harness [`InitThread`].
///
/// Carries an [`Arc<HarnessPlatform>`] and an [`Arc<HarnessKernel>`], which it
/// hands off to the [`HarnessShim`] it constructs in [`InitThread::init`]. This
/// is how those references reach the guest body via [`GuestApi`].
pub struct HarnessInitThread {
    pub(crate) platform: Arc<HarnessPlatform>,
    pub(crate) kernel: Arc<HarnessKernel>,
}

impl InitThread for HarnessInitThread {
    type ExecutionContext = ExecutionContext;

    fn init(self: Box<Self>) -> Box<dyn EnterShim<ExecutionContext = Self::ExecutionContext>> {
        Box::new(HarnessShim {
            platform: self.platform,
            kernel: self.kernel,
            read_scratch: RefCell::new(Vec::new()),
        })
    }
}
