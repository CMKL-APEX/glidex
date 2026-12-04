//! The git commit this binary is built from, as `GLIDEX_COMMIT` for
//! server-info's `commit`. A `GLIDEX_COMMIT` set in the environment wins
//! (a build from a tarball); outside a git checkout it stays unset.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    (out.status.success() && !s.is_empty()).then(|| s.to_string())
}

/// Build again when HEAD moves: the files that say where it points. Only
/// existing ones — cargo reruns a script on every build for a missing one.
fn watch_head() {
    let mut files = vec!["HEAD".to_string(), "packed-refs".to_string()];
    files.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for f in files {
        if let Some(path) = git(&["rev-parse", "--git-path", &f])
            && Path::new(&path).exists()
        {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=GLIDEX_COMMIT");
    let commit = match std::env::var("GLIDEX_COMMIT") {
        Ok(c) if !c.is_empty() => Some(c),
        _ => {
            watch_head();
            git(&["rev-parse", "--short=8", "HEAD"])
        }
    };
    if let Some(c) = commit {
        println!("cargo:rustc-env=GLIDEX_COMMIT={c}");
    }
}
