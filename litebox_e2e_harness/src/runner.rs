// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! An end-to-end harness runner, wiring up [`shim`] and [`platform`] into a
//! LiteBox environment that runs entirely within the Rust Abstract Machine and
//! can be used for Miri tests.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::mem::ManuallyDrop;

extern crate alloc;

use litebox::LiteBox;

use crate::context::{ExecutionContext, GuestApi};
use crate::kernel::HarnessKernel;
use crate::platform::{HarnessPlatform, spawn_guest_thread};
use crate::shim::HarnessInitThread;

/// A runner that combines [`shim`] and [`platform`] into a LiteBox environment
/// that runs entirely within the Rust Abstract Machine and can be used for Miri
/// tests.
///
/// ## `'static`s and Memory Management
///
/// [`LiteBox::new`] requires a `&'static Platform`. Real runners typically
/// satisfy this via [`Box::leak`], but Miri (correctly) reports the leak. If we
/// simply disabled the leak detector, real leaks in harness-based tests would
/// go unnoticed.
///
/// Instead, the runner holds the platform in an [`Arc<HarnessPlatform>`]:
///
/// - The runner keeps one strong reference for the duration of the test, and
///   derives a `&'static`-typed reference from it (via [`Arc::as_ptr`]) which
///   it hands to [`LiteBox::new`]. The `Arc` keeps the underlying allocation
///   alive while the `&'static` is in use.
///
/// - Every harness-spawned thread (and the [`GuestApi`] it sees) holds its own
///   strong reference, so the platform cannot be deallocated while any guest
///   thread is still running.
///
/// - On runner shutdown, all guest threads are joined, [`LiteBox`] is dropped,
///   and the runner asserts via [`Arc::into_inner`] that *no* additional
///   strong references survived.
///
/// ### Unsoundness
///
/// This is not a sound thing to do in general. We're relying on the internal
/// implementation detail that [`LiteBox`] does not retain this `'static`
/// reference anywhere after its struct has been dropped and all threads have
/// been joined. If this invariant were to be violated, we could have a
/// use-after-free. While this is UB, in Miri this gets flagged immediately and
/// turned into a hard error. Thus, this is an acceptable thing to do _only_ for
/// these types of Miri tests.
pub struct HarnessRunner {
    /// The single strong reference owned by the runner. Additional clones live
    /// inside spawned threads / `GuestApi` instances; all of them must drop
    /// before the runner is dropped, which we assert on shutdown.
    ///
    /// Wrapped in [`ManuallyDrop`] so [`Drop`] can take it by value (via
    /// [`ManuallyDrop::take`]) and assert it was the last strong reference.
    platform: ManuallyDrop<Arc<HarnessPlatform>>,
    /// `LiteBox` holds a `&'static HarnessPlatform` derived from `platform`.
    /// Wrapped in [`ManuallyDrop`] so [`Drop`] can enforce the right shutdown
    /// order: join all guest threads, drop the `LiteBox`, then drop the `Arc`.
    litebox: ManuallyDrop<LiteBox<HarnessPlatform>>,
    /// "Kernel"-side state shared across every guest thread (file system, fd
    /// table). Held in an [`Arc`] so each thread can keep its own clone alive
    /// for the duration of its run; the runner asserts on shutdown that no
    /// extra strong references survived.
    kernel: ManuallyDrop<Arc<HarnessKernel>>,
}

impl HarnessRunner {
    pub fn new() -> Self {
        let platform = HarnessPlatform::new_arc();

        // SAFETY: The `Arc` we hold below keeps the `HarnessPlatform`
        // allocation alive for our entire lifetime. We promise to drop the
        // `LiteBox` (and thus its `&'static` reference) and join all guest
        // threads before dropping the `Arc`; this is enforced by the order
        // of operations in `Drop`. The `Arc::into_inner` assertion there
        // additionally verifies that no other strong references survived.
        let platform_static: &'static HarnessPlatform = unsafe { &*Arc::as_ptr(&platform) };

        let litebox = LiteBox::new(platform_static);
        let kernel = HarnessKernel::new(&litebox);

        Self {
            platform: ManuallyDrop::new(platform),
            litebox: ManuallyDrop::new(litebox),
            kernel: ManuallyDrop::new(kernel),
        }
    }

    /// Access the underlying platform reference.
    pub fn platform(&self) -> &HarnessPlatform {
        &self.platform
    }

    /// Access the underlying [`LiteBox`] instance.
    pub fn litebox(&self) -> &LiteBox<HarnessPlatform> {
        &self.litebox
    }

    /// Spawn a guest thread running `guest`, then wait for it (and any threads it spawned
    /// via the platform) to finish.
    pub fn run<F>(&self, guest: F)
    where
        F: for<'a> FnOnce(&GuestApi<'a>) + Send + 'static,
    {
        let ctx = ExecutionContext::start(guest);
        let init_thread = Box::new(HarnessInitThread {
            platform: Arc::clone(&self.platform),
            kernel: Arc::clone(&self.kernel),
        });
        spawn_guest_thread(Arc::clone(&self.platform), init_thread, ctx);
        self.platform.join_all_spawned();
    }
}

impl Default for HarnessRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HarnessRunner {
    fn drop(&mut self) {
        // Order matters:
        //   1. Join all spawned guest threads. This releases the `Arc` clones
        //      they were holding (and, transitively, any `GuestApi` they
        //      handed out).
        //   2. Drop the `LiteBox`. This invalidates the `&'static`-typed
        //      reference we handed it; nothing must dereference that pointer
        //      after this point.
        //   3. Take the `Arc` and assert it is the last strong reference via
        //      `Arc::into_inner`. If anything (e.g., LiteBox internals stashed
        //      somewhere we can't see, or a forgotten thread handle) kept a
        //      strong reference past LiteBox's drop, this assertion fires,
        //      turning a silent leak into a hard test failure.
        self.platform.join_all_spawned();

        // SAFETY: `litebox` has not been dropped yet (`ManuallyDrop` only runs
        // `Drop` on explicit call) and we will not access it again.
        unsafe { ManuallyDrop::drop(&mut self.litebox) };

        // SAFETY: `kernel` has not been taken yet and we will not access it
        // again. Drop it after the `LiteBox` (which it internally holds a
        // clone of) so that the `Arc::into_inner` check below operates on the
        // final outstanding reference.
        let kernel = unsafe { ManuallyDrop::take(&mut self.kernel) };
        assert!(
            Arc::into_inner(kernel).is_some(),
            "HarnessRunner shutdown: extra strong references to HarnessKernel survived; \
             a guest thread or GuestApi was leaked past shutdown."
        );

        // SAFETY: `platform` has not been taken yet and we will not access it
        // again. See the "Unsoundness" comment on [`HarnessRunner`] for why
        // this assumption is acceptable here.
        let platform = unsafe { ManuallyDrop::take(&mut self.platform) };

        assert!(
            Arc::into_inner(platform).is_some(),
            "HarnessRunner shutdown: extra strong references to HarnessPlatform survived; \
             something is holding the platform past LiteBox::drop / thread join."
        );
    }
}
