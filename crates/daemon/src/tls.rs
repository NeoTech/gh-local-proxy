//! The local certificate authority. Machines that trust it let the proxy read
//! their API calls. It can only vouch for GitHub's API hosts.

use rcgen::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, crypto::aws_lc_rs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};

/// Hosts whose traffic is opened. Everything else is tunneled unread.
pub const OPENED: &[&str] = &["api.github.com", "uploads.github.com"];

pub struct Authority {
    pub cert_path: PathBuf,
    pub config: Arc<ServerConfig>,
}

impl Authority {
    pub fn open(home: &Path) -> Result<Self, String> {
        let cert_path = home.join("ca.pem");
        let key_path = home.join("ca-key.pem");
        let err = |e: rcgen::Error| format!("Certificate: {e}");
        if !cert_path.exists() || !key_path.exists() {
            let (cert, key) = create().map_err(err)?;
            std::fs::write(&key_path, key).map_err(|e| e.to_string())?;
            std::fs::write(&cert_path, cert).map_err(|e| e.to_string())?;
        }
        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
        let key = KeyPair::from_pem(&read(&key_path)?).map_err(err)?;
        let issuer = Issuer::from_ca_cert_pem(&read(&cert_path)?, key).map_err(err)?;
        let config = Arc::new(server_config(&issuer)?);
        Ok(Self { cert_path, config })
    }
}

fn create() -> Result<(String, String), rcgen::Error> {
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::default();
    p.distinguished_name.push(DnType::CommonName, "GH Local Proxy (this computer only)");
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    // A stolen key is useless for any other site.
    p.name_constraints = Some(NameConstraints {
        permitted_subtrees: OPENED.iter().map(|h| GeneralSubtree::DnsName((*h).into())).collect(),
        excluded_subtrees: vec![],
    });
    p.not_before = OffsetDateTime::now_utc() - Duration::days(1);
    p.not_after = OffsetDateTime::now_utc() + Duration::days(730);
    let cert = p.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// The leaf is new on every start, so it never gets old.
fn server_config(issuer: &Issuer<'_, KeyPair>) -> Result<ServerConfig, String> {
    let err = |e: rcgen::Error| format!("Certificate: {e}");
    let key = KeyPair::generate().map_err(err)?;
    let mut p = CertificateParams::new(OPENED.iter().map(|h| h.to_string()).collect::<Vec<_>>()).map_err(err)?;
    p.distinguished_name.push(DnType::CommonName, OPENED[0]);
    p.use_authority_key_identifier_extension = true;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.not_before = OffsetDateTime::now_utc() - Duration::days(1);
    p.not_after = OffsetDateTime::now_utc() + Duration::days(365);
    let leaf = p.signed_by(&key, issuer).map_err(err)?;
    let chain = vec![CertificateDer::from(leaf.der().to_vec())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let mut config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| e.to_string())?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}
