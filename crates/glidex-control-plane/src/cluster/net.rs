//! Mutual TLS between nodes on :8842 (spec/14-clustering.md §4, §12): a server
//! that asks every client for a certificate from the cluster CA, and a client
//! that trusts only that CA. Raft, forwarding, watch and relays all run over
//! it.

use arc_swap::ArcSwap;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{
    self, ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme,
};

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("tls: {0}")]
    Tls(String),
    #[error("connect {0}: {1}")]
    Connect(String, String),
    #[error("request to {0} failed: {1}")]
    Request(String, String),
    #[error("{0}")]
    Other(String),
}

/// glidex-tls's: the hybrid X25519MLKEM768 key exchange first
/// (spec/11-security.md decision 24).
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    glidex_tls::provider()
}

/// A node's certificate chain and key, and the CAs it trusts.
#[derive(Clone)]
pub struct TlsMaterial {
    pub chain: Vec<CertificateDer<'static>>,
    pub key: Arc<PrivateKeyDer<'static>>,
    pub trust: Vec<CertificateDer<'static>>,
}

impl TlsMaterial {
    pub fn from_pem(
        chain_pem: &str,
        key_pem: &str,
        trust_pem: &str,
    ) -> Result<TlsMaterial, NetError> {
        let ders =
            |pem: &str| super::pki::pem_bundle_ders(pem).map_err(|e| NetError::Tls(e.to_string()));
        let key = PrivateKeyDer::try_from(
            x509_parser::pem::parse_x509_pem(key_pem.as_bytes())
                .map_err(|e| NetError::Tls(format!("key: {e}")))?
                .1
                .contents,
        )
        .map_err(|e| NetError::Tls(format!("key: {e}")))?;
        Ok(TlsMaterial {
            chain: ders(chain_pem)?
                .into_iter()
                .map(CertificateDer::from)
                .collect(),
            key: Arc::new(key),
            trust: ders(trust_pem)?
                .into_iter()
                .map(CertificateDer::from)
                .collect(),
        })
    }

    fn roots(&self) -> Result<Arc<RootCertStore>, NetError> {
        let mut roots = RootCertStore::empty();
        for c in &self.trust {
            roots
                .add(c.clone())
                .map_err(|e| NetError::Tls(e.to_string()))?;
        }
        Ok(Arc::new(roots))
    }

    fn server_config(&self) -> Result<Arc<ServerConfig>, NetError> {
        let verifier = WebPkiClientVerifier::builder_with_provider(self.roots()?, provider())
            .allow_unauthenticated()
            .build()
            .map_err(|e| NetError::Tls(e.to_string()))?;
        let mut cfg = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| NetError::Tls(e.to_string()))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(self.chain.clone(), self.key.clone_key())
            .map_err(|e| NetError::Tls(e.to_string()))?;
        cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    fn client_config_h1(&self) -> Result<Arc<ClientConfig>, NetError> {
        let mut cfg = (*self.client_config()?).clone();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(cfg))
    }

    fn client_config(&self) -> Result<Arc<ClientConfig>, NetError> {
        let mut cfg = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| NetError::Tls(e.to_string()))?
            .with_root_certificates(self.roots()?)
            .with_client_auth_cert(self.chain.clone(), self.key.clone_key())
            .map_err(|e| NetError::Tls(e.to_string()))?;
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// Accepts any server certificate. Used only to fetch the CA certificate
/// before it is trusted; the caller checks the CA against a pinned hash and
/// then connects again with it as the only trust anchor.
#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Swappable TLS state: a node's material changes when its certificate is
/// renewed or the CA rotates (§12.5).
pub struct ClusterTls {
    server: ArcSwap<ServerConfig>,
    client: ArcSwap<ClientConfig>,
    /// The same identity speaking HTTP/1.1, for connections that upgrade
    /// into a raw byte stream (console relay).
    client_h1: ArcSwap<ClientConfig>,
    material: ArcSwap<TlsMaterial>,
}

impl ClusterTls {
    pub fn new(m: TlsMaterial) -> Result<Arc<ClusterTls>, NetError> {
        Ok(Arc::new(ClusterTls {
            server: ArcSwap::new(m.server_config()?),
            client: ArcSwap::new(m.client_config()?),
            client_h1: ArcSwap::new(m.client_config_h1()?),
            material: ArcSwap::from_pointee(m),
        }))
    }

    pub fn reload(&self, m: TlsMaterial) -> Result<(), NetError> {
        self.server.store(m.server_config()?);
        self.client.store(m.client_config()?);
        self.client_h1.store(m.client_config_h1()?);
        self.material.store(Arc::new(m));
        Ok(())
    }

    pub fn material(&self) -> Arc<TlsMaterial> {
        self.material.load_full()
    }

    pub fn acceptor(&self) -> tokio_rustls::TlsAcceptor {
        tokio_rustls::TlsAcceptor::from(self.server.load_full())
    }
}

/// Where a request goes: an address and, when the caller knows which node
/// should answer there, that node's id. A connection to a known node is
/// refused unless the certificate is that node's (spec/14-clustering.md
/// D35); an address alone (a seed, a server not yet known) checks only
/// the CA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub addr: String,
    pub node: Option<String>,
    /// Any server will do, but only a server (D36): the leader, a seed,
    /// an agent's list of servers.
    pub server: bool,
}

impl Target {
    /// `node`, expected at `addr`.
    pub fn node(node: impl Into<String>, addr: impl ToString) -> Target {
        Target {
            addr: addr.to_string(),
            node: Some(node.into()),
            server: false,
        }
    }

    /// A server, whichever it is, at `addr`.
    pub fn server(addr: impl ToString) -> Target {
        Target {
            addr: addr.to_string(),
            node: None,
            server: true,
        }
    }

    /// The pool's key: a connection checked for one node, or for a
    /// server, isn't reused for a request that expects something else.
    fn key(&self) -> String {
        match (&self.node, self.server) {
            (Some(n), _) => format!("{n}@{}", self.addr),
            (None, true) => format!("server@{}", self.addr),
            (None, false) => self.addr.clone(),
        }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.addr)
    }
}

impl From<&str> for Target {
    fn from(addr: &str) -> Target {
        Target {
            addr: addr.to_string(),
            node: None,
            server: false,
        }
    }
}

impl From<String> for Target {
    fn from(addr: String) -> Target {
        Target {
            addr,
            node: None,
            server: false,
        }
    }
}

impl From<&String> for Target {
    fn from(addr: &String) -> Target {
        addr.as_str().into()
    }
}

impl From<&Target> for Target {
    fn from(t: &Target) -> Target {
        t.clone()
    }
}

/// An HTTP/2 client for node-to-node requests. Connections are kept per
/// address and re-made when they break.
pub struct PeerClient {
    tls: ClientTls,
    conns: Mutex<HashMap<String, hyper::client::conn::http2::SendRequest<Full<Bytes>>>>,
    timeout: Duration,
}

enum ClientTls {
    /// The node's own, swapped on renewal.
    Node(Arc<ClusterTls>),
    /// No certificate; a joining host before it has one.
    Fixed(Arc<ClientConfig>),
}

impl ClientTls {
    fn config(&self) -> Arc<ClientConfig> {
        match self {
            ClientTls::Node(t) => t.client.load_full(),
            ClientTls::Fixed(c) => c.clone(),
        }
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    /// HTTP/2 trailers, where native gRPC carries its status (spec/18-grpc.md §8).
    pub trailers: Option<HeaderMap>,
}

impl PeerClient {
    pub fn new(tls: Arc<ClusterTls>) -> Arc<PeerClient> {
        Arc::new(PeerClient {
            tls: ClientTls::Node(tls),
            conns: Mutex::new(HashMap::new()),
            timeout: Duration::from_secs(10),
        })
    }

    /// TCP and TLS to `to`, checking that the peer is the node it names.
    async fn dial(
        &self,
        to: &Target,
        config: Arc<ClientConfig>,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, NetError> {
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(to.addr.clone(), e.to_string());
        let sock: SocketAddr = to.addr.parse().map_err(|e| ce(&e))?;
        let tcp = tokio::time::timeout(self.timeout, tokio::net::TcpStream::connect(sock))
            .await
            .map_err(|_| ce(&"timed out"))?
            .map_err(|e| ce(&e))?;
        let _ = tcp.set_nodelay(true);
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(ServerName::IpAddress(sock.ip().into()), tcp)
            .await
            .map_err(|e| ce(&e))?;
        if to.node.is_some() || to.server {
            let got = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|c| super::pki::inspect_node_cert(c.as_ref()).ok());
            if let Some(want) = &to.node
                && got.as_ref().map(|c| c.node_id.as_str()) != Some(want.as_str())
            {
                return Err(ce(&format!(
                    "the certificate there is not node {want}'s ({})",
                    got.as_ref().map_or("no node id", |c| c.node_id.as_str())
                )));
            }
            if to.server && !got.as_ref().is_some_and(|c| c.server) {
                return Err(ce(&"the certificate there is not a server's"));
            }
        }
        Ok(tls)
    }

    async fn connect(
        &self,
        to: &Target,
        config: Arc<ClientConfig>,
    ) -> Result<hyper::client::conn::http2::SendRequest<Full<Bytes>>, NetError> {
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(to.addr.clone(), e.to_string());
        let tls = self.dial(to, config).await?;
        let (sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .map_err(|e| ce(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    /// One request to `https://addr<path>`. Retries once on a broken
    /// pooled connection.
    pub async fn request(
        &self,
        to: impl Into<Target>,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> Result<Reply, NetError> {
        self.request_timeout(to, method, path, headers, body, self.timeout)
            .await
    }

    /// As [`request`](Self::request), with a limit for the whole exchange.
    pub async fn request_timeout(
        &self,
        to: impl Into<Target>,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Bytes,
        timeout: Duration,
    ) -> Result<Reply, NetError> {
        let to = to.into();
        let addr = to.addr.as_str();
        for attempt in 0..2 {
            let pooled = self.conns.lock().unwrap().get(&to.key()).cloned();
            let mut sender = match pooled {
                Some(s) if !s.is_closed() => s,
                _ => {
                    let s = self.connect(&to, self.tls.config()).await?;
                    self.conns.lock().unwrap().insert(to.key(), s.clone());
                    s
                }
            };
            let mut req = Request::builder()
                .method(method.clone())
                .uri(format!("https://{addr}{path}"));
            for (k, v) in headers {
                req = req.header(*k, v.as_str());
            }
            let req = req
                .body(Full::new(body.clone()))
                .map_err(|e| NetError::Other(e.to_string()))?;
            let sent = tokio::time::timeout(timeout, async {
                let resp = sender.send_request(req).await?;
                let (parts, inc) = resp.into_parts();
                let collected = inc.collect().await?;
                let trailers = collected.trailers().cloned();
                Ok::<_, hyper::Error>(Reply {
                    status: parts.status,
                    headers: parts.headers,
                    body: collected.to_bytes(),
                    trailers,
                })
            })
            .await;
            match sent {
                Ok(Ok(r)) => return Ok(r),
                Ok(Err(e)) => {
                    self.conns.lock().unwrap().remove(&to.key());
                    if attempt == 1 || !e.is_closed() && !e.is_canceled() {
                        return Err(NetError::Request(addr.to_string(), e.to_string()));
                    }
                }
                Err(_) => {
                    self.conns.lock().unwrap().remove(&to.key());
                    return Err(NetError::Request(addr.to_string(), "timed out".into()));
                }
            }
        }
        unreachable!()
    }

    /// One request whose answer is streamed back rather than collected (the
    /// UI relay: event streams, large downloads). Only connecting has a
    /// time limit.
    pub async fn request_stream(
        &self,
        to: impl Into<Target>,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> Result<hyper::Response<hyper::body::Incoming>, NetError> {
        let to = to.into();
        let addr = to.addr.as_str();
        for attempt in 0..2 {
            let pooled = self.conns.lock().unwrap().get(&to.key()).cloned();
            let mut sender = match pooled {
                Some(s) if !s.is_closed() => s,
                _ => {
                    let s = self.connect(&to, self.tls.config()).await?;
                    self.conns.lock().unwrap().insert(to.key(), s.clone());
                    s
                }
            };
            let mut req = Request::builder()
                .method(method.clone())
                .uri(format!("https://{addr}{path}"));
            for (k, v) in headers {
                req = req.header(*k, v.as_str());
            }
            let req = req
                .body(Full::new(body.clone()))
                .map_err(|e| NetError::Other(e.to_string()))?;
            match tokio::time::timeout(self.timeout, sender.send_request(req)).await {
                Ok(Ok(r)) => return Ok(r),
                Ok(Err(e)) => {
                    self.conns.lock().unwrap().remove(&to.key());
                    if attempt == 1 || !e.is_closed() && !e.is_canceled() {
                        return Err(NetError::Request(addr.to_string(), e.to_string()));
                    }
                }
                Err(_) => {
                    self.conns.lock().unwrap().remove(&to.key());
                    return Err(NetError::Request(addr.to_string(), "timed out".into()));
                }
            }
        }
        unreachable!()
    }

    /// An HTTP/1.1 request that may switch protocols (a WebSocket relayed
    /// for the UI): the response's status and headers, and the upgraded
    /// stream when it is `101`.
    pub async fn upgrade_with(
        &self,
        to: impl Into<Target>,
        method: Method,
        path: &str,
        headers: &[(&str, String)],
    ) -> Result<
        (
            StatusCode,
            hyper::HeaderMap,
            Bytes,
            Option<TokioIo<hyper::upgrade::Upgraded>>,
        ),
        NetError,
    > {
        let to = to.into();
        let addr = to.addr.as_str();
        let ClientTls::Node(t) = &self.tls else {
            return Err(NetError::Other("not a cluster node".into()));
        };
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(addr.to_string(), e.to_string());
        let tls = self.dial(&to, t.client_h1.load_full()).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| ce(&e))?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let mut req = Request::builder()
            .method(method)
            .uri(format!("https://{addr}{path}"))
            .header(hyper::header::HOST, addr);
        for (k, v) in headers {
            req = req.header(*k, v.as_str());
        }
        let req = req
            .body(Full::new(Bytes::new()))
            .map_err(|e| NetError::Other(e.to_string()))?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        let (status, headers) = (resp.status(), resp.headers().clone());
        if status != StatusCode::SWITCHING_PROTOCOLS {
            let body = resp
                .into_body()
                .collect()
                .await
                .map(|b| b.to_bytes())
                .unwrap_or_default();
            return Ok((status, headers, body, None));
        }
        let up = hyper::upgrade::on(resp)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        Ok((status, headers, Bytes::new(), Some(TokioIo::new(up))))
    }

    /// GET `path` into the file `dest`, streamed. Returns the status; the file
    /// is written only for `200`.
    pub async fn get_to_file(
        &self,
        to: impl Into<Target>,
        path: &str,
        dest: &std::path::Path,
    ) -> Result<u16, NetError> {
        let to = to.into();
        let addr = to.addr.as_str();
        use tokio::io::AsyncWriteExt;
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(addr.to_string(), e.to_string());
        let tls = self.dial(&to, self.tls.config()).await?;
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .map_err(|e| ce(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .uri(format!("https://{addr}{path}"))
            .body(Full::new(Bytes::new()))
            .map_err(|e| NetError::Other(e.to_string()))?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        let status = resp.status().as_u16();
        let mut body = resp.into_body();
        if status != 200 {
            let _ = body.collect().await;
            return Ok(status);
        }
        let mut f = tokio::fs::File::create(dest)
            .await
            .map_err(|e| NetError::Other(e.to_string()))?;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
            if let Some(d) = frame.data_ref() {
                f.write_all(d)
                    .await
                    .map_err(|e| NetError::Other(e.to_string()))?;
            }
        }
        f.sync_all()
            .await
            .map_err(|e| NetError::Other(e.to_string()))?;
        Ok(200)
    }

    /// Open a raw byte stream to `path` on `addr` by upgrading an HTTP/1.1
    /// request (`Upgrade: glidex-stream`). Used to relay consoles.
    pub async fn upgrade(
        &self,
        to: impl Into<Target>,
        path: &str,
    ) -> Result<TokioIo<hyper::upgrade::Upgraded>, NetError> {
        let to = to.into();
        let addr = to.addr.as_str();
        let ClientTls::Node(t) = &self.tls else {
            return Err(NetError::Other("not a cluster node".into()));
        };
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(addr.to_string(), e.to_string());
        let tls = self.dial(&to, t.client_h1.load_full()).await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .map_err(|e| ce(&e))?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let req = Request::builder()
            .uri(format!("https://{addr}{path}"))
            .header(hyper::header::HOST, addr)
            .header(hyper::header::CONNECTION, "upgrade")
            .header(hyper::header::UPGRADE, "glidex-stream")
            .body(Full::new(Bytes::new()))
            .map_err(|e| NetError::Other(e.to_string()))?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(NetError::Request(
                addr.to_string(),
                format!("status {}", resp.status()),
            ));
        }
        let up = hyper::upgrade::on(resp)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        Ok(TokioIo::new(up))
    }

    /// POST a file as the request body, streamed (snapshots).
    pub async fn post_file(
        &self,
        to: impl Into<Target>,
        path: &str,
        headers: &[(&str, String)],
        file: &std::path::Path,
    ) -> Result<Reply, NetError> {
        let to = to.into();
        let addr = to.addr.as_str();
        use http_body_util::StreamBody;
        use hyper::body::Frame;
        use tokio::io::AsyncReadExt;
        let ce = |e: &dyn std::fmt::Display| NetError::Connect(addr.to_string(), e.to_string());
        let tls = self.dial(&to, self.tls.config()).await?;
        let (mut sender, conn) = hyper::client::conn::http2::handshake::<
            _,
            _,
            StreamBody<
                std::pin::Pin<
                    Box<
                        dyn futures_util::Stream<Item = Result<Frame<Bytes>, std::io::Error>>
                            + Send,
                    >,
                >,
            >,
        >(TokioExecutor::new(), TokioIo::new(tls))
        .await
        .map_err(|e| ce(&e))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let f = tokio::fs::File::open(file)
            .await
            .map_err(|e| NetError::Other(e.to_string()))?;
        let stream = futures_util::stream::unfold(f, |mut f| async move {
            let mut buf = vec![0u8; 256 * 1024];
            match f.read(&mut buf).await {
                Ok(0) => None,
                Ok(n) => {
                    buf.truncate(n);
                    Some((Ok(Frame::data(Bytes::from(buf))), f))
                }
                Err(e) => Some((Err(e), f)),
            }
        });
        let body = StreamBody::new(Box::pin(stream)
            as std::pin::Pin<
                Box<dyn futures_util::Stream<Item = Result<Frame<Bytes>, std::io::Error>> + Send>,
            >);
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(format!("https://{addr}{path}"));
        for (k, v) in headers {
            req = req.header(*k, v.as_str());
        }
        let req = req.body(body).map_err(|e| NetError::Other(e.to_string()))?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
        let (parts, inc) = resp.into_parts();
        let body = inc
            .collect()
            .await
            .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?
            .to_bytes();
        Ok(Reply {
            status: parts.status,
            headers: parts.headers,
            body,
            trailers: None,
        })
    }
}

/// Fetch a server's CA certificate over a connection that trusts nobody, for
/// a joining host that has only a pinned hash (§5.2). The caller must verify
/// the result against the hash before using it.
pub async fn fetch_ca_untrusted(addr: &str) -> Result<String, NetError> {
    let ce = |e: &dyn std::fmt::Display| NetError::Connect(addr.to_string(), e.to_string());
    let cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny(provider())))
        .with_no_client_auth();
    let mut cfg = cfg;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let sock: SocketAddr = addr.parse().map_err(|e| ce(&e))?;
    let tcp = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::TcpStream::connect(sock),
    )
    .await
    .map_err(|_| ce(&"timed out"))?
    .map_err(|e| ce(&e))?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::IpAddress(sock.ip().into()), tcp)
        .await
        .map_err(|e| ce(&e))?;
    let (mut sender, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .map_err(|e| ce(&e))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .uri(format!("https://{addr}/cluster/v1/ca"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp: Response<Incoming> = sender
        .send_request(req)
        .await
        .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?;
    if !resp.status().is_success() {
        return Err(NetError::Request(
            addr.to_string(),
            format!("status {}", resp.status()),
        ));
    }
    let body = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| NetError::Request(addr.to_string(), e.to_string()))?
        .to_bytes();
    String::from_utf8(body.to_vec()).map_err(|e| NetError::Other(e.to_string()))
}

/// A client with no certificate that trusts exactly `ca_pem`: the joining
/// host, once it has verified the CA against the token's hash.
pub fn client_trusting(ca_pem: &str) -> Result<Arc<PeerClient>, NetError> {
    let ders = super::pki::pem_bundle_ders(ca_pem).map_err(|e| NetError::Tls(e.to_string()))?;
    let mut roots = RootCertStore::empty();
    for d in ders {
        roots
            .add(CertificateDer::from(d))
            .map_err(|e| NetError::Tls(e.to_string()))?;
    }
    let mut cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(PeerClient {
        tls: ClientTls::Fixed(Arc::new(cfg)),
        conns: Mutex::new(HashMap::new()),
        timeout: Duration::from_secs(10),
    }))
}

/// Who is on the other end of an accepted connection (§12.3), from its
/// certificate. `None` means no certificate was presented.
#[derive(Debug, Clone)]
pub struct PeerCert {
    pub node_id: String,
    pub server: bool,
    pub serial: String,
    /// The certificate itself (DER), for checks that need its issuer.
    pub der: Arc<Vec<u8>>,
}

/// Serve `router` on `listener` over TLS until `stop` fires. Every request
/// carries the connection's [`PeerCert`] (if any) as an extension.
pub async fn serve(
    listener: tokio::net::TcpListener,
    tls: Arc<ClusterTls>,
    router: axum::Router,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    use tower::ServiceExt;
    loop {
        let (stream, addr) = tokio::select! {
            r = listener.accept() => match r { Ok(v) => v, Err(e) => { tracing::warn!("cluster accept: {}", e); continue; } },
            _ = async { let _ = stop.wait_for(|s| *s).await; } => return,
        };
        let acceptor = tls.acceptor();
        let router = router.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            let tls = match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream))
                .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::debug!(%addr, "cluster TLS handshake failed: {}", e);
                    return;
                }
                Err(_) => return,
            };
            let peer = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(|der| {
                    super::pki::inspect_node_cert(der.as_ref())
                        .ok()
                        .map(|c| PeerCert {
                            node_id: c.node_id,
                            server: c.server,
                            serial: c.serial,
                            der: Arc::new(der.as_ref().to_vec()),
                        })
                });
            let svc = hyper::service::service_fn(move |mut req: Request<Incoming>| {
                let router = router.clone();
                if let Some(p) = &peer {
                    req.extensions_mut().insert(p.clone());
                }
                req.extensions_mut().insert(crate::api::ClientAddr(addr));
                async move { router.oneshot(req.map(axum::body::Body::new)).await }
            });
            let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls), svc);
            tokio::pin!(conn);
            let mut stop = stop;
            tokio::select! {
                r = conn.as_mut() => { if let Err(e) = r { tracing::debug!("cluster connection: {}", e); } }
                _ = async { let _ = stop.wait_for(|s| *s).await; } => { conn.as_mut().graceful_shutdown(); let _ = conn.await; }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// spec/11-security.md decision 24: two nodes' mutual TLS agrees on the
    /// hybrid post-quantum X25519MLKEM768 key exchange.
    #[tokio::test]
    async fn nodes_agree_on_post_quantum_key_exchange() {
        let ca = super::super::pki::Ca::generate("c1").unwrap();
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let node = |id: &str| {
            let key = super::super::pki::NodeKey::generate().unwrap();
            let csr = key.csr(&[ip], &[]).unwrap();
            let (cert, _) = ca.sign_node(&csr, id, true, 1, &[ip]).unwrap();
            TlsMaterial::from_pem(&cert, &key.key_pem(), &ca.cert_pem).unwrap()
        };
        let (a, b) = (node("node-a"), node("node-b"));
        let (c, s) = tokio::io::duplex(1 << 16);
        let acceptor = tokio_rustls::TlsAcceptor::from(a.server_config().unwrap());
        let server = tokio::spawn(async move { acceptor.accept(s).await.map(|_| ()) });
        let t = tokio_rustls::TlsConnector::from(b.client_config().unwrap())
            .connect(rustls::pki_types::ServerName::IpAddress(ip.into()), c)
            .await
            .unwrap();
        server.await.unwrap().unwrap();
        assert_eq!(
            t.get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap()
                .name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }
}
