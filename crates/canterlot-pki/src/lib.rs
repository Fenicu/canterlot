//! Собственный УЦ установки и сертификат gRPC хаба: общий код установщика `canterlot`
//! и первичной настройки хаба в compose. Где лежат файлы и с какими правами, решает вызывающий.

#![forbid(unsafe_code)]

use std::{fmt::Write as _, net::IpAddr};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PublicKeyData as _, SanType,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::{certificate::X509Certificate, extensions::GeneralName, prelude::FromDer as _};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct PkiError(String);

const CA_DAYS: i64 = 3650;
const HUB_DAYS: i64 = 730;

pub struct Ca {
    pub cert_der: Vec<u8>,
    pub cert_pem: String,
    key_pem: String,
}

impl std::fmt::Debug for Ca {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Ключ не попадает ни в журналы, ни в отладочный вывод.
        f.debug_struct("Ca")
            .field("cert_pem", &self.cert_pem)
            .finish_non_exhaustive()
    }
}

fn tls_error(err: rcgen::Error) -> PkiError {
    PkiError(err.to_string())
}

fn ca_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "canterlot installation CA");
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(CA_DAYS);
    params
}

pub fn new_ca() -> Result<Ca, PkiError> {
    let key = KeyPair::generate().map_err(tls_error)?;
    let cert = ca_params().self_signed(&key).map_err(tls_error)?;
    Ok(Ca {
        cert_der: cert.der().to_vec(),
        cert_pem: cert.pem(),
        key_pem: key.serialize_pem(),
    })
}

/// Возвращает (сертификат PEM, ключ PEM) хаба, подписанный УЦ.
pub fn issue_hub_cert(ca: &Ca, names: &[String]) -> Result<(String, String), PkiError> {
    let ca_key = KeyPair::from_pem(&ca.key_pem).map_err(tls_error)?;
    let issuer = Issuer::from_ca_cert_pem(&ca.cert_pem, ca_key).map_err(tls_error)?;
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        names.first().map(String::as_str).unwrap_or("canterlot-hub"),
    );
    params.distinguished_name = dn;
    params.subject_alt_names = names
        .iter()
        .map(|name| match name.parse::<IpAddr>() {
            Ok(ip) => Ok(SanType::IpAddress(ip)),
            Err(_) => name.clone().try_into().map(SanType::DnsName),
        })
        .collect::<Result<_, _>>()
        .map_err(tls_error)?;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(HUB_DAYS);
    let key = KeyPair::generate().map_err(tls_error)?;
    let cert = params.signed_by(&key, &issuer).map_err(tls_error)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// Отпечаток УЦ в форме `--pin`: `sha256:` и hex SHA-256 от DER.
pub fn pin_of(der: &[u8]) -> String {
    let mut out = String::from("sha256:");
    for byte in Sha256::digest(der) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

impl Ca {
    /// УЦ из сохранённых PEM-файлов.
    pub fn from_pem(cert_pem: String, key_pem: String) -> Result<Self, PkiError> {
        Ok(Self {
            cert_der: pem_der(&cert_pem)?,
            cert_pem,
            key_pem,
        })
    }

    /// Ключ УЦ: только для записи в файл с правами, не для журналов.
    pub fn key_pem(&self) -> &str {
        &self.key_pem
    }
}

pub fn pem_der(text: &str) -> Result<Vec<u8>, PkiError> {
    pem::parse(text)
        .map(pem::Pem::into_contents)
        .map_err(|_| PkiError("bad certificate PEM".into()))
}

/// Имена SAN сертификата (DNS и IP) в порядке записи.
pub fn cert_names(cert_pem: &str) -> Option<Vec<String>> {
    let der = pem_der(cert_pem).ok()?;
    let (_, cert) = X509Certificate::from_der(&der).ok()?;
    let san = cert.subject_alternative_name().ok()??;
    san.value
        .general_names
        .iter()
        .map(|name| match name {
            GeneralName::DNSName(name) => Some((*name).to_owned()),
            GeneralName::IPAddress(bytes) => <[u8; 4]>::try_from(*bytes)
                .map(IpAddr::from)
                .or_else(|_| <[u8; 16]>::try_from(*bytes).map(IpAddr::from))
                .ok()
                .map(|ip| ip.to_string()),
            _ => None,
        })
        .collect()
}

/// Годен ли записанный сертификат хаба: подписан этим УЦ, парный ключу и несёт ровно
/// эти имена (порядок не важен).
pub fn hub_cert_matches(ca: &Ca, cert_pem: &str, key_pem: &str, names: &[String]) -> bool {
    let signed_pair = || -> Option<()> {
        let der = pem_der(cert_pem).ok()?;
        let (_, cert) = X509Certificate::from_der(&der).ok()?;
        let (_, ca_cert) = X509Certificate::from_der(&ca.cert_der).ok()?;
        let key = KeyPair::from_pem(key_pem).ok()?;
        (key.subject_public_key_info() == cert.public_key().raw).then_some(())?;
        cert.verify_signature(Some(ca_cert.public_key())).ok()
    };
    let Some(mut actual) = cert_names(cert_pem) else {
        return false;
    };
    let mut wanted = names.to_vec();
    actual.sort();
    wanted.sort();
    actual == wanted && signed_pair().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_cert_match_checks_names_key_and_issuer() {
        let ca = new_ca().unwrap();
        let names: Vec<String> = ["hub", "192.0.2.10"].map(String::from).to_vec();
        let (cert, key) = issue_hub_cert(&ca, &names).unwrap();
        assert!(hub_cert_matches(&ca, &cert, &key, &names));
        let reordered = [names[1].clone(), names[0].clone()];
        assert!(hub_cert_matches(&ca, &cert, &key, &reordered));
        assert!(!hub_cert_matches(&ca, &cert, &key, &names[..1]));
        let (_, other_key) = issue_hub_cert(&ca, &names).unwrap();
        assert!(!hub_cert_matches(&ca, &cert, &other_key, &names));
        assert!(!hub_cert_matches(&new_ca().unwrap(), &cert, &key, &names));
        let loaded = Ca::from_pem(ca.cert_pem.clone(), ca.key_pem().to_owned()).unwrap();
        assert_eq!(loaded.cert_der, ca.cert_der);
    }
}
