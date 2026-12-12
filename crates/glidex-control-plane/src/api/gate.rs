//! Reads and writes in a cluster (spec/14-clustering.md §6.4).
//!
//! A server that takes a request has already authenticated it. A write on a
//! follower is forwarded, whole, to the leader over :8842 with the
//! authenticated principal in `X-Glidex-Principal`; the leader trusts that
//! header only on a connection from a server certificate. A read first waits
//! until this server has applied everything committed before it arrived (a
//! ReadIndex round trip, batched), unless the caller asks for a local, possibly
//! stale, read with `X-Glidex-Consistency: local`.

use super::{AppState, Listener, err, is_safe};
use crate::auth::{AuthError, Principal};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use bytes::Bytes;
use http_body_util::StreamBody;
use hyper::body::Frame;
use std::time::Duration;

pub const PRINCIPAL_HEADER: &str = "x-glidex-principal";
pub const CONSISTENCY_HEADER: &str = "x-glidex-consistency";
pub const REVISION_HEADER: &str = "x-glidex-revision";
const MAX_FORWARDED_BODY: usize = 32 << 20;
/// How long a forwarded request may take beyond any wait it asks for:
/// the leader's own work and the round trip.
const FORWARD_MARGIN: Duration = Duration::from_secs(10);
/// The longest wait a forwarded request is given; the services cap
/// `wait_secs` at this too.
const MAX_FORWARD_WAIT: Duration = Duration::from_secs(300);

/// What an RPC needs to arrive at the leader as it was sent: the
/// protocol's own headers (deadlines, compression, gRPC-Web marker).
pub(crate) const RPC_REQUEST_HEADERS: &[&str] = &[
    "te",
    "grpc-timeout",
    "grpc-encoding",
    "grpc-accept-encoding",
    "connect-protocol-version",
    "connect-timeout-ms",
    "connect-content-encoding",
    "connect-accept-encoding",
    "content-encoding",
    "accept-encoding",
    "x-grpc-web",
];

/// RPC response headers to pass back: a trailers-only gRPC reply carries
/// its status in headers.
const RPC_RESPONSE_HEADERS: &[&str] = &[
    "grpc-status",
    "grpc-message",
    "grpc-status-details-bin",
    "grpc-encoding",
    "content-encoding",
    "connect-content-encoding",
];

/// Routes whose handlers read the browser's own cookies, not a session:
/// the account list, passkey ceremonies and logins through an IdP, which
/// the leader runs.
fn browser_cookies(path: &str) -> bool {
    path.starts_with("/auth/accounts")
        || path.starts_with("/auth/passkeys/")
        || path.starts_with("/auth/invitation/passkey/")
        || is_idp_login(path)
}

/// A browser login through an IdP keeps its state (the `state`, nonce and
/// PKCE verifier) in memory on the server that starts it, and the IdP sends
/// the browser back to whichever server the load balancer picks: the
/// leader runs both ends, as it does passkey ceremonies. The starts by
/// POST (an invitation's, adding a sign-in) go there as writes already.
fn is_idp_login(path: &str) -> bool {
    if matches!(path, "/auth/oidc/start" | "/auth/oidc/callback") {
        return true;
    }
    let one = |prefix: &str| {
        path.strip_prefix(prefix)
            .and_then(|r| {
                r.strip_suffix("/start")
                    .or_else(|| r.strip_suffix("/callback"))
            })
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    };
    one("/auth/c/") || one("/auth/t/")
}

/// Console tickets are the leader's, which redeems them for whichever
/// server takes the WebSocket (spec/11-security.md decision 21): issue them
/// there, though asking for one changes nothing.
fn is_console_ticket(path: &str) -> bool {
    path == "/glidex.vm.v1.VmService/CreateConsoleTicket"
        || path
            .strip_prefix("/vms/")
            .and_then(|r| r.strip_suffix("/console/ticket"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Routes that need no cluster at all.
fn needs_no_barrier(path: &str) -> bool {
    path == "/health" || path == "/auth/methods" || path == "/auth/server-info"
}

/// Routes about *this host*: they act on its netd, PCI bus or controllers
/// and are never forwarded.
fn is_host_local(path: &str) -> bool {
    path.starts_with("/ovs")
        || path.starts_with("/glidex.host.v1.")
        || path.starts_with("/pci-devices")
        || path.starts_with("/system/")
        || path == "/metrics"
        || matches!(
            path,
            "/cluster/init"
                | "/cluster/join"
                | "/cluster/snapshot"
                | "/cluster/leave"
                | "/cluster/rejoin"
                | "/glidex.cluster.v1.ClusterService/InitCluster"
                | "/glidex.cluster.v1.ClusterService/JoinCluster"
                | "/glidex.cluster.v1.ClusterService/LeaveCluster"
                | "/glidex.cluster.v1.ClusterService/RejoinCluster"
        )
}

pub fn principal_header(p: &Principal) -> Option<String> {
    let mut p = p.clone();
    // The CSRF value is checked where the browser spoke to us.
    p.csrf = None;
    serde_json::to_vec(&p)
        .ok()
        .map(|j| base64::engine::general_purpose::STANDARD.encode(j))
}

/// The principal a forwarding server vouches for; `None` for a request that
/// carries none (a login).
pub fn forwarded_principal(headers: &HeaderMap) -> Result<Option<Principal>, AuthError> {
    let Some(v) = headers.get(PRINCIPAL_HEADER) else {
        return Ok(None);
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(v.as_bytes())
        .map_err(|_| AuthError::Invalid("bad forwarded principal".into()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| AuthError::Invalid("bad forwarded principal".into()))
}

fn unavailable(code: &str, msg: &str) -> Response {
    let mut r = err(StatusCode::SERVICE_UNAVAILABLE, code, msg).into_response();
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    r
}

/// The runtime (`cluster`) is let go before the handler runs: a handler may
/// replace it (`cluster rejoin`), which waits for every holder of the old
/// one to let go of its Raft log (glidex#631).
pub async fn cluster_gate(State(app): State<AppState>, req: Request, next: Next) -> Response {
    let Some(cluster) = app.manager.cluster() else {
        return next.run(req).await;
    };
    let listener = req
        .extensions()
        .get::<Listener>()
        .copied()
        .unwrap_or(Listener::Tcp);
    // The leader executing a request a server forwarded, or a node's own host.
    if listener == Listener::Cluster || cluster.node.is_none() {
        let Some(_counted) = LeaderWrite::enter(&cluster, req.uri().path()).await else {
            // A write forwarded during a handover goes back to be sent on to
            // the new leader.
            let leader = cluster.leader_addr();
            return (
                StatusCode::MISDIRECTED_REQUEST,
                axum::Json(serde_json::json!({ "error": "not_leader", "message": "this server is not the leader", "leader": leader })),
            )
                .into_response();
        };
        drop(cluster);
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if is_host_local(&path)
        || super::rpc::is_local(&path)
        || req.headers().get(header::UPGRADE).is_some()
    {
        drop(cluster);
        return next.run(req).await;
    }
    // An RPC is always a POST: its operation says whether it reads or
    // writes (spec/18-grpc.md G-D6). Streams are reads served here.
    let read = match glidex_api::rpc(&path) {
        Some(op) => op.kind == glidex_api::Kind::Read || op.streaming,
        None => is_safe(req.method()),
    } && !is_console_ticket(&path)
        && !is_idp_login(&path);
    if read {
        if needs_no_barrier(&path) {
            drop(cluster);
            return next.run(req).await;
        }
        let local = req
            .headers()
            .get(CONSISTENCY_HEADER)
            .and_then(|v| v.to_str().ok())
            == Some("local");
        if !local && let Err(e) = cluster.read_barrier().await {
            return unavailable(
                "cluster_unavailable",
                &format!(
                    "no quorum to read through ({e}); retry, or ask for a stale read with X-Glidex-Consistency: local"
                ),
            );
        }
        drop(cluster);
        let mut resp = next.run(req).await;
        if let Ok(v) = HeaderValue::from_str(&app.manager.database().revision().to_string()) {
            resp.headers_mut().insert(REVISION_HEADER, v);
        }
        return resp;
    }
    if cluster.is_leader()
        && let Some(_counted) = LeaderWrite::enter(&cluster, req.uri().path()).await
    {
        drop(cluster);
        return next.run(req).await;
    }
    forward(&app, cluster, req).await
}

/// An API write this leader runs, counted while it runs (D38): a leadership
/// transfer waits for the writes counted, and a write that finds one
/// running waits for it, so no write is caught half way by the pause.
struct LeaderWrite(Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>);

impl LeaderWrite {
    /// Count the write in, waiting out a transfer. `None`: this server no
    /// longer leads after one. Counted before the transfer flag is read, as
    /// the transfer sets the flag before it reads the count. The transfer's
    /// own request and a node without Raft aren't counted.
    async fn enter(cluster: &crate::cluster::Cluster, path: &str) -> Option<LeaderWrite> {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(node) = cluster.node.clone() else {
            return Some(LeaderWrite(None));
        };
        if path == "/cluster/transfer-leader"
            || glidex_api::rpc(path).is_some_and(|o| o.action == "transferLeader")
        {
            return Some(LeaderWrite(None));
        }
        loop {
            let n = cluster.leader_writes.clone();
            n.fetch_add(1, SeqCst);
            let counted = LeaderWrite(Some(n));
            if !*cluster.transfer.borrow() {
                return Some(counted);
            }
            drop(counted);
            cluster
                .transfer_settled(crate::cluster::transfer::settle_limit(&node))
                .await;
            if !node.is_leader() {
                return None;
            }
        }
    }
}

impl Drop for LeaderWrite {
    fn drop(&mut self) {
        if let Some(n) = &self.0 {
            n.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

async fn forward(
    _app: &AppState,
    cluster: std::sync::Arc<crate::cluster::Cluster>,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let body: Bytes = match axum::body::to_bytes(Body::new(body), MAX_FORWARDED_BODY).await {
        Ok(b) => b,
        Err(_) => {
            return err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "request body too large",
            )
            .into_response();
        }
    };
    let pq = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    let path = format!("/fwd{pq}");
    let mut headers: Vec<(&str, String)> = Vec::new();
    let op = glidex_api::rpc(parts.uri.path());
    let deadline = forward_deadline(&parts.headers, parts.uri.query(), &body, op);
    let rpc = op.is_some();
    let rpc_headers: &[&str] = if rpc { RPC_REQUEST_HEADERS } else { &[] };
    for name in [
        "content-type",
        // An upload's range (`PUT /images/uploads/{id}`).
        "content-range",
        "accept",
        "if-match",
        "x-request-id",
        "user-agent",
    ]
    .iter()
    .chain(rpc_headers)
    {
        if let Some(v) = parts.headers.get(*name).and_then(|v| v.to_str().ok()) {
            // HTTP/2 allows no other `te` (RFC 9113 §8.2.2).
            if *name == "te" && v != "trailers" {
                continue;
            }
            headers.push((name, v.to_string()));
        }
    }
    // The page's origin: the leader skips its Origin check for a forwarded
    // request, but an account change and a passkey ceremony read it.
    if let Some(v) = parts
        .headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        headers.push(("origin", v.to_string()));
    }
    // A browser's account list and passkey ceremonies live in its cookies.
    if browser_cookies(parts.uri.path()) {
        // HTTP/2 may split cookies over several headers; HTTP/1.1 takes one.
        let cookies: Vec<&str> = parts
            .headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        if !cookies.is_empty() {
            headers.push(("cookie", cookies.join("; ")));
        }
    }
    // Another organization's peer (a directory, a cluster) signs each
    // request with an assertion the handler verifies, not a login this
    // server could pass on as a principal: the leader needs it as sent.
    if let Some(v) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.starts_with(glidex_trust::peer::SCHEME))
    {
        headers.push(("authorization", v.to_string()));
    }
    if let Some(p) = parts
        .extensions
        .get::<Principal>()
        .and_then(principal_header)
    {
        headers.push((PRINCIPAL_HEADER, p));
    }
    let listener = parts
        .extensions
        .get::<Listener>()
        .copied()
        .unwrap_or(Listener::Tcp);
    let secure = match listener {
        Listener::Tcp => true,
        Listener::Ui => {
            parts
                .headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                == Some("https")
        }
        _ => false,
    };
    headers.push(("x-glidex-secure", secure.to_string()));
    if let Some(ip) = parts.extensions.get::<super::ClientAddr>() {
        headers.push(("x-forwarded-for", ip.0.ip().to_string()));
    }

    let mut leader = match cluster.leader_addr() {
        Some(l) => Some(l),
        None => {
            cluster
                .wait_for_leader(std::time::Duration::from_secs(3))
                .await
        }
    };
    for attempt in 0..2 {
        let Some(addr) = leader.clone() else {
            return unavailable("cluster_unavailable", "the cluster has no leader right now");
        };
        match cluster
            .client
            .request_timeout(
                crate::cluster::net::Target::server(&addr),
                parts.method.clone(),
                &path,
                &headers,
                body.clone(),
                deadline,
            )
            .await
        {
            Ok(r) if r.status == StatusCode::MISDIRECTED_REQUEST && attempt == 0 => {
                leader = serde_json::from_slice::<serde_json::Value>(&r.body)
                    .ok()
                    .and_then(|v| v["leader"].as_str().map(String::from));
                continue;
            }
            Ok(r) => {
                let body = match r.trailers {
                    // Native gRPC: the status is in the trailers.
                    Some(t) => Body::new(StreamBody::new(futures_util::stream::iter([
                        Ok::<_, std::convert::Infallible>(Frame::data(r.body)),
                        Ok(Frame::trailers(t)),
                    ]))),
                    None => Body::from(r.body),
                };
                let mut resp = Response::new(body);
                *resp.status_mut() = r.status;
                let names = [
                    header::CONTENT_TYPE,
                    header::SET_COOKIE,
                    header::LOCATION,
                    header::ETAG,
                    header::CACHE_CONTROL,
                    header::HeaderName::from_static("x-request-id"),
                ];
                let rpc_names: &[&'static str] = if rpc { RPC_RESPONSE_HEADERS } else { &[] };
                for name in names
                    .into_iter()
                    .chain(rpc_names.iter().map(|n| header::HeaderName::from_static(n)))
                {
                    for v in r.headers.get_all(&name) {
                        resp.headers_mut().append(name.clone(), v.clone());
                    }
                }
                return resp;
            }
            // The write may or may not have happened: say so, don't retry blindly.
            Err(e) => {
                tracing::warn!("forwarding to the leader failed: {}", e);
                let mut r = err(StatusCode::SERVICE_UNAVAILABLE, "leader_changed", "the leader could not be reached; the request may not have been applied: check, then retry").into_response();
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                return r;
            }
        }
    }
    unavailable("cluster_unavailable", "the cluster has no leader right now")
}

/// How long to wait for the leader's answer to a forwarded request. A
/// request that waits for its change to take effect (`wait_secs`,
/// `?wait=N`) or carries a client deadline gets that long, up to
/// [`MAX_FORWARD_WAIT`], plus [`FORWARD_MARGIN`]: a stop that takes 15 s
/// is answered, not cut off as if the leader had gone.
fn forward_deadline(
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
    rpc: Option<&glidex_api::Rpc>,
) -> Duration {
    let client = client_deadline(headers);
    let asked = match rpc {
        Some(r) => r.wait_field.and_then(|n| rpc_wait(headers, body, n)),
        None => rest_wait(query, headers, body),
    }
    .map(|s| Duration::from_secs(s.into()));
    let wait = client.max(asked).unwrap_or_default();
    wait.min(MAX_FORWARD_WAIT) + FORWARD_MARGIN
}

/// The client's own deadline: gRPC's `grpc-timeout` or Connect's
/// `connect-timeout-ms`.
fn client_deadline(headers: &HeaderMap) -> Option<Duration> {
    let get = |n: &str| headers.get(n).and_then(|v| v.to_str().ok());
    if let Some(ms) = get("connect-timeout-ms") {
        return ms.parse().ok().map(Duration::from_millis);
    }
    let t = get("grpc-timeout")?;
    let (n, unit) = t.split_at(t.len().checked_sub(1)?);
    let n: u64 = n.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(n.saturating_mul(3600)),
        "M" => Duration::from_secs(n.saturating_mul(60)),
        "S" => Duration::from_secs(n),
        "m" => Duration::from_millis(n),
        "u" => Duration::from_micros(n),
        "n" => Duration::from_nanos(n),
        _ => return None,
    })
}

/// `?wait=N`, or `wait_secs` in a JSON body.
fn rest_wait(query: Option<&str>, headers: &HeaderMap, body: &[u8]) -> Option<u32> {
    let q = query.and_then(|q| {
        q.split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == "wait")
            .and_then(|(_, v)| v.parse::<u64>().ok())
            .map(|v| v.min(u32::MAX.into()) as u32)
    });
    q.or_else(|| json_wait(headers, body))
}

fn json_wait(headers: &HeaderMap, body: &[u8]) -> Option<u32> {
    if headers.contains_key(header::CONTENT_ENCODING) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    v["wait_secs"]
        .as_u64()
        .map(|v| v.min(u32::MAX.into()) as u32)
}

/// `wait_secs` (field `field`) of an RPC's request, in whichever of its
/// encodings it came: Connect (proto or JSON), gRPC or gRPC-Web (one
/// length-prefixed message). A compressed message isn't read.
fn rpc_wait(headers: &HeaderMap, body: &[u8], field: u32) -> Option<u32> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let framed = ct.starts_with("application/grpc");
    let msg = if framed {
        let (&[flag, a, b, c, d], rest) = body.split_first_chunk::<5>()?;
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        if flag != 0 || rest.len() < len {
            return None;
        }
        &rest[..len]
    } else {
        body
    };
    if ct.ends_with("json") {
        return if framed {
            json_wait(&HeaderMap::new(), msg)
        } else {
            json_wait(headers, msg)
        };
    }
    if !framed && headers.contains_key(header::CONTENT_ENCODING) {
        return None;
    }
    proto_varint_field(msg, field).map(|v| v.min(u32::MAX.into()) as u32)
}

/// The varint field `field` at the top level of the protobuf message `buf`.
fn proto_varint_field(mut buf: &[u8], field: u32) -> Option<u64> {
    fn varint(buf: &mut &[u8]) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = buf.split_first()?;
            *buf = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let mut found = None;
    while !buf.is_empty() {
        let tag = varint(&mut buf)?;
        let skip = match tag & 7 {
            0 => {
                let v = varint(&mut buf)?;
                if tag >> 3 == u64::from(field) {
                    // The last occurrence wins, as in a decoder.
                    found = Some(v);
                }
                0
            }
            1 => 8,
            2 => usize::try_from(varint(&mut buf)?).ok()?,
            5 => 4,
            _ => return None,
        };
        buf = buf.get(skip..)?;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idp_logins_run_on_the_leader() {
        for p in [
            "/auth/oidc/start",
            "/auth/oidc/callback",
            "/auth/c/gsuite/start",
            "/auth/c/gsuite/callback",
            "/auth/t/acme/start",
            "/auth/t/acme/callback",
        ] {
            assert!(is_idp_login(p), "{p}");
            assert!(browser_cookies(p), "{p}");
        }
        for p in [
            "/auth/c//callback",
            "/auth/c/a/b/callback",
            "/auth/c/gsuite/device",
            "/auth/link/c/gsuite/start",
            "/auth/methods",
        ] {
            assert!(!is_idp_login(p), "{p}");
        }
    }

    #[test]
    fn console_tickets_are_asked_of_the_leader() {
        assert!(is_console_ticket("/vms/abc/console/ticket"));
        assert!(is_console_ticket(
            "/glidex.vm.v1.VmService/CreateConsoleTicket"
        ));
        assert!(!is_console_ticket("/vms/abc/console/ws"));
        assert!(!is_console_ticket("/vms//console/ticket"));
        assert!(!is_console_ticket("/vms/a/b/console/ticket"));
        assert!(!is_console_ticket("/glidex.vm.v1.VmService/GetConsoleLog"));
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn a_forwarded_wait_gets_its_own_deadline() {
        let stop = glidex_api::rpc("/glidex.vm.v1.VmService/StopVm").unwrap();
        let margin = FORWARD_MARGIN;
        let secs = |s| Duration::from_secs(s) + margin;
        // Nothing asked: the margin alone, as before.
        assert_eq!(forward_deadline(&HeaderMap::new(), None, b"", None), margin);
        // REST: ?wait=N, or wait_secs in the body.
        let json = headers(&[("content-type", "application/json")]);
        assert_eq!(
            forward_deadline(&json, Some("x=1&wait=60"), b"{}", None),
            secs(60)
        );
        assert_eq!(
            forward_deadline(&json, None, br#"{"wait_secs":15}"#, None),
            secs(15)
        );
        // Capped.
        assert_eq!(
            forward_deadline(&json, Some("wait=9999"), b"", None),
            secs(300)
        );
        // Connect JSON and proto: StopVmRequest { id = 1: "a", wait_secs = 4: 60 }.
        assert_eq!(
            forward_deadline(&json, None, br#"{"id":"a","wait_secs":60}"#, Some(stop)),
            secs(60)
        );
        let pb = [0x0a, 0x01, b'a', 0x20, 60];
        let proto = headers(&[("content-type", "application/proto")]);
        assert_eq!(forward_deadline(&proto, None, &pb, Some(stop)), secs(60));
        // gRPC: one length-prefixed message.
        let mut framed = vec![0, 0, 0, 0, pb.len() as u8];
        framed.extend_from_slice(&pb);
        let grpc = headers(&[("content-type", "application/grpc")]);
        assert_eq!(forward_deadline(&grpc, None, &framed, Some(stop)), secs(60));
        // Compressed: not read; a client deadline still counts.
        framed[0] = 1;
        assert_eq!(forward_deadline(&grpc, None, &framed, Some(stop)), margin);
        let timed = headers(&[
            ("content-type", "application/grpc"),
            ("grpc-timeout", "90S"),
        ]);
        assert_eq!(
            forward_deadline(&timed, None, &framed, Some(stop)),
            secs(90)
        );
        let connect = headers(&[
            ("content-type", "application/proto"),
            ("connect-timeout-ms", "20000"),
        ]);
        assert_eq!(forward_deadline(&connect, None, b"", Some(stop)), secs(20));
        // A call with no wait_secs field ignores one in the body.
        let who = glidex_api::rpc("/glidex.system.v1.SystemService/WhoAmI").unwrap();
        assert_eq!(forward_deadline(&proto, None, &pb, Some(who)), margin);
    }

    #[test]
    fn grpc_timeouts_are_read_in_every_unit() {
        for (t, d) in [
            ("2H", Duration::from_secs(7200)),
            ("3M", Duration::from_secs(180)),
            ("15S", Duration::from_secs(15)),
            ("1500m", Duration::from_millis(1500)),
            ("7u", Duration::from_micros(7)),
            ("9n", Duration::from_nanos(9)),
        ] {
            assert_eq!(
                client_deadline(&headers(&[("grpc-timeout", t)])),
                Some(d),
                "{t}"
            );
        }
        for t in ["", "S", "15", "15x", "-1S"] {
            assert_eq!(
                client_deadline(&headers(&[("grpc-timeout", t)])),
                None,
                "{t}"
            );
        }
    }

    #[test]
    fn a_proto_field_is_found_past_others_of_every_wire_type() {
        // 1: len "ab", 2: fixed64, 3: fixed32, 4: varint 300, 5: varint 1.
        let mut m = vec![0x0a, 2, b'a', b'b', 0x11];
        m.extend_from_slice(&[0; 8]);
        m.push(0x1d);
        m.extend_from_slice(&[0; 4]);
        m.extend_from_slice(&[0x20, 0xac, 0x02, 0x28, 1]);
        assert_eq!(proto_varint_field(&m, 4), Some(300));
        assert_eq!(proto_varint_field(&m, 5), Some(1));
        assert_eq!(proto_varint_field(&m, 6), None);
        // Truncated: nothing.
        assert_eq!(proto_varint_field(&m[..m.len() - 1], 4), None);
    }
}
