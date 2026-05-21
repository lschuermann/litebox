// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! The harness runner: ties [`HarnessPlatform`] and [`HarnessShim`] together and provides a
//! single entry point for tests to run a guest body.
//!
//! [`HarnessShim`]: crate::shim::HarnessShim

use alloc::boxed::Box;
use core::mem::ManuallyDrop;

extern crate alloc;

use litebox::LiteBox;

use crate::context::{ExecutionContext, GuestApi};
use crate::platform::{HarnessPlatform, spawn_guest_thread};
use crate::shim::HarnessInitThread;

/// Bundles a [`HarnessPlatform`] with a [`LiteBox`] instance built on top of it, ready to
/// run guest bodies.
///
/// ## Why this type owns and reclaims a heap allocation
///
/// [`LiteBox::new`] requires a `&'static Platform`. Production code typically satisfies
/// that with [`Box::leak`]. That works, but Miri (correctly) reports the leak — which would
/// hide other, real leaks in any Miri test that builds on top of the harness.
///
/// To keep Miri's leak checker meaningful for harness-based tests, this runner instead owns
/// the heap allocation backing its [`HarnessPlatform`], hands out a `&'static`-typed
/// reference via `unsafe`, and reclaims the allocation in its [`Drop`] impl.
///
/// ## Soundness caveat
///
/// **This is _not_ a sound abstraction in the general case.** The reason `LiteBox::new`
/// requires a true `&'static` is precisely that LiteBox makes no formal API guarantee about
/// where it (or its subsystems) stash that reference — in particular, there is no
/// guarantee that all such references are released by the time the `LiteBox` value is
/// dropped. We rely on the current implementation behaving that way for the subset of
/// subsystems exercised by harness tests.
///
/// The pattern is acceptable *for this test harness only*, because:
///
/// 1. The whole point of the harness is to be run under Miri, and Miri detects both
///    use-after-free (via Stacked/Tree Borrows and uninit-memory checks) and double-free
///    as **hard errors**, not as leaks. So if a future change to LiteBox starts retaining
///    a platform reference past `LiteBox`'s drop — or hands one out to a thread we don't
///    join — the next harness test exercising that path will fail loudly under Miri.
/// 2. The runner explicitly joins every thread it spawns before reclaiming the allocation.
///
/// If LiteBox ever grows a formal `'a` lifetime on `LiteBox::new` (so that the borrow
/// checker enforces the constraint we currently assume), this type can drop the `unsafe`
/// pieces entirely.
pub struct HarnessRunner {
    /// Raw pointer to the heap-allocated [`HarnessPlatform`]. Owned by `self`; reclaimed in
    /// [`Drop`]. We use `*mut` rather than `Box<HarnessPlatform>` so that the
    /// `&'static`-typed references we hand out do not alias a live `Box` (which would be
    /// UB under Stacked/Tree Borrows).
    platform_ptr: *mut HarnessPlatform,
    /// [`LiteBox`] holds a `&'static HarnessPlatform` derived from `platform_ptr`. We wrap
    /// it in [`ManuallyDrop`] so that we can guarantee the right shutdown order in
    /// [`Drop`] (drop the [`LiteBox`] before reclaiming the platform allocation).
    litebox: ManuallyDrop<LiteBox<HarnessPlatform>>,
}

// SAFETY: `*mut HarnessPlatform` is `!Send + !Sync` by default, but the value behind the
// pointer is `Send + Sync`. The pointer is logically a unique owning handle to that value
// for the duration of `Self`, so it is sound to transfer `HarnessRunner` between threads.
unsafe impl Send for HarnessRunner {}
unsafe impl Sync for HarnessRunner {}

impl HarnessRunner {
    /// Build a fresh runner with its own [`HarnessPlatform`] and a new [`LiteBox`].
    pub fn new() -> Self {
        let platform_ptr = Box::into_raw(Box::new(HarnessPlatform::new()));
        // SAFETY: `platform_ptr` was just obtained from `Box::into_raw` and is currently
        // owned solely by `self`. We hand out a `&'static`-typed reference whose actual
        // lifetime is bounded by `Self::drop`; see the soundness caveat on
        // `HarnessRunner`. Briefly: we rely on LiteBox not stashing copies of this
        // reference past its own drop and on `Drop` joining spawned threads before
        // reclaiming the allocation. Miri's UAF and double-free checks act as the safety
        // net for that assumption.
        let platform_static: &'static HarnessPlatform = unsafe { &*platform_ptr };
        let litebox = LiteBox::new(platform_static);
        Self {
            platform_ptr,
            litebox: ManuallyDrop::new(litebox),
        }
    }

    /// Access the underlying platform reference.
    pub fn platform(&self) -> &HarnessPlatform {
        // SAFETY: `platform_ptr` is valid for as long as `Self` lives; see `Drop`.
        unsafe { &*self.platform_ptr }
    }

    /// Access the underlying [`LiteBox`] instance.
    pub fn litebox(&self) -> &LiteBox<HarnessPlatform> {
        &self.litebox
    }

    /// Spawn a guest thread running `guest`, then wait for it (and any threads it spawned
    /// via the platform) to finish.
    pub fn run<F>(&self, guest: F)
    where
        F: FnOnce(&GuestApi) + Send + 'static,
    {
        // SAFETY: see `Self::new` and the soundness caveat on `HarnessRunner`. We hand out
        // a `&'static`-typed reference; `join_all_spawned` (called both here and in
        // `Drop`) ensures the spawned thread completes before the platform allocation is
        // reclaimed.
        let platform_static: &'static HarnessPlatform = unsafe { &*self.platform_ptr };
        let ctx = ExecutionContext::start(guest);
        spawn_guest_thread(platform_static, Box::new(HarnessInitThread), ctx);
        self.platform().join_all_spawned();
    }
}

impl Default for HarnessRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HarnessRunner {
    fn drop(&mut self) {
        // Order matters: join spawned threads first (they may still hold the `&'static`),
        // then drop the `LiteBox`, then reclaim the platform allocation.
        //
        // If LiteBox (or any subsystem) has retained a copy of the platform reference past
        // its own drop, subsequent accesses through that copy would be detected by Miri as
        // a use-after-free; an inadvertent double-free of the platform allocation would
        // similarly be detected. See the soundness caveat on `HarnessRunner`.
        self.platform().join_all_spawned();
        // SAFETY: `litebox` has not been dropped yet (`ManuallyDrop` only runs `Drop` on
        // explicit call) and we will not access it again.
        unsafe { ManuallyDrop::drop(&mut self.litebox) };
        // SAFETY: `platform_ptr` was obtained from `Box::into_raw` in `Self::new`. The only
        // outstanding `&'static`-typed references to it lived in the now-dropped `LiteBox`
        // and in the now-joined spawned threads. We will not access it again.
        unsafe { drop(Box::from_raw(self.platform_ptr)) };
    }
}
