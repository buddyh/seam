//! Identity and transport. Each machine has a long-term self-signed
//! certificate. Peers trust each other only by the SHA-256 fingerprint of that
//! certificate, pinned in the config. Both sides present certificates (mutual
//! TLS 1.3 inside QUIC), so an unpaired machine on the LAN cannot connect.

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::config;
use crate::proto::ALPN;

/// ALPN of the short-lived pairing endpoint. The main endpoint never speaks it.
pub const PAIR_ALPN: &[u8] = b"seam-pair/1";

/// The live set of trusted certificate fingerprints. The daemon updates it
/// when a peer is added or removed, and the TLS verifiers read it on every
/// handshake, so a change needs no restart.
pub type Allowed = Arc<RwLock<Vec<String>>>;

pub fn allowed_from(cfg: &config::Config) -> Allowed {
    Arc::new(RwLock::new(cfg.peers.iter().map(|p| p.fingerprint.to_ascii_lowercase()).collect()))
}

pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivatePkcs8KeyDer<'static>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self { cert: self.cert.clone(), key: self.key.clone_key() }
    }
}

pub fn fingerprint(cert: &[u8]) -> String {
    hex::encode(Sha256::digest(cert))
}

impl Identity {
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.cert)
    }

    /// Loads the identity, creating it on first use. Files are 0600.
    pub fn load_or_create() -> Result<Self> {
        let dir = config::dir()?;
        let cert_path = dir.join("cert.der");
        let key_path = dir.join("key.der");
        config::ensure_private_dir(&dir)?;
        if !cert_path.exists() || !key_path.exists() {
            let host = hostname();
            let ck = rcgen::generate_simple_self_signed(vec![host])?;
            write_private(&key_path, &ck.signing_key.serialize_der())?;
            write_private(&cert_path, ck.cert.der())?;
        }
        tighten(&key_path)?;
        let cert = std::fs::read(&cert_path).context("reading cert.der")?;
        let key = std::fs::read(&key_path).context("reading key.der")?;
        Ok(Self { cert: CertificateDer::from(cert), key: PrivatePkcs8KeyDer::from(key) })
    }
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)?.write_all(bytes)?;
    Ok(())
}

/// A key file that other users can read (copied in by hand, or made by an
/// older build) is put back to 0600.
fn tighten(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        tracing::warn!(path = %path.display(), "private key was readable by others; setting mode 0600");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "seam".into())
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn algorithms() -> WebPkiSupportedAlgorithms {
    rustls::crypto::ring::default_provider().signature_verification_algorithms
}

/// Which certificates a verifier accepts.
#[derive(Debug)]
enum Policy {
    /// Exactly the fingerprints in the live set.
    Pinned(Allowed),
    /// Any certificate. Only the pairing endpoint uses this: TLS still proves
    /// the peer holds the key, and the pairing code authenticates the key.
    Any,
}

#[derive(Debug)]
struct Pinned {
    policy: Policy,
    algs: WebPkiSupportedAlgorithms,
}

impl Pinned {
    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), TlsError> {
        let Policy::Pinned(allowed) = &self.policy else { return Ok(()) };
        let fp = fingerprint(cert);
        let allowed = allowed.read().unwrap_or_else(PoisonError::into_inner);
        if allowed.iter().any(|a| a.eq_ignore_ascii_case(&fp)) {
            Ok(())
        } else {
            Err(TlsError::General(format!("certificate {fp} is not a paired peer")))
        }
    }
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        self.check(end_entity).map(|_| ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not supported".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

impl ClientCertVerifier for Pinned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.check(end_entity).map(|_| ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _m: &[u8],
        _c: &CertificateDer<'_>,
        _d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not supported".into()))
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    t.datagram_receive_buffer_size(Some(256 * 1024));
    // Bounds streams a peer can park (clipboard items). Sender tasks wait for a free slot.
    t.max_concurrent_uni_streams(16u8.into());
    Arc::new(t)
}

/// Endpoint that listens for paired peers and can also dial them. The
/// trusted set is fixed to the peers in `cfg`; the daemon uses `endpoint_live`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn endpoint(id: &Identity, cfg: &config::Config, listen: bool) -> Result<quinn::Endpoint> {
    endpoint_live(id, cfg, listen, allowed_from(cfg))
}

/// Like `endpoint`, but trusts whatever `allowed` holds at each handshake.
pub fn endpoint_live(id: &Identity, cfg: &config::Config, listen: bool, allowed: Allowed) -> Result<quinn::Endpoint> {
    let pinned = Arc::new(Pinned { policy: Policy::Pinned(allowed), algs: algorithms() });
    let key = PrivateKeyDer::Pkcs8(id.key.clone_key());

    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(pinned.clone())
        .with_single_cert(vec![id.cert.clone()], key.clone_key())?;
    server.alpn_protocols = vec![ALPN.to_vec()];
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server)?));
    server_cfg.transport_config(transport());

    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(pinned)
        .with_client_auth_cert(vec![id.cert.clone()], key)?;
    client.alpn_protocols = vec![ALPN.to_vec()];
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(client)?));
    client_cfg.transport_config(transport());

    let bind = if listen { cfg.listen } else { std::net::SocketAddr::from(([0, 0, 0, 0], 0)) };
    let mut ep = if listen { quinn::Endpoint::server(server_cfg, bind)? } else { quinn::Endpoint::client(bind)? };
    ep.set_default_client_config(client_cfg);
    Ok(ep)
}

/// A short-lived endpoint for pairing: ALPN `seam-pair/1`, both sides present
/// a certificate, and any certificate is accepted. `bind` is the pairing port
/// for a machine that accepts, or None for one that dials.
pub fn pairing_endpoint(id: &Identity, bind: Option<SocketAddr>) -> Result<quinn::Endpoint> {
    pairing_endpoint_with(id, bind, pairing_transport())
}

/// The pairing port talks to strangers, so it allows exactly what pairing
/// uses: one bidirectional stream from the dialer, no other streams and no
/// datagrams. A stranger cannot make it buffer data on extra streams.
fn pairing_transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    t.max_concurrent_bidi_streams(1u8.into());
    t.max_concurrent_uni_streams(0u8.into());
    t.datagram_receive_buffer_size(None);
    Arc::new(t)
}

/// Like `pairing_endpoint`, but its peer may send at most `window` bytes on a
/// stream before this side reads more. Lets a test play a stingy attacker.
#[cfg(test)]
pub fn pairing_endpoint_with_window(id: &Identity, bind: Option<SocketAddr>, window: u32) -> Result<quinn::Endpoint> {
    let mut t = quinn::TransportConfig::default();
    t.stream_receive_window(window.into());
    pairing_endpoint_with(id, bind, Arc::new(t))
}

fn pairing_endpoint_with(
    id: &Identity,
    bind: Option<SocketAddr>,
    transport: Arc<quinn::TransportConfig>,
) -> Result<quinn::Endpoint> {
    let any = Arc::new(Pinned { policy: Policy::Any, algs: algorithms() });
    let key = PrivateKeyDer::Pkcs8(id.key.clone_key());

    let mut server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(any.clone())
        .with_single_cert(vec![id.cert.clone()], key.clone_key())?;
    server.alpn_protocols = vec![PAIR_ALPN.to_vec()];
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(server)?));
    server_cfg.transport_config(transport.clone());

    let mut client = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(any)
        .with_client_auth_cert(vec![id.cert.clone()], key)?;
    client.alpn_protocols = vec![PAIR_ALPN.to_vec()];
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(client)?));
    client_cfg.transport_config(transport);

    let mut ep = match bind {
        Some(addr) => quinn::Endpoint::server(server_cfg, addr)?,
        None => quinn::Endpoint::client(SocketAddr::from(([0, 0, 0, 0], 0)))?,
    };
    ep.set_default_client_config(client_cfg);
    Ok(ep)
}

/// Lets an incoming attempt through only once its source address is proven.
/// An unproven one gets a QUIC Retry (one small packet carrying a token) and
/// must come back with the token, so a flood with spoofed source addresses
/// costs no TLS work and cannot be reflected at a third party. A paired peer
/// pays one extra round trip per connect.
pub fn validated(incoming: quinn::Incoming) -> Option<quinn::Incoming> {
    if incoming.remote_address_validated() {
        return Some(incoming);
    }
    // An unvalidated attempt may always be retried; ignore it if not.
    if let Err(e) = incoming.retry() {
        e.into_incoming().ignore();
    }
    None
}

/// Lets at most `limit` events through per `window`, so a stranger who keeps
/// failing the handshake cannot fill the log.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
pub struct Throttle {
    limit: u32,
    window: Duration,
    state: Mutex<(Option<Instant>, u32)>,
}

#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
impl Throttle {
    pub const fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window, state: Mutex::new((None, 0)) }
    }

    /// True while this window has seen at most `limit` events.
    pub fn allow(&self) -> bool {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        if g.0.is_none_or(|start| now.duration_since(start) >= self.window) {
            *g = (Some(now), 0);
        }
        g.1 = g.1.saturating_add(1);
        g.1 <= self.limit
    }
}

/// Fingerprint of the certificate the remote side presented.
pub fn peer_fingerprint(conn: &quinn::Connection) -> Option<String> {
    let identity = conn.peer_identity()?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    certs.first().map(|c| fingerprint(c))
}

/// Loopback helpers for channel tests.
#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::config::{Config, Peer};

    pub fn ident() -> Identity {
        let ck = rcgen::generate_simple_self_signed(vec!["t".into()]).unwrap();
        Identity { cert: ck.cert.der().clone(), key: PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()) }
    }

    pub fn cfg(name: &str, fingerprint: String) -> Config {
        Config {
            name: name.into(),
            listen: "127.0.0.1:0".parse().unwrap(),
            features: Default::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers: vec![Peer { allow_control: false, name: "peer".into(), fingerprint, addr: None, edge: None }],
            seams: vec![],
        }
    }

    /// Two paired endpoints on loopback, connected. Returns (dialer, listener).
    pub async fn connected_pair() -> (quinn::Connection, quinn::Connection) {
        let (a, b) = (ident(), ident());
        let server = endpoint(&b, &cfg("b", a.fingerprint()), true).unwrap();
        let addr = server.local_addr().unwrap();
        let client = endpoint(&a, &cfg("a", b.fingerprint()), false).unwrap();
        let (dial, accept) = tokio::join!(async { client.connect(addr, "seam").unwrap().await.unwrap() }, async {
            server.accept().await.unwrap().await.unwrap()
        });
        (dial, accept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Peer};
    use crate::proto::{Msg, read_msg, write_msg};

    fn cfg(name: &str, port: u16, peers: Vec<Peer>) -> Config {
        Config {
            name: name.into(),
            listen: format!("127.0.0.1:{port}").parse().unwrap(),
            features: Default::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            peers,
            seams: vec![],
        }
    }

    fn ident() -> Identity {
        let ck = rcgen::generate_simple_self_signed(vec!["t".into()]).unwrap();
        Identity { cert: ck.cert.der().clone(), key: PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()) }
    }

    fn peer(name: &str, id: &Identity) -> Peer {
        Peer { allow_control: false, name: name.into(), fingerprint: id.fingerprint(), addr: None, edge: None }
    }

    #[test]
    fn the_throttle_allows_a_few_per_window() {
        let t = Throttle::new(3, Duration::from_millis(50));
        let first: Vec<bool> = (0..5).map(|_| t.allow()).collect();
        assert_eq!(first, [true, true, true, false, false]);
        std::thread::sleep(Duration::from_millis(60));
        assert!(t.allow(), "a new window starts over");
    }

    #[tokio::test]
    async fn a_paired_peer_connects_through_a_retry() {
        let (a, b) = (ident(), ident());
        let server = endpoint(&b, &cfg("b", 0, vec![peer("a", &a)]), true).unwrap();
        let addr = server.local_addr().unwrap();
        let retried = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let r = retried.clone();
        let accept = tokio::spawn(async move {
            while let Some(i) = server.accept().await {
                let Some(i) = validated(i) else {
                    r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    continue;
                };
                return peer_fingerprint(&i.await.unwrap());
            }
            None
        });
        let client = endpoint(&a, &cfg("a", 0, vec![peer("b", &b)]), false).unwrap();
        let conn = client.connect(addr, "seam").unwrap().await.unwrap();
        assert_eq!(peer_fingerprint(&conn), Some(b.fingerprint()));
        assert_eq!(accept.await.unwrap(), Some(a.fingerprint()));
        assert_eq!(retried.load(std::sync::atomic::Ordering::SeqCst), 1, "the first attempt is asked to retry");
    }

    #[test]
    fn a_readable_key_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.der");
        std::fs::write(&key, b"k").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        tighten(&key).unwrap();
        assert_eq!(std::fs::metadata(&key).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn paired_peers_connect_and_strangers_do_not() {
        let a = ident();
        let b = ident();
        let stranger = ident();

        let server_cfg = cfg("b", 47611, vec![peer("a", &a)]);
        let server = endpoint(&b, &server_cfg, true).unwrap();
        let accept = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let fp = peer_fingerprint(&conn).unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let msg = read_msg(&mut rx).await.unwrap().unwrap();
            write_msg(&mut tx, &msg).await.unwrap();
            tx.finish().unwrap();
            // A stranger's attempt must fail the handshake.
            let bad = server.accept().await.unwrap().await;
            conn.closed().await;
            (fp, bad.is_err())
        });

        let client_cfg = cfg("a", 0, vec![peer("b", &b)]);
        let client = endpoint(&a, &client_cfg, false).unwrap();
        let conn = client.connect("127.0.0.1:47611".parse().unwrap(), "seam").unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_msg(&mut tx, &Msg::Heartbeat).await.unwrap();
        assert_eq!(read_msg(&mut rx).await.unwrap(), Some(Msg::Heartbeat));

        let bad_cfg = cfg("s", 0, vec![peer("b", &b)]);
        let bad = endpoint(&stranger, &bad_cfg, false).unwrap();
        let attempt = bad.connect("127.0.0.1:47611".parse().unwrap(), "seam").unwrap().await;
        // In TLS 1.3 the client may finish before the server checks its
        // certificate, so a stranger can get a connection object, but the
        // server must close it at once.
        if let Ok(c) = attempt {
            let closed = tokio::time::timeout(Duration::from_secs(2), c.closed()).await;
            assert!(closed.is_ok(), "stranger's connection was not closed");
        }
        conn.close(0u32.into(), b"done");

        let (fp, stranger_rejected) = accept.await.unwrap();
        assert_eq!(fp, a.fingerprint());
        assert!(stranger_rejected);
    }
}
