//! The image check as a systemd unit (spec/36-image-service.md I5): the
//! control plane starts `glidex-image-check@<id>.service` over D-Bus,
//! waits for the oneshot to end and reads its answer.
//!
//! Ignored by default. It runs against the user's own manager
//! (`GLIDEX_SYSTEMD_BUS=session`), with a template the test writes to
//! `$XDG_RUNTIME_DIR/systemd/user/` that runs the built binary on the work
//! directory directly: a user manager can't apply the installed unit's
//! sandbox (its own user, `BindPaths`). That sandbox is checked on a host
//! with the installed unit. Needs a running user manager and `qemu-img`.
//! Its own test binary, because it sets process-wide environment variables.

use glidex_control_plane::images::check::{self, CheckRequest, CheckResult};
use std::process::Command;

#[tokio::test]
#[ignore = "needs a user systemd manager and qemu-img"]
async fn the_unit_checks_an_image_and_answers() {
    let runtime = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    let units = std::path::Path::new(&runtime).join("systemd/user");
    std::fs::create_dir_all(&units).unwrap();
    let base = tempfile::tempdir().unwrap();
    let template = units.join("glidex-image-check@.service");
    std::fs::write(
        &template,
        format!(
            "[Service]\nType=oneshot\nExecStart={} {}/%i\n",
            env!("CARGO_BIN_EXE_glidex-image-check"),
            base.path().join("check").display()
        ),
    )
    .unwrap();
    let reload = |()| {
        Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()
            .unwrap()
    };
    assert!(reload(()).success());
    unsafe { std::env::set_var("GLIDEX_SYSTEMD_BUS", "session") };

    let id = uuid::Uuid::new_v4().to_string();
    let download = base.path().join("dl.part");
    std::fs::write(&download, vec![0u8; 1 << 20]).unwrap();
    let req = CheckRequest { max_size: 1 << 30 };
    let work = check::prepare(base.path(), &id, &download, &req, false).unwrap();
    let ran = glidex_control_plane::instance::runner::run_oneshot(
        &check::unit_name(&id),
        std::time::Duration::from_secs(120),
    )
    .await;
    let result = check::read_result(&work.dir);
    std::fs::remove_file(&template).unwrap();
    reload(());
    ran.unwrap();
    match result.unwrap() {
        CheckResult::Ready { info, converted } => {
            assert!(converted);
            assert_eq!(info.format, "qcow2");
        }
        other => panic!("{:?}", other),
    }
}
