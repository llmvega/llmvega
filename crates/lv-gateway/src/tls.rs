//! HTTPS on the gateway's own listener (`server.tls`). The certificate and key are read at start
//! and again whenever the files change, so a renewed certificate is used without a restart and
//! without dropping connections.

use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use rustls::{
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};

/// A client that has not finished its handshake by then is dropped, so slow ones cannot pile up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The certificate in use, and the files it is read from.
pub struct Certificates {
    cert_file: String,
    key_file: String,
    provider: Arc<CryptoProvider>,
    current: RwLock<Arc<CertifiedKey>>,
    /// The files' contents when last read, to notice a change.
    read: Mutex<(Vec<u8>, Vec<u8>)>,
}

impl std::fmt::Debug for Certificates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certificates").field("cert_file", &self.cert_file).field("key_file", &self.key_file).finish()
    }
}

impl Certificates {
    /// Reads the certificate chain and key, refusing a pair that does not belong together.
    pub fn load(cert_file: &str, key_file: &str) -> Result<Arc<Self>, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let (cert_pem, key_pem) = read(cert_file, key_file)?;
        let key = certified(&cert_pem, &key_pem, &provider)?;
        Ok(Arc::new(Self {
            cert_file: cert_file.into(),
            key_file: key_file.into(),
            provider,
            current: RwLock::new(key),
            read: Mutex::new((cert_pem, key_pem)),
        }))
    }

    /// Reads the files again. Answers whether a new certificate is now in use; on an error the one
    /// in use stays.
    pub fn reload(&self) -> Result<bool, String> {
        let (cert_pem, key_pem) = read(&self.cert_file, &self.key_file)?;
        {
            let last = self.read.lock().unwrap_or_else(|e| e.into_inner());
            if last.0 == cert_pem && last.1 == key_pem {
                return Ok(false);
            }
        }
        let key = certified(&cert_pem, &key_pem, &self.provider)?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = key;
        *self.read.lock().unwrap_or_else(|e| e.into_inner()) = (cert_pem, key_pem);
        Ok(true)
    }

    /// The rustls settings serving whatever certificate is current, over HTTP/1.1 (the server is
    /// built without HTTP/2, so it is not offered).
    pub fn server_config(self: &Arc<Self>) -> Result<rustls::ServerConfig, String> {
        let mut config = rustls::ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_cert_resolver(self.clone());
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }

    /// Checks the files every `every`, logging what changed and what could not be read.
    pub fn watch(self: &Arc<Self>, every: Duration) {
        let certs = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(certs) = certs.upgrade() else { return };
                match certs.reload() {
                    Ok(true) => tracing::info!(cert_file = %certs.cert_file, "TLS certificate reloaded"),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!(cert_file = %certs.cert_file, "TLS certificate not reloaded, keeping the one in use: {e}")
                    }
                }
            }
        });
    }
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

fn read(cert_file: &str, key_file: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
    let cert = std::fs::read(cert_file).map_err(|e| format!("cannot read server.tls.cert_file `{cert_file}`: {e}"))?;
    let key = std::fs::read(key_file).map_err(|e| format!("cannot read server.tls.key_file `{key_file}`: {e}"))?;
    Ok((cert, key))
}

fn certified(cert_pem: &[u8], key_pem: &[u8], provider: &CryptoProvider) -> Result<Arc<CertifiedKey>, String> {
    let chain = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("server.tls.cert_file is not a PEM certificate chain: {e}"))?;
    if chain.is_empty() {
        return Err("server.tls.cert_file holds no certificate".into());
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| format!("server.tls.key_file is not a PEM private key: {e}"))?;
    let key = CertifiedKey::from_der(chain, key, provider)
        .map_err(|e| format!("server.tls: the key does not fit the certificate: {e}"))?;
    Ok(Arc::new(key))
}

/// Connections that finished their TLS handshake, for `axum::serve`.
pub struct TlsListener {
    ready: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

/// Accepts on `tcp` and hands over connections once their handshake succeeds. Handshakes run
/// side by side, so a slow client does not hold up the others. Stops when the listener is dropped.
pub fn listen(tcp: TcpListener, config: rustls::ServerConfig) -> io::Result<TlsListener> {
    let local = tcp.local_addr()?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let (tx, ready) = mpsc::channel(128);
    tokio::spawn(async move {
        loop {
            let (stream, peer) = tokio::select! {
                _ = tx.closed() => return,
                accepted = tcp.accept() => match accepted {
                    Ok(c) => c,
                    Err(e) => {
                        // Such as too many open files: wait for some to close rather than spin.
                        tracing::warn!("cannot accept a connection: {e}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                },
            };
            let (acceptor, tx) = (acceptor.clone(), tx.clone());
            tokio::spawn(async move {
                match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => {
                        let _ = tx.send((tls, peer)).await;
                    }
                    Ok(Err(e)) => tracing::debug!(%peer, "TLS handshake failed: {e}"),
                    Err(_) => tracing::debug!(%peer, "TLS handshake took too long"),
                }
            });
        }
    });
    Ok(TlsListener { ready, local })
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.ready.recv().await {
            Some(conn) => conn,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local)
    }
}
