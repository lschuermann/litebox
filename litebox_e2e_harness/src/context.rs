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
use std::sync::Mutex;

extern crate alloc;

use crate::platform::HarnessPlatform;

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
}

/// A "response" from the platform to the guest, such as the result of a system call.
#[derive(Debug)]
pub enum PlatformResponse {}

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

/// A handle passed to the guest thread, exposing platform-specific facilities
/// to it, such as a syscall primitive.
pub struct GuestApi {
    /// Reference to the harness platform, for performing actions such as
    /// spawning threads.
    ///
    /// A strong reference keeps the platform allocation alive for as long as
    /// the guest function (and any thread it lives on) is running. Once all
    /// guest threads have exited, the Arc refcount should drop back to 1.
    platform: Arc<HarnessPlatform>,
}

impl GuestApi {
    pub(crate) fn new(platform: Arc<HarnessPlatform>) -> Self {
        Self { platform }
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
        F: FnOnce(&GuestApi) + Send + 'static,
    {
        use litebox::platform::ThreadProvider;

        let parent_ctx = ExecutionContext::Request(GuestRequest::SpawnThread {
            new_thread_fun: Mutex::new(Some(ThreadEntryPoint(Box::new(fun)))),
        });
        let init_thread: Box<dyn litebox::shim::InitThread<ExecutionContext = ExecutionContext>> =
            Box::new(crate::shim::HarnessInitThread {
                platform: Arc::clone(&self.platform),
            });

        // TODO: audit this safety doc after reasoning about safety of spawn_thread
        //
        // SAFETY: `parent_ctx` is fully initialized above and well-formed for
        // the harness platform's contract: the `SpawnThread` request's
        // `new_thread_fun` slot contains `Some(_)`.
        unsafe { self.platform.spawn_thread(&parent_ctx, init_thread) }
    }
}
