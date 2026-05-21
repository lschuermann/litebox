// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! The harness shim: a minimal [`litebox::shim::EnterShim`] /
//! [`litebox::shim::InitThread`] pair that "runs the guest" by invoking the `FnOnce` carried
//! on the [`ExecutionContext`].
//!
//! The bare-minimum scaffold only implements [`EnterShim::init`] meaningfully; the other
//! entry points (`syscall`, `exception`, `interrupt`, `reenter`) all terminate the thread.

use alloc::boxed::Box;

extern crate alloc;

use litebox::shim::{ContinueOperation, EnterShim, InitThread};

use crate::context::{ExecutionContext, GuestAction, GuestApi};

/// The harness shim, implementing [`EnterShim`].
///
/// The shim is intentionally tiny: it has no per-thread state for the initial scaffold.
/// Future iterations will likely grow per-thread state (e.g., file descriptor tables) here.
pub struct HarnessShim;

impl EnterShim for HarnessShim {
    type ExecutionContext = ExecutionContext;

    fn init(&self, ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        // Take the `Start` closure out of the context (replacing it with `Exit`) so that we
        // own it and can invoke it. If the action is not `Start`, that's a programmer error
        // — `init` must only be called once, on a freshly constructed context.
        let action = core::mem::replace(&mut ctx.action, GuestAction::Exit);
        match action {
            GuestAction::Start(body) => {
                let api = GuestApi::new();
                body(&api);
                ContinueOperation::Terminate
            }
            GuestAction::Exit => {
                panic!("HarnessShim::init called on an ExecutionContext that has already exited");
            }
        }
    }

    fn syscall(&self, _ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        // The bare-minimum scaffold does not model guest syscalls yet.
        ContinueOperation::Terminate
    }

    fn exception(
        &self,
        _ctx: &mut Self::ExecutionContext,
        _info: &litebox::shim::ExceptionInfo,
    ) -> ContinueOperation {
        ContinueOperation::Terminate
    }

    fn interrupt(&self, _ctx: &mut Self::ExecutionContext) -> ContinueOperation {
        ContinueOperation::Terminate
    }
}

/// The harness [`InitThread`].
///
/// `init` returns a fresh [`HarnessShim`] on the new thread; the harness does not (yet)
/// require any per-thread setup such as TLS registration.
pub struct HarnessInitThread;

impl InitThread for HarnessInitThread {
    type ExecutionContext = ExecutionContext;

    fn init(self: Box<Self>) -> Box<dyn EnterShim<ExecutionContext = Self::ExecutionContext>> {
        Box::new(HarnessShim)
    }
}
