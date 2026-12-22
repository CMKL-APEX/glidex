//! gxctl when the reader of its output has gone away (#942).

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

#[test]
fn gxctl_ends_without_a_panic_when_its_stdout_is_closed() {
    let (reader, writer) = std::io::pipe().unwrap();
    // No reader: the first write to stdout fails with EPIPE.
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_gxctl"))
        .arg("help")
        .env("HOME", env!("CARGO_TARGET_TMPDIR"))
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.is_empty(), "gxctl wrote to stderr: {stderr}");
    assert_eq!(out.status.signal(), Some(libc::SIGPIPE), "{:?}", out.status);
}
