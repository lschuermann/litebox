// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! An end-to-end harness runner, wiring up [`shim`] and [`platform`] into a
//! LiteBox environment that runs entirely within the Rust Abstract Machine and
//! can be used for Miri tests.

use alloc::boxed::Box;
use core::mem::ManuallyDrop;

extern crate alloc;

use litebox::LiteBox;

use crate::context::{ExecutionContext, GuestApi};
use crate::platform::{HarnessPlatform, spawn_guest_thread};
use crate::shim::HarnessInitThread;

struct SendSyncPtr<T>(pub *mut T);
unsafe impl<T: Send> Send for SendSyncPtr<T> {}
unsafe impl<T: Sync> Sync for SendSyncPtr<T> {}

/// A runner that combines [`shim`] and [`platform`] into a LiteBox environment
/// that runs entirely within the Rust Abstract Machine and can be used for Miri
/// tests.
///
/// ## `'static`s and Memory Management
///
/// [`LiteBox::new`] requires a `&'static Platform`. Real runners typically
/// create this with [`Box::leak`]. That works, but Miri (correctly) reports the
/// leak. If we simply disable the leak detector, this could hide other, real
/// leaks in any Miri test that builds on top of the harness.
///
/// To keep Miri's leak checker meaningful for harness-based tests, this runner
/// instead owns the heap allocation backing its [`HarnessPlatform`]. It then
/// hands out a `&'static`-typed reference via `unsafe`, and reclaims the
/// allocation in its [`Drop`] impl.
///
/// ### Unsoundness
///
/// This is not a sound thing to do in general. We're relying on the internal
/// implementation detail that [`LiteBox`] does not retain this `'static`
/// reference anywhere after its struct has been dropped and all threads have
/// been joined. If this invariant were to be violated, we could have a
/// use-after-free. While this is UB, in Miri this gets flagged immediately and
/// turned into a hard error. Thus, this is an acceptable thing to do for these
/// Miri tests exclusively.
pub struct HarnessRunner {
    /// Raw pointer to the heap-allocated [`HarnessPlatform`]. Owned by `self`;
    /// reclaimed in [`Drop`]. We use `*mut` rather than `Box<HarnessPlatform>`
    /// so that the `&'static`-typed references are not mutably aliased
    /// (``Box::leak would give us a `mut` ptr).
    platform_ptr: SendSyncPtr<HarnessPlatform>,
    /// [`LiteBox`] holds a `&'static HarnessPlatform` derived from
    /// `platform_ptr`. We wrap it in [`ManuallyDrop`] so that we can guarantee
    /// the right shutdown order in [`Drop`] (drop the [`LiteBox`] before
    /// reclaiming the platform allocation).
    litebox: ManuallyDrop<LiteBox<HarnessPlatform>>,
}

impl HarnessRunner {
    pub fn new() -> Self {
        let platform_ptr = Box::into_raw(Box::new(HarnessPlatform::new()));

        // SAFETY / UNSOUNDESS:
        //
        // `platform_ptr` was just obtained from `Box::into_raw` and is
        // currently owned solely by `self`. We hand out a `&'static`-typed
        // reference and rely on the fact that [`LiteBox`] doesn't stash this
        // pointer anywhere after all threads have joined and the [`LiteBox`]
        // struct has been dropped. See the "Unsoundness" comment on this struct
        // for more detailed reasoning as to why that can be acceptable here.
        let platform_static: &'static HarnessPlatform = unsafe { &*platform_ptr };

        let litebox = LiteBox::new(platform_static);

        Self {
            platform_ptr: SendSyncPtr(platform_ptr),
            litebox: ManuallyDrop::new(litebox),
        }
    }

    /// Access the underlying platform reference.
    pub fn platform(&self) -> &HarnessPlatform {
        // SAFETY: `platform_ptr` is valid for as long as `Self` lives; see `Drop`.
        unsafe { &*self.platform_ptr.0 }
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
        // SAFETY: `platform_ptr` is valid for as long as `Self` lives; see `Drop`.
        let platform_static: &'static HarnessPlatform = unsafe { &*self.platform_ptr.0 };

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
        unsafe { drop(Box::from_raw(self.platform_ptr.0)) };
    }
}
