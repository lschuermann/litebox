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

use litebox::shim::{ContinueOperation, EnterShim, InitThread};

use crate::context::{ExecutionContext, GuestAction, GuestApi, GuestRequest, ThreadEntryPoint};
use crate::platform::HarnessPlatform;

/// The harness shim, implementing [`EnterShim`].
///
/// The shim is intentionally tiny: it holds an [`Arc<HarnessPlatform>`] so it
/// can construct a [`GuestApi`] for the guest body when it enters
/// [`EnterShim::init`].
pub struct HarnessShim {
    platform: Arc<HarnessPlatform>,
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

        let api = GuestApi::new(Arc::clone(&self.platform));
        body(&api);

        ContinueOperation::Terminate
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
/// Carries an [`Arc<HarnessPlatform>`] which it hands off to the
/// [`HarnessShim`] it constructs in [`InitThread::init`]. This is how the
/// platform reference reaches the guest body via [`GuestApi`].
pub struct HarnessInitThread {
    pub(crate) platform: Arc<HarnessPlatform>,
}

impl InitThread for HarnessInitThread {
    type ExecutionContext = ExecutionContext;

    fn init(self: Box<Self>) -> Box<dyn EnterShim<ExecutionContext = Self::ExecutionContext>> {
        Box::new(HarnessShim {
            platform: self.platform,
        })
    }
}
