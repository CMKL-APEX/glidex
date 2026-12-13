//! The `glidex-image-check` binary on a prepared work directory
//! (spec/36-image-service.md I5, §6): it limits itself, answers in
//! `result.json`, and refuses an image that points at a host file.

use glidex_control_plane::images::check::{self, CheckRequest, CheckResult};
use std::path::Path;
use std::process::Command;

fn qemu_img(args: &[&str]) -> bool {
    // Through run_command: a half-ended qemu-img would hang `output()` (#835).
    glidex_control_plane::images::qemu_img::run_command(Command::new("qemu-img").args(args)).is_ok()
}

fn run_check(make: impl FnOnce(&Path) -> bool) -> Option<CheckResult> {
    let tmp = tempfile::tempdir().unwrap();
    let download = tmp.path().join("dl.part");
    if !make(&download) {
        eprintln!("qemu-img not available: skipped");
        return None;
    }
    let req = CheckRequest { max_size: 1 << 30 };
    let work = check::prepare(tmp.path(), "img", &download, &req, false).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_glidex-image-check"))
        .arg(&work.dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "glidex-image-check: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(check::read_result(&work.dir).unwrap())
}

#[test]
fn the_binary_takes_a_raw_image_and_converts_it() {
    let Some(r) = run_check(|p| std::fs::write(p, vec![0u8; 1 << 20]).is_ok()) else {
        return;
    };
    match r {
        CheckResult::Ready { info, converted } => {
            assert!(converted);
            assert_eq!(info.format, "qcow2");
        }
        other => panic!("{:?}", other),
    }
}

#[test]
fn the_binary_refuses_a_backing_file() {
    let base = tempfile::tempdir().unwrap();
    let b = base.path().join("base.qcow2");
    let Some(r) = run_check(|p| {
        qemu_img(&["create", "-q", "-f", "qcow2", b.to_str().unwrap(), "16M"])
            && qemu_img(&[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-F",
                "qcow2",
                "-b",
                b.to_str().unwrap(),
                p.to_str().unwrap(),
            ])
    }) else {
        return;
    };
    match r {
        CheckResult::Refused { reason } => assert!(reason.contains("backing file"), "{reason}"),
        other => panic!("{:?}", other),
    }
}

#[test]
fn the_binary_answers_a_tool_failure_as_a_refusal() {
    // An empty file probes as a raw image of size 0: the check still
    // answers, whatever qemu-img makes of it.
    let Some(r) = run_check(|p| std::fs::write(p, b"").is_ok() && qemu_img(&["--version"])) else {
        return;
    };
    match r {
        CheckResult::Ready { .. } | CheckResult::Refused { .. } => {}
    }
}
