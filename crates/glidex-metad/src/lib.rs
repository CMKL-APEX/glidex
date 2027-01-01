//! glidex-metad: the metadata endpoint guests reach at
//! `169.254.169.254:80` (spec/29-workload-identity.md W3, W11, §7).
//!
//! netd's rules bring a guest's request here (`glidex_ovs::metadata`), from
//! its VM port's own peer address. Over vsock (§7.2) a request comes
//! either from a Cloud Hypervisor VM's shim, through the relay socket,
//! naming its VM, or straight from a QEMU guest, known by its CID. metad
//! checks the request, then asks the control plane over `metad.sock`,
//! saying only who asked (`Caller`); the control plane finds the VM and
//! signs. metad holds no key, runs unprivileged, and parses guests' HTTP
//! outside the control plane.

pub mod vsock;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::header::{CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The header a request needs (W3): a guest web application tricked into
/// fetching a URL doesn't send it.
pub const FLAVOR_HEADER: &str = "metadata-flavor";
pub const FLAVOR: &str = "Glidex";
/// Requests a second per VM port, and the burst.
const RATE: f64 = 10.0;

pub struct Config {
    pub listen: SocketAddr,
    /// The control plane's `metad.sock`. Its owner is the control plane's
    /// user, which the VMs' shims run as: the relay takes only that user.
    pub control_plane: PathBuf,
    /// How long a guest agent's `wait` is held with nothing to say.
    pub agent_hold: Duration,
}

/// Where VM shims relay their guests' vsock connections (§7.2).
pub const RELAY_SOCKET: &str = "/run/glidex-metad/relay.sock";

/// The vsock port metad answers on (W15).
pub const VSOCK_PORT: u32 = 8775;

/// How long a guest agent's `wait` is held with nothing to say: under the
/// agent's own 30 s read timeout (spec/33-agent-sandboxes.md D26).
pub const AGENT_HOLD: Duration = Duration::from_secs(20);

/// Who a request comes from, as metad can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// A VM port's peer address, over the network (§7.1).
    Port(SocketAddr),
    /// A VM its shim named, over the relay (Cloud Hypervisor's vsock).
    Vm(String),
    /// A guest CID, over the host's vsock (QEMU).
    Cid(u32),
}

impl Caller {
    /// Its rate-limit bucket.
    fn key(&self) -> String {
        match self {
            Caller::Port(p) => format!("ip:{}", p.ip()),
            Caller::Vm(v) => format!("vm:{v}"),
            Caller::Cid(c) => format!("cid:{c}"),
        }
    }

    /// How the control plane is told.
    fn ask(&self) -> Value {
        match self {
            Caller::Port(p) => json!({ "peer": p.ip().to_string() }),
            Caller::Vm(v) => json!({ "vm": v }),
            Caller::Cid(c) => json!({ "cid": c }),
        }
    }
}

/// The VM a relayed connection's first line names: `vm <id>`.
pub fn relayed_vm(line: &str) -> Option<String> {
    let id = line.strip_suffix('\n')?.strip_prefix("vm ")?;
    (!id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| id.to_string())
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Index,
    Instance,
    Identity {
        audience: String,
        ttl: Option<u64>,
    },
    GlidexToken,
    /// The guest agent's open request (spec/33 D26): answered at once
    /// when the VM isn't `since`, else when there is something to do.
    AgentWait {
        since: Option<String>,
    },
    /// A fork's agent ran the post-fork hook (D27): a POST.
    AgentForked,
    /// The agent froze its guest's filesystems for a checkpoint (D29): a
    /// POST.
    AgentFrozen {
        checkpoint: String,
    },
}

/// The request's route, or why it is refused (§7).
pub fn route(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &hyper::HeaderMap,
) -> Result<Route, (StatusCode, &'static str)> {
    // Only the agent's reports are POSTs: the rest only read.
    let post = matches!(
        path.trim_end_matches('/'),
        "/v1/agent/forked" | "/v1/agent/frozen"
    );
    if *method != if post { Method::POST } else { Method::GET } {
        return Err((
            StatusCode::METHOD_NOT_ALLOWED,
            if post { "only POST" } else { "only GET" },
        ));
    }
    if headers.contains_key("forwarded") || headers.contains_key("x-forwarded-for") {
        return Err((StatusCode::FORBIDDEN, "a forwarded request is refused"));
    }
    if headers.get(FLAVOR_HEADER).and_then(|v| v.to_str().ok()) != Some(FLAVOR) {
        return Err((
            StatusCode::FORBIDDEN,
            "send the header Metadata-Flavor: Glidex",
        ));
    }
    let q: HashMap<String, String> = form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .into_owned()
        .collect();
    match path.trim_end_matches('/') {
        "" | "/v1" => Ok(Route::Index),
        "/v1/instance" => Ok(Route::Instance),
        "/v1/identity" => {
            let audience = q
                .get("audience")
                .filter(|a| !a.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "audience is required"))?
                .clone();
            let ttl = match q.get("ttl") {
                None => None,
                Some(t) => Some(
                    t.parse()
                        .map_err(|_| (StatusCode::BAD_REQUEST, "ttl is seconds"))?,
                ),
            };
            Ok(Route::Identity { audience, ttl })
        }
        "/v1/glidex/token" => Ok(Route::GlidexToken),
        "/v1/agent/wait" => Ok(Route::AgentWait {
            since: q.get("since").filter(|v| !v.is_empty()).cloned(),
        }),
        "/v1/agent/forked" => Ok(Route::AgentForked),
        "/v1/agent/frozen" => Ok(Route::AgentFrozen {
            checkpoint: q
                .get("checkpoint")
                .filter(|c| !c.is_empty())
                .ok_or((StatusCode::BAD_REQUEST, "checkpoint is required"))?
                .clone(),
        }),
        _ => Err((StatusCode::NOT_FOUND, "no such endpoint; see /v1/")),
    }
}

/// Per-caller token buckets.
#[derive(Default)]
pub struct Limiter {
    buckets: Mutex<HashMap<String, (Instant, f64)>>,
}

impl Limiter {
    /// Whether `caller` may make one more request now.
    pub fn take(&self, caller: &str) -> bool {
        self.take_at(caller, Instant::now())
    }

    fn take_at(&self, caller: &str, now: Instant) -> bool {
        let mut b = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() > 65_536 {
            b.clear();
        }
        let (last, tokens) = b.entry(caller.to_string()).or_insert((now, RATE));
        let refill = now.duration_since(*last).as_secs_f64() * RATE;
        *tokens = (*tokens + refill).min(RATE);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

fn reply(status: StatusCode, content_type: &'static str, body: Bytes) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = status;
    r.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    r
}

fn error(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    reply(
        status,
        "application/json",
        Bytes::from(json!({ "error": message }).to_string()),
    )
}

/// POST `body` to the control plane's `path` over `sock`.
pub async fn ask_control_plane(
    sock: &Path,
    path: &str,
    body: &Value,
) -> std::io::Result<(StatusCode, Bytes)> {
    let io_err = |e: &dyn std::fmt::Display| std::io::Error::other(e.to_string());
    let stream = tokio::net::UnixStream::connect(sock).await?;
    let (mut send, conn) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .map_err(|e| io_err(&e))?;
    tokio::spawn(conn);
    let req = Request::post(path)
        .header("host", "glidex-control-plane")
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(|e| io_err(&e))?;
    let resp = send.send_request(req).await.map_err(|e| io_err(&e))?;
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| io_err(&e))?
        .to_bytes();
    Ok((status, bytes))
}

/// Answer one guest request from `caller`.
pub async fn handle<B>(
    cfg: &Config,
    limiter: &Limiter,
    caller: &Caller,
    req: Request<B>,
) -> Response<Full<Bytes>> {
    // Over the network, only from a VM port's own peer address: netd's
    // SNAT (§7.1).
    if let Caller::Port(peer) = caller {
        let from_port = match peer.ip() {
            IpAddr::V4(a) => glidex_ovs::metadata::index_of(a).is_some(),
            IpAddr::V6(_) => false,
        };
        if !from_port {
            return error(StatusCode::FORBIDDEN, "not from a VM port");
        }
    }
    if !limiter.take(&caller.key()) {
        return error(StatusCode::TOO_MANY_REQUESTS, "slow down");
    }
    let route = match route(
        req.method(),
        req.uri().path(),
        req.uri().query(),
        req.headers(),
    ) {
        Ok(r) => r,
        Err((s, m)) => return error(s, m),
    };
    let ask = |extra: Value| {
        let mut v = caller.ask();
        if let (Value::Object(m), Value::Object(e)) = (&mut v, extra) {
            m.extend(e);
        }
        v
    };
    match &route {
        Route::AgentWait { since } => return agent_wait(cfg, caller, since.as_deref()).await,
        Route::AgentForked => {
            return agent_report(cfg, caller, "/v1/agent/forked", json!({})).await;
        }
        Route::AgentFrozen { checkpoint } => {
            let extra = json!({ "checkpoint": checkpoint });
            return agent_report(cfg, caller, "/v1/agent/frozen", extra).await;
        }
        _ => {}
    }
    let (path, body) = match &route {
        Route::Index => {
            return reply(
                StatusCode::OK,
                "application/json",
                Bytes::from(
                    json!({ "endpoints": ["/v1/instance", "/v1/identity?audience=…[&ttl=…]", "/v1/glidex/token", "/v1/agent/wait[?since=…]", "/v1/agent/forked", "/v1/agent/frozen?checkpoint=…"] })
                        .to_string(),
                ),
            );
        }
        Route::Instance => ("/v1/instance", ask(json!({}))),
        Route::Identity { audience, ttl } => (
            "/v1/identity",
            ask(json!({ "audience": audience, "ttl": ttl })),
        ),
        Route::GlidexToken => ("/v1/glidex/token", ask(json!({}))),
        Route::AgentWait { .. } | Route::AgentForked | Route::AgentFrozen { .. } => {
            unreachable!("answered above")
        }
    };
    match ask_control_plane(&cfg.control_plane, path, &body).await {
        Ok((status, bytes)) if status.is_success() && route_is_identity(&route) => {
            // The token alone, as `application/jwt`.
            let token = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["token"].as_str().map(str::to_string))
                .unwrap_or_default();
            reply(StatusCode::OK, "application/jwt", Bytes::from(token))
        }
        Ok((status, bytes)) => reply(status, "application/json", bytes),
        Err(e) => {
            tracing::warn!("the control plane: {e}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the control plane isn't answering",
            )
        }
    }
}

/// A guest agent's `wait` (spec/33-agent-sandboxes.md D26, D27, D29):
/// only over vsock, where the VM is known by its device and a fork's
/// network is held down. The answer names the VM, its hostname and what
/// to do. In a fork whose post-fork hook is still to run it is `fork`, at
/// once, with what the hook needs: the control plane's NICs, and here 64
/// random bytes and the host's time. Otherwise the control plane holds a
/// `since` that is this VM until it has an order for it (a checkpoint's
/// `freeze` or `thaw`), or for `agent_hold`, then says `none`.
async fn agent_wait(cfg: &Config, caller: &Caller, since: Option<&str>) -> Response<Full<Bytes>> {
    if let Caller::Port(_) = caller {
        return error(
            StatusCode::FORBIDDEN,
            "the guest agent asks over vsock only",
        );
    }
    let mut ask = caller.ask();
    ask["since"] = json!(since);
    ask["hold_ms"] = json!(cfg.agent_hold.as_millis() as u64);
    let mut a = match ask_control_plane(&cfg.control_plane, "/v1/agent/wait", &ask).await {
        Ok((status, bytes)) if status.is_success() => {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) if v["vm_id"].is_string() => v,
                _ => return error(StatusCode::BAD_GATEWAY, "the control plane named no VM"),
            }
        }
        Ok((status, bytes)) => return reply(status, "application/json", bytes),
        Err(e) => {
            tracing::warn!("the control plane: {e}");
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the control plane isn't answering",
            );
        }
    };
    if a["fork"].is_object() {
        let random = match host_random() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("/dev/urandom: {e}");
                return error(StatusCode::SERVICE_UNAVAILABLE, "no random bytes");
            }
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        a["fork"]["random"] = Value::from(random);
        a["fork"]["time_ns"] = Value::from(now.as_nanos() as u64);
        a["action"] = Value::from("fork");
    } else if !a["action"].is_string() {
        a["action"] = Value::from("none");
    }
    reply(
        StatusCode::OK,
        "application/json",
        Bytes::from(a.to_string()),
    )
}

/// 64 bytes from the host's RNG, as hex: the fork's guest mixes them into
/// its own (D27).
fn host_random() -> std::io::Result<String> {
    use std::io::Read;
    let mut b = [0u8; 64];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// The agent reports, over vsock only: a fork's post-fork hook done (D27),
/// and the control plane brings its NICs up; or its filesystems frozen
/// for a checkpoint (D29), which then goes on.
async fn agent_report(
    cfg: &Config,
    caller: &Caller,
    path: &str,
    extra: Value,
) -> Response<Full<Bytes>> {
    if let Caller::Port(_) = caller {
        return error(
            StatusCode::FORBIDDEN,
            "the guest agent asks over vsock only",
        );
    }
    let mut ask = caller.ask();
    if let (Value::Object(m), Value::Object(e)) = (&mut ask, extra) {
        m.extend(e);
    }
    match ask_control_plane(&cfg.control_plane, path, &ask).await {
        Ok((status, bytes)) => reply(status, "application/json", bytes),
        Err(e) => {
            tracing::warn!("the control plane: {e}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "the control plane isn't answering",
            )
        }
    }
}

fn route_is_identity(r: &Route) -> bool {
    matches!(r, Route::Identity { .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> hyper::HeaderMap {
        let mut h = hyper::HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_static(v));
        }
        h
    }

    #[test]
    fn routes_and_refusals() {
        let ok = headers(&[("metadata-flavor", "Glidex")]);
        let get = Method::GET;
        assert_eq!(route(&get, "/v1/", None, &ok), Ok(Route::Index));
        assert_eq!(route(&get, "/v1/instance", None, &ok), Ok(Route::Instance));
        assert_eq!(
            route(
                &get,
                "/v1/identity",
                Some("audience=sts.amazonaws.com&ttl=600"),
                &ok
            ),
            Ok(Route::Identity {
                audience: "sts.amazonaws.com".into(),
                ttl: Some(600)
            })
        );
        assert_eq!(
            route(&get, "/v1/glidex/token", None, &ok),
            Ok(Route::GlidexToken)
        );
        assert_eq!(
            route(&get, "/v1/agent/wait", Some("since=v1"), &ok),
            Ok(Route::AgentWait {
                since: Some("v1".into())
            })
        );
        assert_eq!(
            route(&get, "/v1/agent/wait", Some("since="), &ok),
            Ok(Route::AgentWait { since: None })
        );
        // The header, exactly.
        for h in [headers(&[]), headers(&[("metadata-flavor", "glidex")])] {
            assert_eq!(
                route(&get, "/v1/instance", None, &h).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
        }
        // Forwarded through a proxy in the guest.
        for fwd in ["forwarded", "x-forwarded-for"] {
            let h = headers(&[("metadata-flavor", "Glidex"), (fwd, "10.0.0.1")]);
            assert_eq!(
                route(&get, "/v1/instance", None, &h).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            route(&Method::POST, "/v1/instance", None, &ok)
                .unwrap_err()
                .0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            route(&Method::POST, "/v1/agent/forked", None, &ok),
            Ok(Route::AgentForked)
        );
        assert_eq!(
            route(&get, "/v1/agent/forked", None, &ok).unwrap_err().0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            route(
                &Method::POST,
                "/v1/agent/frozen",
                Some("checkpoint=k1"),
                &ok
            ),
            Ok(Route::AgentFrozen {
                checkpoint: "k1".into()
            })
        );
        assert_eq!(
            route(&Method::POST, "/v1/agent/frozen", None, &ok)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            route(&get, "/v1/identity", None, &ok).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            route(&get, "/v1/identity", Some("audience=a&ttl=x"), &ok)
                .unwrap_err()
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            route(&get, "/v2/x", None, &ok).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn ten_a_second_per_port() {
        let l = Limiter::default();
        let (a, b) = ("ip:169.254.192.1", "ip:169.254.192.2");
        let t = Instant::now();
        for _ in 0..10 {
            assert!(l.take_at(a, t));
        }
        assert!(!l.take_at(a, t));
        assert!(l.take_at(b, t), "another port has its own");
        assert!(l.take_at(a, t + std::time::Duration::from_millis(150)));
    }

    #[tokio::test]
    async fn only_vm_ports_and_the_control_plane_answers() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("metad.sock");
        // A control plane that answers an identity token.
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        |req: Request<hyper::body::Incoming>| async move {
                            let path = req.uri().path().to_string();
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let asked: Value = serde_json::from_slice(&body).unwrap();
                            assert!(
                                asked["peer"] == "169.254.192.3"
                                    || asked["vm"] == "v1"
                                    || asked["cid"] == 7,
                                "{asked}"
                            );
                            let out = match path.as_str() {
                                "/v1/identity" => {
                                    json!({ "token": format!("jwt-for-{}", asked["audience"].as_str().unwrap()) })
                                }
                                _ => json!({ "vm_id": "v1" }),
                            };
                            Ok::<_, std::convert::Infallible>(Response::new(Full::new(
                                Bytes::from(out.to_string()),
                            )))
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(s), svc)
                        .await;
                });
            }
        });
        let cfg = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            control_plane: sock,
            agent_hold: Duration::from_millis(200),
        };
        let limiter = Limiter::default();
        let get = |uri: &str| {
            Request::get(uri)
                .header("metadata-flavor", "Glidex")
                .body(())
                .unwrap()
        };
        let port: SocketAddr = "169.254.192.3:40000".parse().unwrap();
        let r = handle(
            &cfg,
            &limiter,
            &Caller::Port(port),
            get("/v1/identity?audience=vault"),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[CONTENT_TYPE], "application/jwt");
        let body = r.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body, "jwt-for-vault");
        // Not a VM port's peer address: refused before the control plane.
        for peer in [
            "10.88.0.5:40000",
            "169.254.169.254:40000",
            "127.0.0.1:40000",
        ] {
            let caller = Caller::Port(peer.parse().unwrap());
            let r = handle(&cfg, &limiter, &caller, get("/v1/instance")).await;
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{peer}");
        }
        // Over vsock: the VM its shim named, or the guest's CID.
        for caller in [Caller::Vm("v1".into()), Caller::Cid(7)] {
            let r = handle(&cfg, &limiter, &caller, get("/v1/instance")).await;
            assert_eq!(r.status(), StatusCode::OK, "{caller:?}");
        }
    }

    /// A guest agent's wait: refused over the network; answered at once
    /// for a caller that isn't the VM it last saw (a fork, D27), held for
    /// one that is; a checkpoint's order passed on, and the agent's
    /// reports relayed (D29).
    #[tokio::test]
    async fn an_agent_waits_over_vsock_and_learns_its_vm() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("metad.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // The control plane: `f2` is a fork whose hook is still to run.
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(
                        |req: Request<hyper::body::Incoming>| async move {
                            let path = req.uri().path().to_string();
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let asked: Value = serde_json::from_slice(&body).unwrap();
                            let vm = asked["vm"].as_str().unwrap_or("by-cid").to_string();
                            let answer = match (path.as_str(), vm.as_str()) {
                                ("/v1/agent/wait", "f2") => json!({ "vm_id": vm, "hostname": "h",
                                    "fork": { "nics": [{ "was": "02:00:00:00:00:01", "mac": "02:00:00:00:00:02" }] } }),
                                ("/v1/agent/wait", "c1") => json!({ "vm_id": vm, "hostname": "h",
                                    "action": "freeze", "checkpoint": "k1" }),
                                ("/v1/agent/wait", _) => {
                                    // The control plane holds the agent it knows.
                                    if asked["since"] == vm {
                                        let ms = asked["hold_ms"].as_u64().unwrap();
                                        tokio::time::sleep(Duration::from_millis(ms)).await;
                                    }
                                    json!({ "vm_id": vm, "hostname": "h" })
                                }
                                ("/v1/agent/forked", _) => json!({ "nics_up": 1 }),
                                ("/v1/agent/frozen", _) => json!({ "frozen": asked["checkpoint"] }),
                                (p, _) => panic!("asked {p}"),
                            };
                            Ok::<_, std::convert::Infallible>(Response::new(Full::new(
                                Bytes::from(answer.to_string()),
                            )))
                        },
                    );
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(s), svc)
                        .await;
                });
            }
        });
        let hold = Duration::from_millis(300);
        let cfg = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            control_plane: sock,
            agent_hold: hold,
        };
        let limiter = Limiter::default();
        let wait = |q: &str| {
            Request::get(format!("/v1/agent/wait{q}"))
                .header("metadata-flavor", "Glidex")
                .body(())
                .unwrap()
        };
        let forked = || {
            Request::post("/v1/agent/forked")
                .header("metadata-flavor", "Glidex")
                .body(())
                .unwrap()
        };
        let body = |r: Response<Full<Bytes>>| async move {
            let b = r.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&b).unwrap()
        };
        let port = Caller::Port("169.254.192.3:40000".parse().unwrap());
        let r = handle(&cfg, &limiter, &port, wait("")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = handle(&cfg, &limiter, &port, forked()).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        let vm = Caller::Vm("f1".into());
        for q in ["", "?since=p1"] {
            let t = Instant::now();
            let r = handle(&cfg, &limiter, &vm, wait(q)).await;
            assert!(t.elapsed() < hold, "{q:?} answered at once");
            assert_eq!(r.status(), StatusCode::OK);
            assert_eq!(
                body(r).await,
                json!({ "vm_id": "f1", "hostname": "h", "action": "none" })
            );
        }
        let t = Instant::now();
        let r = handle(&cfg, &limiter, &vm, wait("?since=f1")).await;
        assert!(t.elapsed() >= hold, "held while nothing changed");
        assert_eq!(r.status(), StatusCode::OK);
        let r = handle(&cfg, &limiter, &Caller::Cid(7), wait("")).await;
        assert_eq!(r.status(), StatusCode::OK, "a QEMU guest by its CID");

        // A fork: answered at once, even for the VM it last saw, with what
        // its hook needs; its report goes to the control plane.
        let fork = Caller::Vm("f2".into());
        let t = Instant::now();
        let v = body(handle(&cfg, &limiter, &fork, wait("?since=f2")).await).await;
        assert!(t.elapsed() < hold);
        assert_eq!(v["action"], "fork");
        assert_eq!(v["fork"]["nics"][0]["mac"], "02:00:00:00:00:02");
        assert_eq!(v["fork"]["random"].as_str().unwrap().len(), 128);
        assert!(v["fork"]["time_ns"].as_u64().unwrap() > 1_700_000_000_000_000_000);
        let r = handle(&cfg, &limiter, &fork, forked()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body(r).await, json!({ "nics_up": 1 }));

        // A checkpoint's freeze, and the report naming it.
        let c1 = Caller::Vm("c1".into());
        let v = body(handle(&cfg, &limiter, &c1, wait("?since=c1")).await).await;
        assert_eq!(
            (&v["action"], &v["checkpoint"]),
            (&json!("freeze"), &json!("k1"))
        );
        let frozen = |q: &str| {
            Request::post(format!("/v1/agent/frozen{q}"))
                .header("metadata-flavor", "Glidex")
                .body(())
                .unwrap()
        };
        let r = handle(&cfg, &limiter, &c1, frozen("?checkpoint=k1")).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body(r).await, json!({ "frozen": "k1" }));
        let r = handle(&cfg, &limiter, &c1, frozen("")).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        let r = handle(&cfg, &limiter, &port, frozen("?checkpoint=k1")).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn a_relayed_connection_names_one_vm() {
        let id = "0f0f0f0f-1111-2222-3333-444455556666";
        assert_eq!(relayed_vm(&format!("vm {id}\n")), Some(id.into()));
        for bad in [
            format!("vm {id}"),
            "vm \n".into(),
            "cid 3\n".into(),
            "vm ../x\n".into(),
            format!("vm {}\n", "a".repeat(65)),
        ] {
            assert_eq!(relayed_vm(&bad), None, "{bad:?}");
        }
    }
}
