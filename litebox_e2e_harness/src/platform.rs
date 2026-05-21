// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! A minimal [`litebox::platform`] implementation to construct a
//! [`litebox::LiteBox`] and spawn a thread. This does not rely on anything
//! outside of the Rust Abstract Machine, and as such can be used in Miri tests.
//! It is intended to be used in conjuction with the [`shim`] implemented in
//! this crate.

use core::sync::atomic::{AtomicU32, Ordering};
use std::cell::RefCell;
use std::sync::{Condvar, Mutex};

use litebox::platform::{
    ImmediatelyWokenUp, RawMutex, RawMutexProvider, RawPointerProvider, ThreadProvider,
    UnblockedOrTimedOut,
    trivial_providers::{TransparentConstPtr, TransparentMutPtr},
};

use crate::context::{ExecutionContext, GuestRequest};

/// The harness platform.
///
/// Production [`litebox::platform::Provider`] implementations are typically
/// held behind a `&'static` because [`litebox::LiteBox::new`] demands one. In
/// production that is usually satisfied via [`Box::leak`], which Miri
/// (correctly) reports as a leak.
///
/// For the harness we want clean shutdown so that Miri's leak checker stays
/// meaningful for tests built on top of the harness. The
/// [`HarnessRunner`](crate::runner::HarnessRunner) owns the heap allocation
/// backing this platform, hands out a `&'static`-typed reference (via `unsafe`)
/// for as long as it lives, and reclaims the allocation in its `Drop` impl —
/// after first joining every thread spawned through the platform. See the
/// documentation on [`HarnessRunner`](crate::HarnessRunner) for the soundness
/// caveats of that pattern.
///
/// This relies on implementation internals of the [`litebox`] core, namely that
/// it does not duplicate and store the internal `'static` reference beyond the
/// lifetime of the [`litebox::LiteBox`] struct and all the threads. This is
/// acceptable for e2e tests running under Miri, as any double-frees or
/// use-after-frees will become hard-errors in Miri immediately.
pub struct HarnessPlatform {
    /// Join handles for threads spawned via [`ThreadProvider::spawn_thread`]
    /// and the runner.
    ///
    /// Kept around so the runner can wait for them to finish.
    spawned: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl HarnessPlatform {
    /// Construct a new platform value.
    ///
    /// Most callers should use [`crate::HarnessRunner`] rather than
    /// instantiating a platform directly; see this struct's documentation for
    /// an explanation.
    pub(crate) fn new() -> Self {
        Self {
            spawned: Mutex::new(Vec::new()),
        }
    }

    /// Take and join all threads registered with the platform so far.
    pub(crate) fn join_all_spawned(&self) {
        let handles = core::mem::take(&mut *self.spawned.lock().unwrap());
        for h in handles {
            h.join().expect("harness-spawned thread panicked");
        }
    }

    fn register_join_handle(&self, handle: std::thread::JoinHandle<()>) {
        self.spawned.lock().unwrap().push(handle);
    }
}

/// A [`RawMutex`] backed by an atomic plus a `(Mutex, Condvar)` interlock.
///
/// Designed to mimick a futex using synchronization primitives available in the
/// Rust standard library.
pub struct HarnessRawMutex {
    inner: AtomicU32,
    /// Interlock used to make the (atomic-load, condvar-wait) pair race-free against
    /// concurrent `wake_*` calls. The unit value carries no information; the mutex is used
    /// purely for its locking discipline relative to the [`Condvar`].
    interlock: Mutex<()>,
    cvar: Condvar,
}

impl HarnessRawMutex {
    const fn new() -> Self {
        Self {
            inner: AtomicU32::new(0),
            interlock: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }
}

impl RawMutex for HarnessRawMutex {
    const INIT: Self = Self::new();

    fn underlying_atomic(&self) -> &AtomicU32 {
        &self.inner
    }

    fn wake_many(&self, n: usize) -> usize {
        // Acquire the interlock briefly so that any in-progress `block` either:
        //   (a) has not yet entered `cvar.wait` — in which case it will observe its load of
        //       `inner` (sequenced before this section) and proceed accordingly; or
        //   (b) has already entered `cvar.wait` — in which case our `notify_*` reaches it.
        let _guard = self.interlock.lock().unwrap();
        if n >= usize::from(u16::MAX) {
            self.cvar.notify_all();
        } else {
            for _ in 0..n {
                self.cvar.notify_one();
            }
        }
        // `std::sync::Condvar` doesn't report how many waiters were actually woken; the
        // trait contract permits returning zero in that case.
        0
    }

    fn block(&self, val: u32) -> Result<(), ImmediatelyWokenUp> {
        let guard = self.interlock.lock().unwrap();
        if self.inner.load(Ordering::SeqCst) != val {
            return Err(ImmediatelyWokenUp);
        }
        // The trait permits spurious wakeups: wakes do not guarantee the underlying value
        // has changed, so a single `wait` is sufficient.
        let _guard = self.cvar.wait(guard).unwrap();
        Ok(())
    }

    fn block_or_timeout(
        &self,
        val: u32,
        time: core::time::Duration,
    ) -> Result<UnblockedOrTimedOut, ImmediatelyWokenUp> {
        let guard = self.interlock.lock().unwrap();
        if self.inner.load(Ordering::SeqCst) != val {
            return Err(ImmediatelyWokenUp);
        }
        let (_guard, result) = self.cvar.wait_timeout(guard, time).unwrap();
        if result.timed_out() {
            Ok(UnblockedOrTimedOut::TimedOut)
        } else {
            Ok(UnblockedOrTimedOut::Unblocked)
        }
    }
}

impl RawMutexProvider for HarnessPlatform {
    type RawMutex = HarnessRawMutex;
}

impl RawPointerProvider for HarnessPlatform {
    type RawConstPointer<T: zerocopy::FromBytes> = TransparentConstPtr<T>;
    type RawMutPointer<T: zerocopy::FromBytes + zerocopy::IntoBytes> = TransparentMutPtr<T>;
}

/// A thread handle returned by [`HarnessPlatform::current_thread`].
#[derive(Clone)]
pub struct HarnessThreadHandle {
    #[allow(dead_code)] // will be used by `interrupt_thread` once that grows past a stub
    thread: std::thread::Thread,
}

impl HarnessThreadHandle {
    fn new(thread: std::thread::Thread) -> Self {
        Self { thread }
    }
}

std::thread_local! {
    static CURRENT_THREAD: RefCell<Option<HarnessThreadHandle>> =
        const { RefCell::new(None) };
}

/// Installs the current `std::thread::Thread` as the harness thread handle for the duration
/// of `f`, so that [`HarnessPlatform::current_thread`] works inside it.
pub(crate) fn with_current_thread_handle<R>(f: impl FnOnce() -> R) -> R {
    let handle = HarnessThreadHandle::new(std::thread::current());
    CURRENT_THREAD.with_borrow_mut(|slot| {
        assert!(
            slot.is_none(),
            "can't nest threads!"
        );
        *slot = Some(handle);
    });
    let result = f();
    CURRENT_THREAD.with_borrow_mut(|slot| {
        *slot = None;
    });
    result
}

impl ThreadProvider for HarnessPlatform {
    type ExecutionContext = ExecutionContext;
    type ThreadSpawnError = std::io::Error;
    type ThreadHandle = HarnessThreadHandle;

    unsafe fn spawn_thread(
        &self,
        _ctx: &Self::ExecutionContext,
        _init_thread: Box<dyn litebox::shim::InitThread<ExecutionContext = Self::ExecutionContext>>,
    ) -> Result<(), Self::ThreadSpawnError> {
        // The bare-minimum scaffold does not yet drive guest-initiated thread creation
        // (`clone(2)`-style). The harness runner spawns the initial thread directly through
        // an internal path that can move the context's owned closure; see
        // [`crate::runner::HarnessRunner::run`].
        //
        // We leave this as `unimplemented!` rather than a no-op so that any future test
        // exercising this path fails loudly until it is implemented properly.
        unimplemented!(
            "HarnessPlatform::spawn_thread is not yet wired up; the runner spawns the \
             initial thread directly"
        )
    }

    fn current_thread(&self) -> Self::ThreadHandle {
        CURRENT_THREAD.with_borrow(|slot| {
            slot.clone()
                .expect("HarnessPlatform::current_thread called outside a harness thread")
        })
    }

    fn interrupt_thread(&self, _thread: &Self::ThreadHandle) {
        // Intentional no-op for the bare-minimum scaffold; real platforms deliver a signal
        // here so that the running shim observes an interrupt. The harness will grow a
        // cooperative interrupt mechanism when the guest model is extended.
    }
}

/// Spawn a guest thread that takes ownership of `ctx` and runs the shim's `init` entry
/// point on it. Used by [`crate::HarnessRunner::run`].
pub(crate) fn spawn_guest_thread(
    platform: &'static HarnessPlatform,
    init_thread: Box<dyn litebox::shim::InitThread<ExecutionContext = ExecutionContext>>,
    mut ctx: ExecutionContext,
) {
    let handle = std::thread::Builder::new()
        .spawn(move || {
            with_current_thread_handle(|| {
                let shim = init_thread.init();
                let _continue_op = shim.init(&mut ctx);
                // For the bare-minimum scaffold there is nothing further to do once the
                // initial entry returns: the guest body either ran to completion (leaving
                // `ctx.action == GuestAction::Exit`) or the shim asked us to terminate. In
                // either case we just drop everything and let the thread exit.
                assert!(matches!(ctx, ExecutionContext::Request(GuestRequest::Exit)));
            });
        })
        .expect("failed to spawn harness guest thread");
    platform.register_join_handle(handle);
}
