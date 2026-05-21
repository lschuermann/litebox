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
        let path: &[u8] = b"/tmp/hello";
        let data: &[u8] = b"Hello, harness!";

        // Create + write.
        let fd = api
            .open(
                path.as_ptr(),
                path.len(),
                OFlags::CREAT | OFlags::WRONLY,
                Mode::RWXU,
            )
            .expect("open(O_CREAT | O_WRONLY) failed");
        let written = api
            .write(fd, data.as_ptr(), data.len())
            .expect("write failed");
        assert_eq!(written, data.len(), "write returned wrong byte count");
        api.close(fd).expect("close after write failed");

        // Reopen read-only and read back.
        let fd = api
            .open(path.as_ptr(), path.len(), OFlags::RDONLY, Mode::empty())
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
