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

extern crate alloc;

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
        F: FnOnce(&GuestApi) + Send + 'static,
    {
        ExecutionContext::Action(GuestAction::Start(ThreadEntryPoint(Box::new(guest))))
    }
}

/// A "request" made by the guest to the platform, such as a system call.
#[derive(Debug)]
pub enum GuestRequest {
    /// The guest requests the platform to terminate its current thread. No response expected.
    Exit,
}

/// A "response" from the platform to the guest, such as the result of a system call.
#[derive(Debug)]
pub enum PlatformResponse {
}

#[derive(Debug)]
pub enum GuestAction {
    /// The initial entry into a guest thread.
    Start(ThreadEntryPoint),
}

/// Newtype wrapper around a thread's entry point function that implements `Debug`
pub struct ThreadEntryPoint(pub Box<dyn FnOnce(&GuestApi) + Send + 'static>);
impl std::fmt::Debug for ThreadEntryPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ThreadEntryPoint").field(&"FnOnce").finish()
    }
}


/// A handle passed to the guest body, exposing platform-specific facilities to
/// it, such as a syscall primitive.
#[non_exhaustive]
pub struct GuestApi {}

impl GuestApi {
    pub(crate) fn new() -> Self {
        Self {}
    }
}
