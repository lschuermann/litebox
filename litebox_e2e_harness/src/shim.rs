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

extern crate alloc;

use litebox::fs::Mode;
use litebox::fs::OFlags;
use litebox::platform::trivial_providers::{TransparentConstPtr, TransparentMutPtr};
use litebox::platform::{RawConstPointer, RawMutPointer};
use litebox::shim::{ContinueOperation, EnterShim, ExceptionInfo, InitThread};

use crate::context::{
    ExecutionContext, GuestAction, GuestApi, GuestRequest, PlatformResponse, Syscall,
    SyscallResult, ThreadEntryPoint,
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
    /// Translate a [`Syscall`] request into a kernel call, wrapping raw
    /// guest pointers in [`TransparentConstPtr`] / [`TransparentMutPtr`] (the
    /// pointer types the harness platform advertises via
    /// [`litebox::platform::RawPointerProvider`]) before dereferencing them.
    fn dispatch_syscall(&self, syscall: &Syscall) -> SyscallResult {
        match *syscall {
            Syscall::Open {
                path_addr,
                path_len,
                flags,
                mode,
            } => SyscallResult::Open(self.do_open(path_addr, path_len, flags, mode)),
            Syscall::Close { fd } => SyscallResult::Close(self.kernel.close(fd)),
            Syscall::Read { fd, buf_addr, len } => {
                SyscallResult::Read(self.do_read(fd, buf_addr, len))
            }
            Syscall::Write { fd, buf_addr, len } => {
                SyscallResult::Write(self.do_write(fd, buf_addr, len))
            }
        }
    }

    fn do_open(
        &self,
        path_addr: usize,
        path_len: usize,
        flags: OFlags,
        mode: Mode,
    ) -> Result<i32, litebox::fs::errors::OpenError> {
        let ptr = TransparentConstPtr::<u8>::from_usize(path_addr);
        let bytes = ptr
            .to_owned_slice(path_len)
            .expect("HarnessShim::do_open: invalid path pointer");
        let path =
            core::str::from_utf8(&bytes).expect("HarnessShim::do_open: path is not valid UTF-8");
        self.kernel.open(path, flags, mode)
    }

    fn do_read(
        &self,
        fd: i32,
        buf_addr: usize,
        len: usize,
    ) -> Result<usize, litebox::fs::errors::ReadError> {
        // Read into a kernel-owned buffer first, then copy out to the guest
        // pointer. This mirrors a typical OS kernel read path (no direct
        // access to user memory) and avoids the deprecated
        // `mutate_subslice_with` API on `RawMutPointer`.
        let mut kbuf = alloc::vec![0u8; len];
        let n = self.kernel.read(fd, &mut kbuf)?;
        if n > 0 {
            let ptr = TransparentMutPtr::<u8>::from_usize(buf_addr);
            ptr.copy_from_slice(0, &kbuf[..n])
                .expect("HarnessShim::do_read: invalid buffer pointer");
        }
        Ok(n)
    }

    fn do_write(
        &self,
        fd: i32,
        buf_addr: usize,
        len: usize,
    ) -> Result<usize, litebox::fs::errors::WriteError> {
        let ptr = TransparentConstPtr::<u8>::from_usize(buf_addr);
        let bytes = ptr
            .to_owned_slice(len)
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
        })
    }
}
