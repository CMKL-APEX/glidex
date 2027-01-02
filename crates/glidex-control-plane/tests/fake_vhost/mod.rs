//! A node's `hyperstor-vhost` for tests: its control socket's `hello`,
//! `list`, `attach` and `detach`, and each attached volume served over
//! vhost-user from a file, by `glidex-volume-nbd`'s stand-in back end. The
//! volumes, and who holds each, are the fake hyperstor cluster's
//! (`datastore::hyperstor_fake`), so the two agree, and several nodes'
//! services share them.

#[path = "../../../glidex-volume-nbd/tests/standin/mod.rs"]
pub mod standin;

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Volume id → its size, how many were made before it (one made anew is
/// another volume, empty), and who holds it.
pub type Volumes = Arc<Mutex<BTreeMap<String, (u64, u64, Option<String>)>>>;

/// What the next attached volume's back end does wrong, and how slowly it
/// answers.
#[derive(Default, Clone, Copy)]
pub struct Trouble {
    pub fault: Option<(u64, standin::Fault)>,
    pub pace: Duration,
}

pub struct FakeVhost {
    /// Its sockets' directory: `GLIDEX_HYPERSTOR_VHOST_DIR`.
    pub dir: PathBuf,
    data: PathBuf,
    volumes: Volumes,
    attached: Mutex<BTreeMap<String, standin::StandIn>>,
    trouble: Mutex<Trouble>,
    /// Each request's `op`, in order.
    pub asked: Mutex<Vec<String>>,
}

// Each of its users leaves some of it unused.
#[allow(dead_code)]
impl FakeVhost {
    /// A node's service over `volumes`, whose bytes are files in `data`.
    pub fn start(dir: &Path, data: &Path, volumes: Volumes) -> Arc<FakeVhost> {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::create_dir_all(data).unwrap();
        let v = Arc::new(FakeVhost {
            dir: dir.into(),
            data: data.into(),
            volumes,
            attached: Mutex::default(),
            trouble: Mutex::default(),
            asked: Mutex::default(),
        });
        v.listen();
        v
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("control.sock")
    }

    /// The service is there (again).
    pub fn listen(self: &Arc<Self>) {
        let _ = std::fs::remove_file(self.socket());
        let l = UnixListener::bind(self.socket()).unwrap();
        let v = Arc::downgrade(self);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let (Ok(s), Some(v)) = (s, v.upgrade()) else {
                    return;
                };
                v.answer(s);
            }
        });
    }

    /// The service can't be reached, until [`Self::listen`].
    pub fn hide(&self) {
        std::fs::remove_file(self.socket()).unwrap();
    }

    pub fn trouble(&self, t: Trouble) {
        *self.trouble.lock().unwrap() = t;
    }

    /// Answers volume `id`'s requests this slowly from now on.
    pub fn pace(&self, id: &str, pace: Duration) {
        if let Some(s) = self.attached.lock().unwrap().get(id) {
            *s.control.pace.lock().unwrap() = pace;
        }
    }

    /// How many requests the back end of `id` has served.
    pub fn served(&self, id: &str) -> u64 {
        let a = self.attached.lock().unwrap();
        a.get(id).map_or(0, |s| *s.control.served.lock().unwrap())
    }

    pub fn attached(&self) -> Vec<String> {
        self.attached.lock().unwrap().keys().cloned().collect()
    }

    /// The bytes of volume `id`, as it is now.
    pub fn file(&self, id: &str) -> PathBuf {
        let made = self.volumes.lock().unwrap().get(id).map_or(0, |v| v.1);
        self.data.join(format!("{id}-{made}"))
    }

    fn answer(&self, mut s: UnixStream) {
        let mut line = String::new();
        if BufReader::new(&s).read_line(&mut line).is_err() {
            return;
        }
        let Ok(r) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let op = r["op"].as_str().unwrap_or_default().to_string();
        self.asked.lock().unwrap().push(op.clone());
        let args = &r["args"];
        let id = args["volume"].as_str().unwrap_or_default();
        let err = |code: &str, m: String| json!({"error": {"code": code, "message": m}});
        let a = match op.as_str() {
            "hello" => json!({"ok": {"protocol": 6, "features": [], "identity": "a test's"}}),
            "list" => {
                let disks: Vec<Value> = self
                    .attached()
                    .iter()
                    .map(|v| json!({"volume": v, "role": "holder"}))
                    .collect();
                json!({"ok": {"disks": disks}})
            }
            "attach" => {
                let me = format!("vhost:{}", args["holder"].as_str().unwrap_or_default());
                let mut volumes = self.volumes.lock().unwrap();
                let mut attached = self.attached.lock().unwrap();
                match (volumes.get_mut(id), attached.get(id)) {
                    (None, _) => err("not_found", format!("no volume {id}")),
                    (_, Some(s)) => json!({"ok": {"socket": s.socket}}),
                    (Some((_, _, Some(h))), _) if args["take"] != "preempt" => {
                        let mut e = err("held", format!("volume {id} is held by {h}"));
                        e["error"]["holder"] = h.clone().into();
                        e
                    }
                    (Some((size, made, holder)), None) => {
                        *holder = Some(me);
                        let file = self.data.join(format!("{id}-{made}"));
                        let s = standin::serve(&self.dir, &file, *size, Default::default());
                        let t = std::mem::take(&mut *self.trouble.lock().unwrap());
                        if let Some((after, f)) = t.fault {
                            s.control.fault(after, f);
                        }
                        *s.control.pace.lock().unwrap() = t.pace;
                        let a = json!({"ok": {"socket": s.socket}});
                        attached.insert(id.to_string(), s);
                        a
                    }
                }
            }
            "detach" => match self.attached.lock().unwrap().remove(id) {
                None => err("not_attached", format!("volume {id} isn't attached here")),
                Some(s) => {
                    s.control.hang_up();
                    if let Some(v) = self.volumes.lock().unwrap().get_mut(id) {
                        v.2 = None;
                    }
                    json!({"ok": {}})
                }
            },
            _ => err("invalid", format!("the fake doesn't do {op}")),
        };
        let _ = writeln!(s, "{a}");
    }
}
