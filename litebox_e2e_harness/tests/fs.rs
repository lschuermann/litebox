// Copyright (c) Microsoft Corporation.
// Licensed under the MIT license.

//! Tests exercising the harness's Linux-like file I/O syscalls
//! (`open`/`close`/`read`/`write`) end-to-end through the LiteBox core's
//! in-memory file system.

use litebox::fs::{Mode, OFlags};
use litebox_e2e_harness::HarnessRunner;

/// A single guest thread creates a file, writes to it, closes it, then opens
/// it read-only and reads back the same bytes.
#[test]
fn guest_writes_and_reads_back_a_file() {
    let runner = HarnessRunner::new();
    runner.run(|api| {
        let path: &[u8] = b"/tmp/hello\0";
        let data: &[u8] = b"Hello, harness!";

        // Create + write.
        let fd = api
            .open(path.as_ptr(), OFlags::CREAT | OFlags::WRONLY, Mode::RWXU)
            .expect("open(O_CREAT | O_WRONLY) failed");
        let written = api
            .write(fd, data.as_ptr(), data.len())
            .expect("write failed");
        assert_eq!(written, data.len(), "write returned wrong byte count");
        api.close(fd).expect("close after write failed");

        // Reopen read-only and read back.
        let fd = api
            .open(path.as_ptr(), OFlags::RDONLY, Mode::empty())
            .expect("open(O_RDONLY) failed");
        let mut buf = [0u8; 32];
        let n = api
            .read(fd, buf.as_mut_ptr(), buf.len())
            .expect("read failed");
        assert_eq!(n, data.len(), "read returned wrong byte count");
        assert_eq!(&buf[..n], data, "read returned wrong bytes");
        api.close(fd).expect("close after read failed");
    });
}

/// Two guest threads concurrently issue `read(2)` syscalls into the **same**
/// buffer.
///
/// On a real Linux system, nothing in the ABI prevents two threads from
/// passing overlapping (or identical) `buf` pointers to `read(2)` — it's
/// legal at the syscall boundary and the kernel doesn't fault. However, on
/// the *shim* side, the buffer is dereferenced via
/// [`litebox::platform::RawMutPointer::copy_from_slice`], which internally
/// materializes a `&mut [u8]` over the guest memory in order to write into
/// it (`slice::from_raw_parts_mut`). Doing that simultaneously from two
/// threads creates aliasing `&mut [u8]` borrows over the same bytes and
/// concurrent non-atomic writes to those bytes — undefined behavior in the
/// Rust Abstract Machine.
///
/// This test is **expected to fail under Miri** with a data race / aliasing
/// diagnostic — that's the whole point: it confirms the harness can surface
/// soundness bugs in the shim's user-pointer dereference path. It is
/// `#[ignore]`d by default because under regular `cargo test` the race is
/// invisible (or at worst produces garbled bytes).
///
/// Reliably reproducing the diagnostic requires Miri to *search the
/// scheduling space*. Miri's default scheduler is deterministic and tends
/// to run each thread's `read` loop end-to-end without interleaving the
/// two `copy_from_slice` calls, hiding the race. Use Miri's `many-seeds`
/// option to try a range of schedules; the data race shows up on a
/// substantial fraction of them:
///
/// ```text
/// MIRIFLAGS=-Zmiri-many-seeds=0..16 \
///     cargo miri test -p litebox_e2e_harness --test fs -- --ignored racing_reads
/// ```
///
/// (Equivalently, you can pin a known-failing seed, e.g.
/// `MIRIFLAGS=-Zmiri-seed=11`. Without any seed override the default seed
/// often passes — that's a Miri scheduling artifact, not absence of UB.)
#[test]
#[ignore = "intentionally exhibits UB; run under Miri with -Zmiri-many-seeds to confirm detection"]
fn racing_reads_into_shared_buffer_is_ub() {
    #[derive(Copy, Clone)]
    struct SendSyncPtr(*mut u8);
    unsafe impl Send for SendSyncPtr {}
    unsafe impl Sync for SendSyncPtr {}

    // Shared buffer that both spawned guest threads will read into. We pass
    // its address through a manually-`Send`/`Sync` newtype wrapper so it can
    // be moved into both closures even though `*mut u8` is not `Send` by
    // default. The point of the test is that even though the *Rust-level*
    // type system permits this aliasing, the `UserMutPtr::copy_from_slice`
    // operation inside the shim still materializes `&mut [u8]` over the
    // bytes, which races.
    //
    // The buffer is intentionally large: each `read` syscall does a memcpy
    // of this many bytes inside `copy_from_slice`, giving Miri's scheduler
    // many opportunities to interleave one thread's memcpy with the other's.
    let (read_buf_ptr, read_buf_len, read_buf_cap) = Vec::into_raw_parts(vec![0; 4096]);
    let read_buf_ptr_wrapped = SendSyncPtr(read_buf_ptr);

    let runner = HarnessRunner::new();
    runner.run(move |api| {
        // Seed two *different* files, one per thread. Using distinct files
        // ensures there is no per-file lock inside the in-memory FS that could
        // synchronize the two threads' read syscalls and accidentally establish
        // happens-before between their racing memcpys.
        let paths: [&'static [u8]; 2] = [b"/tmp/race_a\0", b"/tmp/race_b\0"];

        let mut payload = vec![0u8; read_buf_len];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = u8::try_from(i & 0xff).unwrap();
        }
        for path in paths {
            let fd = api
                .open(path.as_ptr(), OFlags::CREAT | OFlags::WRONLY, Mode::RWXU)
                .expect("open(O_CREAT | O_WRONLY) failed");
            let written = api
                .write(fd, payload.as_ptr(), payload.len())
                .expect("write failed");
            assert_eq!(written, payload.len());
            api.close(fd).expect("close after seed write failed");
        }
        for path in paths {
            api.spawn_thread(move |api| {
                let read_buf_ptr_wrapped_moved = read_buf_ptr_wrapped;
                let read_buf_ptr = read_buf_ptr_wrapped_moved.0;
                let fd = api
                    .open(path.as_ptr(), OFlags::RDONLY, Mode::empty())
                    .expect("child: open(O_RDONLY) failed");
                for _ in 0..16 {
                    // Force Miri's scheduler to consider switching threads
                    // here. `yield_now` is a pure scheduling hint that
                    // creates no happens-before with the other thread, so
                    // it forces the two racing memcpys to interleave
                    // without masking the race itself. Without this, the
                    // default Miri scheduler runs each thread's entire
                    // inner loop end-to-end (no preemption inside compute
                    // code), and the two `copy_from_slice` calls never
                    // overlap in time.
                    std::thread::yield_now();
                    let _ = api
                        .read(fd, read_buf_ptr, read_buf_len)
                        .expect("child: read failed");
                }
                api.close(fd).expect("child: close failed");
            })
            .expect("spawn_thread failed");
        }
    });

    // This will join all threads:
    std::mem::drop(runner);

    // Ensure that we don't leak memory:
    let _ = unsafe { Vec::from_raw_parts(read_buf_ptr, read_buf_len, read_buf_cap) };
}
