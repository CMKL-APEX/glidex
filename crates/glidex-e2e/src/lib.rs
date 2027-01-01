//! Helpers for end-to-end tests that drive real glidex installations.
//!
//! The tests run on a host that already runs glidex (the "outer" one). They
//! make VMs with it, install a second glidex into those VMs (the "inner" one),
//! and exercise the inner installation over SSH. Everything goes through the
//! outer API socket and `ssh`/`curl`, so the tests need no privileges beyond
//! being a glidex user on the outer host.

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Run `cmd` and return its output; panics only if it can't be started.
pub fn run(cmd: &mut Command) -> Output {
    cmd.output()
        .unwrap_or_else(|e| panic!("running {cmd:?}: {e}"))
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Poll `f` until it returns `Some`, or panic after `timeout` with `what`.
pub fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {:?} waiting for {what}",
            timeout
        );
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// As [`wait_for`], with `detail()` in the panic message.
pub fn wait_for_or<T>(
    what: &str,
    timeout: Duration,
    mut f: impl FnMut() -> Option<T>,
    detail: impl FnOnce() -> String,
) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        if start.elapsed() >= timeout {
            panic!(
                "timed out after {timeout:?} waiting for {what}; {}",
                detail()
            );
        }
        std::thread::sleep(Duration::from_secs(3));
    }
}

/// A glidex REST API reached with `curl` over its Unix socket: on this host,
/// or on a remote host through SSH.
pub enum Api<'a> {
    Local(PathBuf),
    Remote(&'a Ssh),
}

pub const API_SOCKET: &str = "/run/glidex-cp/api.sock";

impl Api<'_> {
    /// `(status, body)`; the body is `Null` when it isn't JSON.
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let socket = match self {
            Api::Local(p) => p.display().to_string(),
            Api::Remote(_) => API_SOCKET.to_string(),
        };
        let mut args: Vec<String> = vec![
            "-s".into(),
            "-X".into(),
            method.into(),
            "--unix-socket".into(),
            socket,
            "-w".into(),
            "\n%{http_code}".into(),
        ];
        if body.is_some() {
            args.extend([
                "-H".into(),
                "content-type: application/json".into(),
                "--data-binary".into(),
                "@-".into(),
            ]);
        }
        args.push(format!("http://glidex{path}"));
        let input = body.map(|b| b.to_string()).unwrap_or_default();
        let out = match self {
            Api::Local(_) => {
                let mut child = Command::new("curl")
                    .args(&args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .expect("curl");
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(input.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            }
            Api::Remote(ssh) => {
                let quoted: Vec<String> = args.iter().map(|a| shell_quote(a)).collect();
                ssh.run_with_input(&format!("curl {}", quoted.join(" ")), input.as_bytes())
            }
        };
        let s = text(&out.stdout);
        let (body, code) = s.trim_end().rsplit_once('\n').unwrap_or(("", s.trim()));
        (
            code.trim().parse().unwrap_or(0),
            serde_json::from_str(body).unwrap_or(Value::Null),
        )
    }

    /// A call that must succeed (2xx); returns the body.
    pub fn ok(&self, method: &str, path: &str, body: Option<&Value>) -> Value {
        let (code, v) = self.call(method, path, body);
        assert!(
            (200..300).contains(&code),
            "{method} {path} answered {code}: {v}"
        );
        v
    }
}

/// Stop and delete VM `id`, and purge its own disks from hyperstor's trash
/// (spec/24-storage.md S46): there they would count as their project's
/// storage, which then couldn't be deleted, for the pool's grace period.
/// For a test's clean-up: what fails is printed, not a panic.
pub fn delete_vm_and_purge(api: &Api, id: &str) {
    let vm = api.call("GET", &format!("/vms/{id}"), None).1;
    let root = vm["vm"]["root_disk"].as_str();
    let disks: Vec<(String, String)> = root
        .into_iter()
        .filter_map(|d| {
            let v = api.call("GET", &format!("/disks/{d}"), None).1;
            Some((
                v["disk"]["id"].as_str()?.to_string(),
                v["disk"]["datastore"].as_str()?.to_string(),
            ))
        })
        .collect();
    let _ = api.call("POST", &format!("/vms/{id}/stop?wait=60"), Some(&json!({})));
    let (code, v) = api.call("DELETE", &format!("/vms/{id}?wait=120"), None);
    if !(200..300).contains(&code) {
        eprintln!("clean-up: deleting VM {id} answered {code}: {v}");
    }
    for (disk, datastore) in disks {
        let ds = api.call("GET", &format!("/datastores/{datastore}"), None).1;
        if ds["datastore"]["driver"] != "DATASTORE_DRIVER_HYPERSTOR" {
            continue;
        }
        let (code, v) = api.call(
            "POST",
            &format!("/datastores/{datastore}/purge-disk"),
            Some(&json!({ "disk": disk })),
        );
        if !(200..300).contains(&code) {
            eprintln!("clean-up: purging disk {disk} answered {code}: {v}");
        }
    }
}

/// Delete project `id`, asking again every `every` for up to `timeout`
/// while it is refused: a purged volume counts as the project's until
/// hyperstor has freed it and next reports. Whether it went; if not, why is
/// printed.
pub fn delete_project(api: &Api, id: &str, timeout: Duration, every: Duration) -> bool {
    let end = Instant::now() + timeout;
    loop {
        let (code, v) = api.call("DELETE", &format!("/projects/{id}"), None);
        if (200..300).contains(&code) {
            return true;
        }
        if code != 409 || Instant::now() >= end {
            eprintln!("clean-up: project {id} stays: {code} {v}");
            return false;
        }
        std::thread::sleep(every);
    }
}

/// Quote `s` for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// SSH to a guest as `user` with a private key made for the test.
pub struct Ssh {
    pub host: String,
    pub user: String,
    pub key: PathBuf,
    /// A guest this host reaches, to reach `host` through (same user and
    /// key): for a guest on a network no host reaches, such as OVN's.
    pub jump: Option<String>,
}

const SSH_OPTIONS: [&str; 10] = [
    "-o",
    "StrictHostKeyChecking=no",
    "-o",
    "UserKnownHostsFile=/dev/null",
    "-o",
    "LogLevel=ERROR",
    "-o",
    "ConnectTimeout=5",
    "-o",
    "BatchMode=yes",
];

impl Ssh {
    fn command(&self) -> Command {
        let mut c = Command::new("ssh");
        let key = self.key.display().to_string();
        c.args(["-i", &key]).args(SSH_OPTIONS);
        if let Some(jump) = &self.jump {
            // ProxyJump would not take the key along.
            let proxy: Vec<String> = ["ssh", "-i", &key]
                .into_iter()
                .chain(SSH_OPTIONS)
                .map(shell_quote)
                .chain(["-W".into(), "%h:%p".into()])
                .chain([shell_quote(&format!("{}@{jump}", self.user))])
                .collect();
            c.args(["-o", &format!("ProxyCommand={}", proxy.join(" "))]);
        }
        c.arg(format!("{}@{}", self.user, self.host));
        c
    }

    pub fn run(&self, cmd: &str) -> Output {
        run(self.command().arg(cmd))
    }

    pub fn run_with_input(&self, cmd: &str, input: &[u8]) -> Output {
        let mut child = self
            .command()
            .arg(cmd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ssh");
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    }

    /// Run `cmd`, which must succeed; returns its standard output.
    pub fn check(&self, cmd: &str) -> String {
        let out = self.run(cmd);
        assert!(
            out.status.success(),
            "on {}: `{cmd}` failed ({}):\n{}{}",
            self.host,
            out.status,
            text(&out.stdout),
            text(&out.stderr)
        );
        text(&out.stdout)
    }

    pub fn reachable(&self) -> bool {
        self.run("true").status.success()
    }

    /// Stream `tar -c` of `paths` (relative to `dir`) into `dest` on the guest.
    pub fn send_tree(&self, dir: &Path, paths: &[&str], excludes: &[&str], dest: &str) {
        let mut tar = Command::new("tar");
        tar.arg("-cz").arg("-C").arg(dir);
        for e in excludes {
            tar.arg(format!("--exclude={e}"));
        }
        tar.args(paths).stdout(Stdio::piped());
        let mut tar = tar.spawn().expect("tar");
        let mut ssh = self
            .command()
            .arg(format!("mkdir -p {dest} && tar -xz -C {dest}"))
            .stdin(tar.stdout.take().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ssh");
        assert!(tar.wait().unwrap().success(), "tar of {paths:?}");
        let out = ssh.wait().unwrap();
        assert!(out.success(), "copying {paths:?} to {}", self.host);
    }
}

/// A fresh SSH key pair in `dir`; returns (private key path, public key).
pub fn ssh_keypair(dir: &Path) -> (PathBuf, String) {
    let key = dir.join("id_ed25519");
    let out = run(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "glidex-e2e", "-f"])
        .arg(&key));
    assert!(out.status.success(), "ssh-keygen: {}", text(&out.stderr));
    let public = std::fs::read_to_string(key.with_extension("pub"))
        .unwrap()
        .trim()
        .to_string();
    (key, public)
}

/// The workspace root, as the installer binary built from it knows it.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

/// The NoCloud seed (`cidata`) for a guest named `name` that pings `peer`
/// until it answers and writes `GXE2E-PING-OK` or `GXE2E-PING-FAIL` to its
/// consoles, as a shell script that writes the image to `out` (it needs
/// `mkfs.vfat` and `mcopy`, which glidex installs).
pub fn ping_seed_script(name: &str, peer: &str, out: &str) -> String {
    let report = |what: &str| {
        format!(
            r#"for t in /dev/ttyS0 /dev/hvc0 /dev/console; do echo "GXE2E-PING-{what} from {name} to {peer} after $i tries; my address: $(hostname -I)" > $t 2>/dev/null; done"#
        )
    };
    let loop_ = format!(
        "for i in $(seq 300); do if ping -c1 -W1 {peer} >/dev/null 2>&1; then {}; exit 0; fi; sleep 1; done; {}",
        report("OK"),
        report("FAIL")
    );
    format!(
        r#"set -e
D=$(mktemp -d)
printf 'instance-id: {name}\nlocal-hostname: {name}\n' > $D/meta-data
printf 'version: 2\nethernets:\n  nics:\n    match: {{name: "e*"}}\n    dhcp4: true\n' > $D/network-config
cat > $D/user-data <<'USERDATA'
#cloud-config
runcmd:
  - [sh, -c, {}]
USERDATA
rm -f {out}
mkfs.vfat -C -n cidata {out} 2048 >/dev/null 2>&1
mcopy -i {out} $D/meta-data $D/user-data $D/network-config ::
chmod 0644 {out}
rm -rf $D
"#,
        yaml_single_quote(&loop_)
    )
}

fn yaml_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The binaries `glidex-install --prebuilt` takes from `target/release`
/// (its `binaries()`, with networking and services).
pub const BINARIES: [&str; 10] = [
    "glidex-control-plane",
    "glidex-image-check",
    "gxctl",
    "glidex-ui",
    "glidex-vm-shim",
    "glidex-netd",
    "glidex-authd",
    "glidex-stord",
    "glidex-metad",
    "glidex-install",
];

/// The binaries the inner installs use, built from this workspace now.
pub fn build_release() {
    let root = workspace_root();
    let mut c = Command::new(env!("CARGO"));
    c.current_dir(&root).args(["build", "--release"]);
    for p in [
        "glidex-control-plane",
        "gxctl",
        "glidex-netd",
        "glidex-ui",
        "glidex-vm-shim",
        "glidex-authd",
        "glidex-stord",
        "glidex-metad",
        "glidex-install",
    ] {
        c.args(["-p", p]);
    }
    let out = run(&mut c);
    assert!(
        out.status.success(),
        "cargo build --release:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        root.join("crates/glidex-ui/ui/dist/index.html").exists(),
        "build the web UI first (cd crates/glidex-ui/ui && bun run build)"
    );
}

/// Install glidex into a host from this workspace (`--prebuilt`), as the
/// installer would on a fresh machine. Returns the installer's output.
pub fn install_glidex(h: &Ssh) -> String {
    let root = workspace_root();
    let dest = root.display().to_string();
    // The installer finds its workspace where it was built: the same path.
    h.check(&format!(
        "sudo mkdir -p {d} && sudo chown -R {u}: {d}",
        d = shell_quote(&dest),
        u = h.user
    ));
    h.send_tree(
        &root,
        &["."],
        &["./target", "./.git", "*/node_modules"],
        &dest,
    );
    let bins: Vec<String> = BINARIES
        .iter()
        .map(|b| format!("target/release/{b}"))
        .collect();
    let bins: Vec<&str> = bins.iter().map(String::as_str).collect();
    h.send_tree(&root, &bins, &[], &dest);
    let out = h.run(&format!(
        "cd {} && ./target/release/glidex-install --prebuilt --ovs-profile kernel --no-qemu 2>&1",
        shell_quote(&dest)
    ));
    let log = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "glidex-install on {} failed:\n{log}",
        h.host
    );
    log
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_seed_script_writes_a_cidata_image_with_the_ping_loop() {
        let dir = std::env::temp_dir().join(format!("gxe2e-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("seed.img");
        let script = ping_seed_script("a", "10.89.77.3", out.to_str().unwrap());
        assert!(script.contains("ping -c1 -W1 10.89.77.3"));
        // Only where the tools are, as on a glidex host.
        let have = |c: &str| {
            Command::new("sh")
                .arg("-c")
                .arg(format!("command -v {c}"))
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if have("mkfs.vfat") && have("mcopy") {
            let st = run(Command::new("sh").arg("-c").arg(&script));
            assert!(st.status.success(), "{}", text(&st.stderr));
            let list =
                run(Command::new("mtype").args(["-i", out.to_str().unwrap(), "::user-data"]));
            let ud = text(&list.stdout);
            assert!(
                ud.starts_with("#cloud-config") && ud.contains("GXE2E-PING-OK"),
                "{ud}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_quoting_survives_single_quotes() {
        let out = run(Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s {}", shell_quote("it's \"ok\" $HOME"))));
        assert_eq!(text(&out.stdout), "it's \"ok\" $HOME");
    }

    /// An API on a Unix socket that answers each request with the next of
    /// `answers` (status, body), and gives back the requests it got.
    fn scripted(
        answers: Vec<(u16, Value)>,
    ) -> (PathBuf, std::thread::JoinHandle<Vec<(String, String)>>) {
        use std::io::{BufRead, BufReader, Read};
        let path = std::env::temp_dir().join(format!("gxe2e-{}.sock", uuid::Uuid::new_v4()));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let t = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in answers {
                let (stream, _) = listener.accept().unwrap();
                let mut r = BufReader::new(stream);
                let (mut first, mut len) = (String::new(), 0);
                r.read_line(&mut first).unwrap();
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = h.to_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap();
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                let first = first.trim_end_matches(" HTTP/1.1\r\n").to_string();
                seen.push((first, text(&b)));
                let body = body.to_string();
                write!(
                    r.get_mut(),
                    "HTTP/1.1 {status} x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
            seen
        });
        (path, t)
    }

    /// A VM's root disk is read before the VM goes, and purged after, on a
    /// hyperstor datastore only.
    #[test]
    fn a_deleted_vms_disk_is_purged_on_hyperstor() {
        for (driver, purged) in [
            ("DATASTORE_DRIVER_HYPERSTOR", true),
            ("DATASTORE_DRIVER_DIR", false),
        ] {
            let mut answers = vec![
                (200, json!({"vm": {"root_disk": "d1"}})),
                (200, json!({"disk": {"id": "d1", "datastore": "ds1"}})),
                (200, json!({})),
                (200, json!({})),
                (200, json!({"datastore": {"driver": driver}})),
            ];
            if purged {
                answers.push((200, json!({})));
            }
            let (sock, t) = scripted(answers);
            delete_vm_and_purge(&Api::Local(sock.clone()), "v1");
            let seen = t.join().unwrap();
            let _ = std::fs::remove_file(sock);
            assert_eq!(seen[3].0, "DELETE /vms/v1?wait=120");
            if purged {
                assert_eq!(seen[5].0, "POST /datastores/ds1/purge-disk");
                assert_eq!(seen[5].1, r#"{"disk":"d1"}"#);
            }
        }
    }

    /// A project still holding storage is asked for again; any other refusal
    /// ends it.
    #[test]
    fn a_projects_delete_waits_for_its_storage() {
        let delete = |answers: Vec<(u16, Value)>| {
            let (sock, t) = scripted(answers);
            let (timeout, every) = (Duration::from_secs(60), Duration::from_millis(1));
            let gone = delete_project(&Api::Local(sock.clone()), "p1", timeout, every);
            let _ = std::fs::remove_file(sock);
            (gone, t.join().unwrap().len())
        };
        let held = (409, json!({"error": "conflict"}));
        assert_eq!(
            delete(vec![held.clone(), held, (204, Value::Null)]),
            (true, 3)
        );
        assert_eq!(delete(vec![(403, json!({}))]), (false, 1));
    }
}
