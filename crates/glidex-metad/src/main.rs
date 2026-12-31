//! `glidex-metad [--listen ADDR:PORT] [--control-plane SOCKET] [--relay
//! SOCKET] [--vsock-port PORT]`: serve the metadata endpoint
//! (spec/29-workload-identity.md W11, §7.2). The defaults are
//! `169.254.169.254:8775` (netd's DNAT target), the control plane's
//! `/run/glidex-cp/metad.sock`, the shims' relay at
//! `/run/glidex-metad/relay.sock` and vsock port 8775 (0: none).

use glidex_metad::{Caller, Config, Limiter, handle, relayed_vm};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite};

type Shared = (Arc<Config>, Arc<Limiter>);

/// Serve one connection's requests as `caller`'s.
fn serve<S>(io: S, caller: Caller, (cfg, limiter): Shared)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let caller = Arc::new(caller);
        let c = caller.clone();
        let svc = hyper::service::service_fn(move |req| {
            let (cfg, limiter, caller) = (cfg.clone(), limiter.clone(), c.clone());
            async move { Ok::<_, std::convert::Infallible>(handle(&cfg, &limiter, &caller, req).await) }
        });
        if let Err(e) = hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(io), svc)
            .await
        {
            tracing::debug!("connection from {caller:?}: {e}");
        }
    });
}

/// The shims' relay: a connection from the control plane's user (the
/// owner of `metad.sock`, which the VMs' shims run as) whose first line
/// names its VM; then the guest's own bytes.
async fn relay(path: String, shared: Shared) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("the relay socket {path}: {e}; no vsock for Cloud Hypervisor VMs");
            return;
        }
    };
    // Anyone may connect; only the shims' user is answered.
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666));
    tracing::info!(relay = %path, "relaying Cloud Hypervisor guests");
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let owner = std::fs::metadata(&shared.0.control_plane).map(|m| m.uid());
        match (stream.peer_cred(), owner) {
            (Ok(c), Ok(uid)) if c.uid() == uid => {}
            _ => continue,
        }
        let shared = shared.clone();
        tokio::spawn(async move {
            let mut io = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            let named = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::io::AsyncReadExt::take(&mut io, 80).read_line(&mut line),
            )
            .await;
            match (named, relayed_vm(&line)) {
                (Ok(Ok(_)), Some(vm)) => serve(io, Caller::Vm(vm), shared),
                _ => tracing::warn!("a relay connection named no VM"),
            }
        });
    }
}

/// QEMU guests, on the host's vsock: known by their CID.
async fn vsock(port: u32, shared: Shared) {
    let listener = match glidex_metad::vsock::Listener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("vsock port {port}: {e}; no vsock for QEMU VMs");
            return;
        }
    };
    tracing::info!(port, "answering QEMU guests on vsock");
    loop {
        match listener.accept().await {
            Ok((stream, cid)) => serve(stream, Caller::Cid(cid), shared.clone()),
            Err(e) => tracing::warn!("vsock accept: {e}"),
        }
    }
}

fn arg(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "glidex_metad=info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let default_listen = SocketAddr::from((
        glidex_ovs::metadata::ADDRESS,
        glidex_ovs::metadata::LISTEN_PORT,
    ));
    let cfg = Arc::new(Config {
        listen: arg(&args, "--listen")
            .map(|a| a.parse().expect("--listen is ADDR:PORT"))
            .unwrap_or(default_listen),
        control_plane: arg(&args, "--control-plane")
            .unwrap_or_else(|| "/run/glidex-cp/metad.sock".into())
            .into(),
        agent_hold: glidex_metad::AGENT_HOLD,
    });
    let limiter = Arc::new(Limiter::default());
    let shared: Shared = (cfg.clone(), limiter.clone());
    tokio::spawn(relay(
        arg(&args, "--relay").unwrap_or_else(|| glidex_metad::RELAY_SOCKET.into()),
        shared.clone(),
    ));
    let vsock_port = arg(&args, "--vsock-port")
        .map(|p| p.parse().expect("--vsock-port is a number"))
        .unwrap_or(glidex_metad::VSOCK_PORT);
    if vsock_port != 0 {
        tokio::spawn(vsock(vsock_port, shared.clone()));
    }

    // Bound even before netd has put the address on the loopback.
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )
    .expect("socket");
    socket.set_reuse_address(true).expect("SO_REUSEADDR");
    socket.set_freebind_v4(true).expect("IP_FREEBIND");
    socket.set_nonblocking(true).expect("non-blocking");
    socket.bind(&cfg.listen.into()).expect("bind");
    socket.listen(256).expect("listen");
    let listener = tokio::net::TcpListener::from_std(socket.into()).expect("a tokio listener");
    tracing::info!(listen = %cfg.listen, control_plane = %cfg.control_plane.display(), "glidex-metad serving");

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("accept: {e}");
                continue;
            }
        };
        // Replies go no further than the VM's own link (W3).
        let _ = stream.set_ttl(1);
        serve(stream, Caller::Port(peer), shared.clone());
    }
}
