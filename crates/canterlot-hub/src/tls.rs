//! Криптографический провайдер TLS процесса.
//!
//! Хаб, воркер и установщик берут один и тот же провайдер `aws-lc-rs`: только он
//! умеет ML-KEM, и с возможностью `prefer-post-quantum` группа `X25519MLKEM768`
//! идёт первой. Явная установка в начале процесса не даёт rustls выбирать провайдер
//! по включённым возможностям крейта и падать, если в дереве окажутся и `ring`,
//! и `aws-lc-rs`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Once;

use rustls::pki_types::pem::PemObject;

static INSTALL: Once = Once::new();

/// Маркер управляемого установщиком хаба. Новый режим включает только точное
/// значение `public-v1`: неизвестное значение маркера разрешением не считается.
const INSTALLER_ROOTS_ENV: &str = "CANTERLOT_INSTALLER_TLS_ROOTS";
const INSTALLER_ROOTS_PUBLIC_V1: &str = "public-v1";

/// Откуда исходящие HTTPS-клиенты хаба берут доверенные корни.
#[derive(Debug, PartialEq)]
enum TrustSource {
    /// Прежнее поведение: корни собирает reqwest из системного хранилища.
    Unchanged,
    /// Встроенный набор публичных корней Mozilla из `webpki-roots`.
    PublicBundle,
    /// Только явно заданные `SSL_CERT_FILE` и `SSL_CERT_DIR`; пустой набор
    /// означает отказ от доверия, а не возврат к системному хранилищу.
    Explicit(CertPaths),
}

/// Пути явного хранилища. `dirs` разобраны так же, как в `rustls-native-certs`:
/// разделитель списка платформенный, пустые записи отброшены. Присутствие
/// переменной важно само по себе, поэтому пустое значение оставляет набор пустым.
#[derive(Debug, PartialEq)]
struct CertPaths {
    file: Option<PathBuf>,
    dirs: Vec<PathBuf>,
}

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
/// встроенному набору публичных корней, а при явных `SSL_CERT_FILE`/`SSL_CERT_DIR` —
/// только им; в остальных случаях поведение прежнее.
pub fn client_builder() -> reqwest::ClientBuilder {
    client_builder_with_env(&|name| std::env::var_os(name))
}

/// Собирает клиент по снимку окружения. Переменные только читаются: тесты
/// передают снимок явно, а процесс не меняет своё окружение после запуска.
fn client_builder_with_env(env: &impl Fn(&str) -> Option<OsString>) -> reqwest::ClientBuilder {
    install_crypto_provider();
    let builder = reqwest::Client::builder();
    match roots_for(&trust_source_from_env(env)) {
        None => builder,
        Some(roots) => builder.use_preconfigured_tls(tls_config_with_roots(roots)),
    }
}

/// Корни для источника: `None` — оставить сборку корней reqwest без изменений.
fn roots_for(source: &TrustSource) -> Option<rustls::RootCertStore> {
    match source {
        TrustSource::Unchanged => None,
        TrustSource::PublicBundle => Some(public_bundle_roots()),
        TrustSource::Explicit(paths) => Some(explicit_roots(paths)),
    }
}

/// Выбирает источник корней по окружению. Маркер без явных хранилищ — единственный
/// повод добавить публичный набор. Присутствие `SSL_CERT_FILE` или `SSL_CERT_DIR`,
/// даже с пустым значением, оставляет доверие только явному набору: непригодный
/// набор даёт пустое хранилище, и запрос не проходит. Без маркера поведение прежнее.
fn trust_source_from_env(env: &impl Fn(&str) -> Option<OsString>) -> TrustSource {
    if env(INSTALLER_ROOTS_ENV).as_deref() != Some(OsStr::new(INSTALLER_ROOTS_PUBLIC_V1)) {
        return TrustSource::Unchanged;
    }
    let file = env("SSL_CERT_FILE").map(PathBuf::from);
    let dir_env = env("SSL_CERT_DIR");
    let dirs: Vec<PathBuf> = match dir_env.as_deref() {
        Some(value) => std::env::split_paths(value)
            .filter(|path| !path.as_os_str().is_empty())
            .collect(),
        None => Vec::new(),
    };
    if file.is_none() && dir_env.is_none() {
        TrustSource::PublicBundle
    } else {
        TrustSource::Explicit(CertPaths { file, dirs })
    }
}

/// Встроенный набор публичных корней Mozilla из прямой зависимости `webpki-roots`.
///
/// Возможности reqwest не меняются, поэтому в релизной сборке и под `cargo test`
/// набор один и тот же и не смешивается с системным хранилищем.
fn public_bundle_roots() -> rustls::RootCertStore {
    rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned())
}

/// Корни ровно из явных путей: PEM-файл и каталоги без рекурсии. Нечитаемые и
/// непригодные файлы пропускаются, но не заменяются ни системным хранилищем, ни
/// публичным набором: если не загрузилось ничего, доверия нет вовсе.
fn explicit_roots(paths: &CertPaths) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(file) = &paths.file {
        add_pem_file(&mut roots, file);
    }
    for dir in &paths.dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                add_pem_file(&mut roots, &path);
            }
        }
    }
    roots
}

fn add_pem_file(roots: &mut rustls::RootCertStore, path: &Path) {
    let Ok(certs) = rustls::pki_types::CertificateDer::pem_file_iter(path) else {
        return;
    };
    for cert in certs.flatten() {
        let _ = roots.add(cert);
    }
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
    use std::path::PathBuf;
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
        ca_pem: String,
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
            let ca_pem = ca.pem();
            let key = KeyPair::generate().expect("server key");
            let mut params =
                CertificateParams::new(vec![san.to_owned()]).expect("server parameters");
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            let cert = params.signed_by(&key, &ca).expect("server certificate");
            Self {
                ca: ca.der().clone(),
                ca_pem,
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

    fn write_pem(dir: &tempfile::TempDir, name: &str, pem: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, pem).expect("write PEM file");
        path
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
    fn marker_without_overrides_selects_public_bundle() {
        let source =
            trust_source_from_env(&env(&[(INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1)]));
        assert_eq!(source, TrustSource::PublicBundle);
        let roots = roots_for(&source).expect("встроенный набор публичных корней");
        assert_eq!(roots.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(roots.len() > 100);
    }

    #[test]
    fn unmarked_or_unknown_marker_keeps_reqwest_roots() {
        assert_eq!(trust_source_from_env(&env(&[])), TrustSource::Unchanged);
        for value in ["", "public-v2", "PUBLIC-V1", "public-v1 ", "1"] {
            assert_eq!(
                trust_source_from_env(&env(&[(INSTALLER_ROOTS_ENV, value)])),
                TrustSource::Unchanged,
                "{value:?}"
            );
        }
        // Без маркера явные переменные ведут себя как раньше: их читает reqwest.
        assert_eq!(
            trust_source_from_env(&env(&[("SSL_CERT_FILE", "/srv/ca.pem")])),
            TrustSource::Unchanged
        );
        assert_eq!(
            trust_source_from_env(&env(&[
                (INSTALLER_ROOTS_ENV, "public-v2"),
                ("SSL_CERT_FILE", "/srv/ca.pem"),
            ])),
            TrustSource::Unchanged
        );
    }

    #[test]
    fn marker_with_explicit_paths_uses_only_them() {
        let dir_list = std::env::join_paths(["/srv/certs", "/srv/more"]).expect("path list");
        let dir_list = dir_list.to_str().expect("utf-8 path list");
        assert_eq!(
            trust_source_from_env(&env(&[
                (INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1),
                ("SSL_CERT_FILE", "/srv/ca.pem"),
                ("SSL_CERT_DIR", dir_list),
            ])),
            TrustSource::Explicit(CertPaths {
                file: Some(PathBuf::from("/srv/ca.pem")),
                dirs: vec![PathBuf::from("/srv/certs"), PathBuf::from("/srv/more")],
            })
        );
    }

    #[test]
    fn marker_with_empty_or_unusable_overrides_has_no_roots() {
        let empty_entries = std::env::join_paths(["", ""])
            .expect("path list")
            .into_string()
            .expect("utf-8 path list");
        for (name, value) in [
            ("SSL_CERT_FILE", ""),
            ("SSL_CERT_DIR", ""),
            ("SSL_CERT_DIR", empty_entries.as_str()),
        ] {
            let pairs = [
                (INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1),
                (name, value),
            ];
            let roots = roots_for(&trust_source_from_env(&env(&pairs))).expect("явные корни");
            assert!(roots.is_empty(), "{name}={value:?}");
        }
    }

    #[test]
    fn public_bundle_client_builds() {
        client_builder_with_env(&env(&[(INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1)]))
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
        let marker = env(&[(INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1)]);
        client_builder_with_env(&marker)
            .build()
            .expect("reqwest client with public bundle")
            .get(server.url())
            .send()
            .await
            .expect_err("unknown CA must be refused");
        let roots = roots_for(&trust_source_from_env(&marker)).expect("public bundle roots");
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
    async fn explicit_cert_file_trusts_only_its_ca() {
        let pki = TestPki::new("127.0.0.1");
        let server = TlsServer::start(&pki).await;
        let dir = tempfile::tempdir().expect("temp dir");
        let ca = write_pem(&dir, "ca.pem", &pki.ca_pem);
        let pairs = [
            (INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1),
            ("SSL_CERT_FILE", ca.to_str().expect("utf-8 path")),
        ];
        let vars = env(&pairs);
        let client = client_builder_with_env(&vars)
            .build()
            .expect("reqwest client with explicit roots");
        let response = client
            .get(server.url())
            .send()
            .await
            .expect("explicit CA must be trusted");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        // Корни ровно из файла: посторонний УЦ не доверен.
        let other = TestPki::new("127.0.0.1");
        let other_server = TlsServer::start(&other).await;
        client
            .get(other_server.url())
            .send()
            .await
            .expect_err("other CA must be refused");
        let roots = roots_for(&trust_source_from_env(&vars)).expect("explicit roots");
        assert_eq!(roots.len(), 1);
    }

    #[tokio::test]
    async fn explicit_cert_dir_trusts_its_ca() {
        let pki = TestPki::new("127.0.0.1");
        let server = TlsServer::start(&pki).await;
        let dir = tempfile::tempdir().expect("temp dir");
        write_pem(&dir, "ca.pem", &pki.ca_pem);
        let pairs = [
            (INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1),
            ("SSL_CERT_DIR", dir.path().to_str().expect("utf-8 path")),
        ];
        let vars = env(&pairs);
        let response = client_builder_with_env(&vars)
            .build()
            .expect("reqwest client with explicit roots")
            .get(server.url())
            .send()
            .await
            .expect("explicit directory CA must be trusted");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn explicit_unusable_overrides_fail_closed() {
        let pki = TestPki::new("127.0.0.1");
        let server = TlsServer::start(&pki).await;
        let dir = tempfile::tempdir().expect("temp dir");
        let missing_file = dir.path().join("missing.pem");
        let missing_dir = dir.path().join("missing-dir");
        let empty_file = write_pem(&dir, "empty.pem", "");
        let empty_dir = dir.path().join("empty-dir");
        std::fs::create_dir(&empty_dir).expect("empty cert dir");
        let empty_entries = std::env::join_paths(["", ""])
            .expect("path list")
            .into_string()
            .expect("utf-8 path list");
        let cases = [
            ("SSL_CERT_FILE", String::new()),
            (
                "SSL_CERT_FILE",
                missing_file.to_str().expect("utf-8 path").to_owned(),
            ),
            (
                "SSL_CERT_FILE",
                empty_file.to_str().expect("utf-8 path").to_owned(),
            ),
            ("SSL_CERT_DIR", String::new()),
            ("SSL_CERT_DIR", empty_entries),
            (
                "SSL_CERT_DIR",
                missing_dir.to_str().expect("utf-8 path").to_owned(),
            ),
            (
                "SSL_CERT_DIR",
                empty_dir.to_str().expect("utf-8 path").to_owned(),
            ),
        ];
        for (name, value) in cases {
            let pairs = [
                (INSTALLER_ROOTS_ENV, INSTALLER_ROOTS_PUBLIC_V1),
                (name, value.as_str()),
            ];
            let vars = env(&pairs);
            let refused = client_builder_with_env(&vars)
                .build()
                .expect("reqwest client without roots")
                .get(server.url())
                .send()
                .await;
            assert!(refused.is_err(), "{name}={value:?} must fail closed");
            let roots = roots_for(&trust_source_from_env(&vars)).expect("explicit roots");
            assert!(roots.is_empty(), "{name}={value:?}");
            let error = handshake_error(tls_config_with_roots(roots), server.addr).await;
            assert!(
                matches!(
                    certificate_error(&error),
                    Some(rustls::CertificateError::UnknownIssuer)
                ),
                "{name}={value:?}: {error}"
            );
        }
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
