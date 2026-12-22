//! TLS and HTTP setup shared by enrollment, downloads, the updater and the peer connection.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rustls::ClientConfig as TlsConfig;

use crate::config::ClientConfig;

/// User agent of all requests.
pub fn user_agent() -> String {
    format!("phonarelay-client/{}", env!("CARGO_PKG_VERSION"))
}

/// Builds the TLS configuration: public web roots plus an optional private CA.
pub fn tls_config(extra_ca: Option<&std::path::Path>) -> anyhow::Result<Arc<TlsConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca {
        let pem = std::fs::read(path).with_context(|| format!("reading CA certificate {}", path.display()))?;
        for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
            roots
                .add(cert.context("parsing CA certificate")?)
                .context("adding CA certificate")?;
        }
    }
    // aws-lc-rs offers the hybrid X25519MLKEM768 key exchange first and falls back to classic groups for older servers.
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = TlsConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configuring TLS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// An HTTP client for talking to the PhonaRelay server.
pub fn server_client(config: &ClientConfig) -> anyhow::Result<reqwest::Client> {
    http_client(Some(config), Duration::from_secs(30))
}

/// An HTTP client for downloading voices from the PhonaRelay server. No overall
/// timeout, but a stalled connection ends.
pub fn server_download_client(config: &ClientConfig) -> anyhow::Result<reqwest::Client> {
    http_client(Some(config), Duration::ZERO)
}

/// An HTTP client for public downloads (updates). No overall timeout.
pub fn download_client() -> anyhow::Result<reqwest::Client> {
    http_client(None, Duration::ZERO)
}

fn http_client(config: Option<&ClientConfig>, timeout: Duration) -> anyhow::Result<reqwest::Client> {
    let tls = tls_config(config.and_then(|c| c.ca_certificate.as_deref()))?;
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent())
        .use_preconfigured_tls((*tls).clone())
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(120))
        .https_only(!config.is_some_and(|c| c.allow_insecure));
    if !timeout.is_zero() {
        builder = builder.timeout(timeout);
    }
    Ok(builder.build()?)
}
