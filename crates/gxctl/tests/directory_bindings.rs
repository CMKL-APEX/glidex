//! `directory bindings|bind|unbind` and `system-binding add`'s note
//! (spec/19-tenancy.md D101, D102).

use std::path::Path;
use std::process::Stdio;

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

async fn run(sock: &Path, home: &Path, args: &[&str]) -> String {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_gxctl"))
        .arg("--socket")
        .arg(sock)
        .args(args)
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn directory_roles_from_the_command_line() {
    let dir = tempfile::TempDir::new().unwrap();
    let (sock, stop) = serve(dir.path());
    let home = dir.path();
    let out = run(&sock, home, &["team", "create", "owners"]).await;
    let list = run(&sock, home, &["team", "list"]).await;
    let team = list
        .lines()
        .find(|l| l.contains("owners"))
        .and_then(|l| l.split_whitespace().find(|w| w.len() > 20))
        .unwrap_or_else(|| panic!("no team id: {out} {list}"))
        .to_string();
    let w = format!("team:{team}");
    let w = w.as_str();

    // Only the owner tenant's members (D7).
    let out = run(
        &sock,
        home,
        &["directory", "bind", "local", "directory-admin", w],
    )
    .await;
    assert!(out.contains("not_owner_member"), "{out}");
    run(&sock, home, &["tenant", "add-member", "admin", w]).await;

    // system-admin gives no directory role, and says so (D102).
    let out = run(&sock, home, &["system-binding", "add", "system-admin", w]).await;
    let hint = format!("gxctl directory bind local directory-admin {w}");
    assert!(
        out.contains("gives no directory role") && out.contains(&hint),
        "{out}"
    );

    let out = run(
        &sock,
        home,
        &["directory", "bind", "local", "directory-admin", w],
    )
    .await;
    assert!(out.contains("Bound:"), "{out}");
    let link = out.split_whitespace().last().unwrap().to_string();
    let out = run(&sock, home, &["directory", "bindings", "local"]).await;
    assert!(
        out.contains("role.directory-admin") && out.contains(&team),
        "{out}"
    );
    // Now it holds one: no note.
    let out = run(&sock, home, &["system-binding", "add", "system-admin", w]).await;
    assert!(!out.contains("gives no directory role"), "{out}");

    // The last directory-admin stays.
    let out = run(&sock, home, &["directory", "unbind", "local", &link]).await;
    assert!(out.contains("last_admin"), "{out}");
    let out = run(&sock, home, &["directory", "bind", "local", "auditor", w]).await;
    assert!(out.contains("directory roles are"), "{out}");
    let out = run(&sock, home, &["directory", "bind", "local"]).await;
    assert!(out.contains("directory bindings <dir>"), "{out}");
    let _ = stop.send(true);
}
