//! Who may connect, and TLS.
//!
//! In service mode the gateway talks only to its dedicated proxies and
//! services, never to users' clients. `allow_from` lists their addresses;
//! every other peer is refused before any token is looked at. The address
//! checked is the TCP peer's: `X-Forwarded-For` and the like are ignored,
//! so a proxy's address is what counts for requests it forwards.
//!
//! TLS is optional and strongly recommended for any hop that leaves the
//! host: rustls with a PEM certificate chain and key, reloaded on SIGHUP.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use parking_lot::RwLock;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::server::TlsStream;

/// A slow or silent client may not hold a handshake open longer.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A network in `allow_from`: an address and a prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    /// `10.0.0.0/8`, `192.0.2.7` (one host), `fd00::/8`, `::1`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let bad = |why: &str| format!("{text:?} is not an address or network ({why})");
        let (addr, prefix) = match text.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (text, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| bad("bad address"))?;
        let addr = addr.to_canonical();
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| bad("bad prefix length"))?,
        };
        let net = Self { addr, prefix };
        if net.masked(addr) != addr {
            return Err(bad(
                "bits set after the prefix; did you mean the network address?",
            ));
        }
        Ok(net)
    }

    fn masked(&self, addr: IpAddr) -> IpAddr {
        match addr {
            IpAddr::V4(a) => {
                let bits = u32::from(a);
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                IpAddr::V4((bits & mask).into())
            }
            IpAddr::V6(a) => {
                let bits = u128::from(a);
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                IpAddr::V6((bits & mask).into())
            }
        }
    }

    /// Whether `addr` lies in this network (IPv4-mapped IPv6 addresses
    /// count as IPv4).
    pub fn contains(&self, addr: IpAddr) -> bool {
        let addr = addr.to_canonical();
        addr.is_ipv4() == self.addr.is_ipv4() && self.masked(addr) == self.addr
    }
}

impl std::fmt::Display for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// Whether `addr` may connect: always if `allowed` is empty (local mode
/// without a list), else if any network contains it.
pub fn allowed(allowed: &[Net], addr: IpAddr) -> bool {
    allowed.is_empty() || allowed.iter().any(|n| n.contains(addr))
}

/// The TCP peer of a connection, plain or TLS.
#[derive(Clone, Copy, Debug)]
pub struct PeerAddr(pub SocketAddr);

impl Connected<IncomingStream<'_, TcpListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

/// Where the certificate chain and key are, both PEM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsSettings {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// A TLS acceptor from the PEM files. Blocking.
pub fn acceptor(settings: &TlsSettings) -> anyhow::Result<TlsAcceptor> {
    let read = |path: &Path| {
        std::fs::read(path).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))
    };
    let cert_pem = read(&settings.cert)?;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<_, _>>()
        .map_err(|e| anyhow::anyhow!("{}: {e}", settings.cert.display()))?;
    anyhow::ensure!(
        !certs.is_empty(),
        "{}: no certificate in it",
        settings.cert.display()
    );
    let key = PrivateKeyDer::from_pem_slice(&read(&settings.key)?)
        .map_err(|e| anyhow::anyhow!("{}: {e}", settings.key.display()))?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| anyhow::anyhow!("TLS: {e}"))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| anyhow::anyhow!("TLS certificate and key: {e}"))?;
    let mut config = config;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Accepts TCP connections and hands on those whose TLS handshake
/// succeeded. Handshakes run in tasks of their own, so a slow client does
/// not hold up others.
pub struct TlsListener {
    incoming: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    /// Listen on `tcp` with the acceptor in `acceptor`, which may be
    /// replaced (a reload) while running. Needs a tokio runtime.
    pub fn new(tcp: TcpListener, acceptor: Arc<RwLock<TlsAcceptor>>) -> io::Result<Self> {
        let local = tcp.local_addr()?;
        let (send, incoming) = mpsc::channel(128);
        tokio::spawn(async move {
            loop {
                let (stream, peer) = match tcp.accept().await {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        // Out of file descriptors and the like: wait a bit.
                        tracing::warn!("accepting a connection failed: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                if send.is_closed() {
                    break;
                }
                let acceptor = acceptor.read().clone();
                let send = send.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => {
                            let _ = send.send((tls, peer)).await;
                        }
                        Ok(Err(e)) => tracing::debug!("TLS handshake with {peer} failed: {e}"),
                        Err(_) => tracing::debug!("TLS handshake with {peer} timed out"),
                    }
                });
            }
        });
        Ok(Self { incoming, local })
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(accepted) => accepted,
            // The accept loop ended: nothing will come any more.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn networks() {
        let net = Net::parse("10.50.1.0/24").unwrap();
        assert!(net.contains(ip("10.50.1.7")) && net.contains(ip("10.50.1.255")));
        assert!(!net.contains(ip("10.50.2.1")) && !net.contains(ip("::1")));
        // IPv4-mapped IPv6, as a socket bound to [::] reports IPv4 peers.
        assert!(net.contains(ip("::ffff:10.50.1.7")));
        let host = Net::parse("192.0.2.7").unwrap();
        assert!(host.contains(ip("192.0.2.7")) && !host.contains(ip("192.0.2.8")));
        assert_eq!(host.to_string(), "192.0.2.7/32");
        let v6 = Net::parse("fd00::/8").unwrap();
        assert!(v6.contains(ip("fd12::1")) && !v6.contains(ip("fe80::1")));
        assert!(Net::parse("::1").unwrap().contains(ip("::1")));
        assert!(Net::parse("0.0.0.0/0").unwrap().contains(ip("203.0.113.9")));

        for bad in [
            "10.0.0.1/24",
            "10.0.0.0/33",
            "fd00::/129",
            "host.example",
            "10.0.0/8",
            "",
        ] {
            assert!(Net::parse(bad).is_err(), "{bad}");
        }
        assert!(
            Net::parse("10.0.0.1/24")
                .unwrap_err()
                .contains("network address")
        );

        assert!(allowed(&[], ip("203.0.113.9")));
        assert!(allowed(&[net, host], ip("192.0.2.7")));
        assert!(!allowed(&[net, host], ip("192.0.2.8")));
    }

    #[test]
    fn bad_tls_files_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let settings = TlsSettings {
            cert: dir.path().join("cert.pem"),
            key: dir.path().join("key.pem"),
        };
        let err = acceptor(&settings).err().unwrap().to_string();
        assert!(
            err.contains("cannot read") && err.contains("cert.pem"),
            "{err}"
        );
        std::fs::write(&settings.cert, "no PEM here").unwrap();
        std::fs::write(&settings.key, "no PEM here").unwrap();
        let err = acceptor(&settings).err().unwrap().to_string();
        assert!(err.contains("cert.pem"), "{err}");
    }
}
