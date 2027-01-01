//! A control plane that must come back in another mode asks to be
//! restarted: a host that just became a cluster agent has no API of its own
//! (its UI sends browsers to a server, spec/28-host-page.md W5), but the
//! standalone listeners it started with would otherwise stay up. It shuts
//! down as on SIGTERM and exits with [`EXIT_CODE`]; under systemd,
//! `Restart=on-failure` starts it again.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

/// The exit code of a requested restart (EX_TEMPFAIL).
pub const EXIT_CODE: i32 = 75;

static REQUESTED: AtomicBool = AtomicBool::new(false);

fn notify() -> &'static Notify {
    static N: OnceLock<Notify> = OnceLock::new();
    N.get_or_init(Notify::new)
}

/// Whether systemd runs this process (and so starts it again after a
/// failure exit).
pub fn supervised() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// Ask for a restart: the process shuts down and exits with [`EXIT_CODE`].
pub fn request(why: &str) {
    tracing::warn!("restarting the control plane: {why}");
    REQUESTED.store(true, Ordering::Release);
    notify().notify_one();
}

/// Resolves once a restart is requested.
pub async fn requested() {
    if is_requested() {
        return;
    }
    notify().notified().await
}

pub fn is_requested() -> bool {
    REQUESTED.load(Ordering::Acquire)
}

/// End a control plane that has shut down: with [`EXIT_CODE`] if a restart
/// was requested, else 0. Call it instead of returning from `main`.
///
/// Returning drops the Tokio runtime, which stops its timers, then waits for
/// the steps still running on its threads (a store write, a netd or storage
/// call). A task whose step ends then and goes on to a timer panics
/// (glidex#1012). Exiting waits for none of them: every step is safe to
/// interrupt (spec/12-reconciliation.md G5).
pub fn exit() -> ! {
    std::process::exit(if is_requested() { EXIT_CODE } else { 0 })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    const CHILD: &str = "GLIDEX_TEST_EXIT_CHILD";

    /// The process that [`a_stop_leaves_a_running_step_without_a_panic`]
    /// starts: it shuts down while a task is in a blocking step that a
    /// timer follows, as a controller's store write is.
    #[test]
    fn exit_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (started, running) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                glidex_raftstore::wait::blocking(|| {
                    let _ = started.send(());
                    std::thread::sleep(Duration::from_secs(1));
                });
                tokio::time::sleep(Duration::from_secs(1)).await;
            });
            running.await.unwrap();
            super::exit();
        });
    }

    #[test]
    fn a_stop_leaves_a_running_step_without_a_panic() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "restart::tests::exit_child", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        // It exited there, rather than run on to the test's end.
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("test result"), "{stdout}");
    }
}
