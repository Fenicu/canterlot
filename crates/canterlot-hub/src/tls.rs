//! Криптографический провайдер TLS процесса.
//!
//! Хаб, воркер и установщик берут один и тот же провайдер `aws-lc-rs`: только он
//! умеет ML-KEM, и с возможностью `prefer-post-quantum` группа `X25519MLKEM768`
//! идёт первой. Явная установка в начале процесса не даёт rustls выбирать провайдер
//! по включённым возможностям крейта и падать, если в дереве окажутся и `ring`,
//! и `aws-lc-rs`.

use std::ffi::{OsStr, OsString};
use std::sync::Once;

static INSTALL: Once = Once::new();

/// Маркер управляемого установщиком хаба. Новый режим включает только точное
/// значение `public-v1`: неизвестное значение маркера разрешением не считается.
const INSTALLER_ROOTS_ENV: &str = "CANTERLOT_INSTALLER_TLS_ROOTS";
const INSTALLER_ROOTS_PUBLIC_V1: &str = "public-v1";

/// Ставит `aws-lc-rs` провайдером процесса. Вызов безопасен и идемпотентен:
/// поздний вызов не меняет уже выбранный провайдер.
pub fn install_crypto_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Клиент `reqwest` с провайдером TLS процесса: без возможности `*-no-provider`
/// у reqwest нет своего провайдера, и без установленного он паникует.
///
/// С маркером `CANTERLOT_INSTALLER_TLS_ROOTS=public-v1` клиент доверяет только
/// встроенному набору публичных корней; в остальных случаях поведение прежнее.
pub fn client_builder() -> reqwest::ClientBuilder {
    client_builder_with_env(&|name| std::env::var_os(name))
}

/// Собирает клиент по снимку окружения. Переменные только читаются: тесты
/// передают снимок явно, а процесс не меняет своё окружение после запуска.
fn client_builder_with_env(env: &impl Fn(&str) -> Option<OsString>) -> reqwest::ClientBuilder {
    install_crypto_provider();
    let builder = reqwest::Client::builder();
    match trust_roots_from_env(env) {
        None => builder,
        Some(roots) => builder.use_preconfigured_tls(tls_config_with_roots(roots)),
    }
}

/// Корни доверия исходящих клиентов по окружению: `None` — прежнее системное
/// хранилище со своими `SSL_CERT_FILE` и `SSL_CERT_DIR`.
fn trust_roots_from_env(env: &impl Fn(&str) -> Option<OsString>) -> Option<rustls::RootCertStore> {
    let marker = env(INSTALLER_ROOTS_ENV).as_deref() == Some(OsStr::new(INSTALLER_ROOTS_PUBLIC_V1));
    // Явное ограничение доверия сильнее маркера: даже пустые `SSL_CERT_FILE` или
    // `SSL_CERT_DIR` означают осознанно заданное хранилище, и публичные корни поверх
    // него не добавляются. Непригодное хранилище не заменяется — запрос не пройдёт.
    let constrained = env("SSL_CERT_FILE").is_some() || env("SSL_CERT_DIR").is_some();
    (marker && !constrained).then(public_bundle_roots)
}

/// Встроенный набор публичных корней Mozilla из прямой зависимости `webpki-roots`.
///
/// Возможности reqwest не меняются, поэтому в релизной сборке и под `cargo test`
/// набор один и тот же и не смешивается с системным хранилищем.
fn public_bundle_roots() -> rustls::RootCertStore {
    rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// Клиентская конфигурация rustls с заданным набором корней.
///
/// Готовый `ClientConfig` reqwest не достраивает, поэтому ALPN задаётся здесь.
/// Хаб собирает reqwest без `http2`, и обычная ветка объявляет только `http/1.1`.
fn tls_config_with_roots(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    install_crypto_provider();
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Arc;

    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa,
        KeyPair, KeyUsagePurpose,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: HashMap<String, OsString> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(*value)))
            .collect();
        move |name| vars.get(name).cloned()
    }

    fn client_trusting(roots: rustls::RootCertStore) -> reqwest::Client {
        reqwest::Client::builder()
            .use_preconfigured_tls(tls_config_with_roots(roots))
            .build()
            .expect("test TLS client")
    }

    /// Причина отказа рукопожатия из того же `ClientConfig`, что у клиента:
    /// reqwest прячет её внутри своей ошибки, а tokio-rustls отдаёт напрямую.
    async fn handshake_error(config: rustls::ClientConfig, addr: SocketAddr) -> std::io::Error {
        let tcp = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to test TLS server");
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1".to_owned())
            .expect("loopback server name");
        TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .expect_err("TLS handshake must be refused")
    }

    fn certificate_error(error: &std::io::Error) -> Option<&rustls::CertificateError> {
        match error.get_ref()?.downcast_ref::<rustls::Error>()? {
            rustls::Error::InvalidCertificate(reason) => Some(reason),
            _ => None,
        }
    }

    /// Синтетический УЦ и подписанный им серверный сертификат для `san`.
    struct TestPki {
        ca: CertificateDer<'static>,
        cert: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    }

    impl TestPki {
        fn new(san: &str) -> Self {
            let mut ca_params = CertificateParams::new(Vec::new()).expect("CA parameters");
            ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let ca_key = KeyPair::generate().expect("CA key");
            let ca = CertifiedIssuer::self_signed(ca_params, ca_key).expect("CA certificate");
            let key = KeyPair::generate().expect("server key");
            let mut params =
                CertificateParams::new(vec![san.to_owned()]).expect("server parameters");
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let cert = params.signed_by(&key, &ca).expect("server certificate");
            Self {
                ca: ca.der().clone(),
                cert: cert.der().clone(),
                key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            }
        }

        fn roots(&self) -> rustls::RootCertStore {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(self.ca.clone()).expect("test CA certificate");
            roots
        }
    }

    /// Локальный TLS-сервер на одном ответе HTTP/1.1; имени не разрешает.
    struct TlsServer {
        addr: SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl TlsServer {
        async fn start(pki: &TestPki) -> Self {
            install_crypto_provider();
            let config = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![pki.cert.clone()], pki.key.clone_key())
                .expect("test TLS server config");
            let acceptor = TlsAcceptor::from(Arc::new(config));
            let listener =
                tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                    .await
                    .expect("test TLS listener");
            let addr = listener.local_addr().expect("test TLS address");
            let task = tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let Ok(mut stream) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let mut request = Vec::new();
                        let mut chunk = [0u8; 1024];
                        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(read) => request.extend_from_slice(&chunk[..read]),
                            }
                        }
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                            )
                            .await;
                    });
                }
            });
            Self { addr, task }
        }

        fn url(&self) -> String {
            format!("https://{}/", self.addr)
        }
    }

    impl Drop for TlsServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    #[test]
    fn marker_alone_selects_public_bundle() {
        let roots = trust_roots_from_env(&env(&[("CANTERLOT_INSTALLER_TLS_ROOTS", "public-v1")]))
            .expect("встроенный набор публичных корней");
        assert_eq!(roots.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(roots.len() > 100);
    }

    #[test]
    fn no_marker_keeps_native_roots() {
        assert!(trust_roots_from_env(&env(&[])).is_none());
    }

    #[test]
    fn unknown_marker_keeps_native_roots() {
        for value in ["", "public-v2", "PUBLIC-V1", "public-v1 ", "1"] {
            assert!(
                trust_roots_from_env(&env(&[("CANTERLOT_INSTALLER_TLS_ROOTS", value)])).is_none(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn explicit_trust_constraint_disables_public_bundle() {
        for name in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            // Присутствие переменной важно само по себе, даже с пустым значением.
            let pairs = [("CANTERLOT_INSTALLER_TLS_ROOTS", "public-v1"), (name, "")];
            assert!(trust_roots_from_env(&env(&pairs)).is_none(), "{name}");
        }
    }

    #[test]
    fn public_bundle_client_builds() {
        client_builder_with_env(&env(&[("CANTERLOT_INSTALLER_TLS_ROOTS", "public-v1")]))
            .build()
            .expect("reqwest client with public bundle");
    }

    #[tokio::test]
    async fn synthetic_ca_is_trusted() {
        let pki = TestPki::new("127.0.0.1");
        let server = TlsServer::start(&pki).await;
        let response = client_trusting(pki.roots())
            .get(server.url())
            .send()
            .await
            .expect("trusted TLS connection");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.expect("response body"), "ok");
    }

    #[tokio::test]
    async fn public_bundle_refuses_synthetic_ca() {
        let pki = TestPki::new("127.0.0.1");
        let server = TlsServer::start(&pki).await;
        let marker = env(&[("CANTERLOT_INSTALLER_TLS_ROOTS", "public-v1")]);
        client_builder_with_env(&marker)
            .build()
            .expect("reqwest client with public bundle")
            .get(server.url())
            .send()
            .await
            .expect_err("unknown CA must be refused");
        let roots = trust_roots_from_env(&marker).expect("public bundle roots");
        let error = handshake_error(tls_config_with_roots(roots), server.addr).await;
        assert!(
            matches!(
                certificate_error(&error),
                Some(rustls::CertificateError::UnknownIssuer)
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn trusted_ca_with_wrong_name_is_refused() {
        let pki = TestPki::new("other.example");
        let server = TlsServer::start(&pki).await;
        let roots = pki.roots();
        client_trusting(roots.clone())
            .get(server.url())
            .send()
            .await
            .expect_err("wrong name must be refused");
        let error = handshake_error(tls_config_with_roots(roots), server.addr).await;
        assert!(
            matches!(
                certificate_error(&error),
                Some(
                    rustls::CertificateError::NotValidForName
                        | rustls::CertificateError::NotValidForNameContext { .. }
                )
            ),
            "{error}"
        );
    }
}
