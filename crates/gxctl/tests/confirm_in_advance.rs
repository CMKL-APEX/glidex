//! `--yes` answers a delete's question in advance (#941).

use std::path::Path;
use std::process::Stdio;

/// A control plane on a socket in a temporary directory.
fn serve(dir: &Path) -> (std::path::PathBuf, tokio::sync::watch::Sender<bool>) {
    use glidex_control_plane::api::{Listener, create_router};
    use glidex_control_plane::serve::{bind_unix, serve_unix};
    use glidex_control_plane::state::VmManager;
    let manager = VmManager::with_db_path(dir.join("t.db")).unwrap();
    manager.report_self().unwrap();
    let sock = dir.join("api.sock");
    let l = bind_unix(&sock).unwrap();
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(serve_unix(l, create_router(manager), Listener::Api, rx));
    (sock, tx)
}

/// gxctl's stdout for `args`, with nothing on standard input to answer a
/// prompt.
async fn stdout_of(sock: &Path, home: &Path, args: &[&str]) -> String {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_gxctl"))
        .arg("--socket")
        .arg(sock)
        .args(args)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_rm_asks_unless_given_yes() {
    let dir = tempfile::TempDir::new().unwrap();
    let (sock, stop) = serve(dir.path());
    // Asked, and no answer: nothing is deleted.
    let asked = stdout_of(&sock, dir.path(), &["disk", "rm", "d1"]).await;
    assert!(
        asked.contains("[y/N]") && asked.contains("Cancelled"),
        "{asked}"
    );
    // Answered in advance, wherever the flag stands: it goes on to the
    // server (which has no such disk) without asking.
    for args in [
        &["disk", "rm", "d1", "--yes"][..],
        &["disk", "rm", "--yes", "d1"],
        &["disk", "rm", "d1", "-y"],
    ] {
        let out = stdout_of(&sock, dir.path(), args).await;
        assert!(
            !out.contains("[y/N]") && !out.contains("Cancelled"),
            "{args:?}: {out}"
        );
    }
    let _ = stop.send(true);
}
