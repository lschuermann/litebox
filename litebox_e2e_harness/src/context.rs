// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Execution context types moved between the harness shim and the harness platform.
//!
//! Where a real shim/platform pair moves a register-bank style [`ExecutionContext`] across
//! the boundary (see e.g. `litebox_common_linux::PtRegs`), the harness instead uses ordinary
//! Rust types. This keeps every step of the round trip interpretable by Miri.

use alloc::boxed::Box;

extern crate alloc;

/// The harness execution context.
///
/// This stands in for a register file in a real shim/platform pair. It is moved through
/// [`litebox::shim::EnterShim`] entry points and carries a [`GuestAction`] describing what
/// the platform is asking the shim to do next.
pub struct ExecutionContext {
    /// What the platform is asking the shim to do on this entry.
    pub action: GuestAction,
}

impl ExecutionContext {
    /// Convenience constructor for an initial "start the guest" context.
    pub fn start<F>(guest: F) -> Self
    where
        F: FnOnce(&GuestApi) + Send + 'static,
    {
        Self {
            action: GuestAction::Start(Box::new(guest)),
        }
    }
}

/// The action the platform is requesting from the shim on a given [`ExecutionContext`].
///
/// Today this is intentionally minimal: only [`GuestAction::Start`] (the initial entry into a
/// thread) and [`GuestAction::Exit`] (the guest body returned) are modeled. Additional
/// variants (e.g., for syscalls, exceptions, interrupts) will be added as the harness grows.
pub enum GuestAction {
    /// The initial entry into a guest thread: the shim should run this closure inline as the
    /// "guest body". The shim moves this variant out of the [`ExecutionContext`] and replaces
    /// it with [`GuestAction::Exit`] before invoking it.
    Start(Box<dyn FnOnce(&GuestApi) + Send + 'static>),
    /// The guest body returned. The platform may tear the thread down.
    Exit,
}

/// A handle passed to the guest body, exposing harness-internal facilities to it.
///
/// At present this is intentionally empty; future work will grow it with mock "syscalls"
/// that re-enter the shim from inside the guest body.
#[non_exhaustive]
pub struct GuestApi {}

impl GuestApi {
    pub(crate) fn new() -> Self {
        Self {}
    }
}
