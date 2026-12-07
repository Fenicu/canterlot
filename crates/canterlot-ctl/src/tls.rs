//! Собственный УЦ установки и сертификат gRPC хаба. Ключ УЦ живёт только в
//! `/etc/canterlot/ca/` (root, 0600) и в контейнеры не монтируется.

use std::{fs, net::IpAddr, sync::Once};

use crate::{error::CtlError, fsx, layout::Layout};

pub use canterlot_pki::{Ca, pin_of};

static INSTALL_PROVIDER: Once = Once::new();

/// Ставит `aws-lc-rs` провайдером процесса: с `prefer-post-quantum` клиент
/// привязки предлагает `X25519MLKEM768` первой группой. Вызов идемпотентен.
pub fn install_crypto_provider() {
    INSTALL_PROVIDER.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Пределы одного наружного запроса: сколько ждать подключения и очередной порции тела.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub connect: std::time::Duration,
    pub read: std::time::Duration,
}

impl Default for Limits {
    /// Зависшее соединение не держит обновление вечно: 10 с на подключение, 60 с на чтение.
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(10),
            read: std::time::Duration::from_secs(60),
        }
    }
}

/// Клиент `reqwest` с провайдером TLS процесса: у возможностей `*-no-provider`
/// своего провайдера нет, без установленного reqwest паникует.
pub fn client() -> reqwest::Client {
    client_with(Limits::default())
}

pub fn client_with(limits: Limits) -> reqwest::Client {
    install_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(limits.connect)
        .read_timeout(limits.read)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            // HTTPS-выпуск не должен уехать на HTTP даже через редирект.
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if let Some(previous) = attempt.previous().last()
                && !redirect_allowed(previous, attempt.url())
            {
                attempt.error("https_required")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .expect("http client")
}

pub const MAX_REDIRECTS: usize = 5;

/// Переход с HTTPS на другой протокол запрещён; HTTP-источник (локальный сервер
/// выпусков в тестах) может перенаправлять внутри HTTP.
pub fn redirect_allowed(previous: &url::Url, next: &url::Url) -> bool {
    next.scheme() == "https" || previous.scheme() != "https"
}

fn tls_error(err: canterlot_pki::PkiError) -> CtlError {
    CtlError::Other(format!("tls_error: {err}"))
}

pub fn new_ca() -> Result<Ca, CtlError> {
    canterlot_pki::new_ca().map_err(tls_error)
}

/// SAN хаба: известные установщику имена и адреса плюс `localhost` и `127.0.0.1`
/// для воркера на том же хосте; без повторов, в порядке появления.
pub fn hub_names(known: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in known
        .iter()
        .map(String::as_str)
        .chain(["localhost", "127.0.0.1"])
    {
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// Возвращает (сертификат PEM, ключ PEM) хаба, подписанный УЦ.
pub fn issue_hub_cert(ca: &Ca, names: &[String]) -> Result<(String, String), CtlError> {
    canterlot_pki::issue_hub_cert(ca, names).map_err(tls_error)
}

pub fn load_ca(layout: &Layout) -> Result<Ca, CtlError> {
    let dir = layout.ca_dir();
    let cert_pem = fs::read_to_string(dir.join("ca.crt"))?;
    let key_pem = fs::read_to_string(dir.join("ca.key"))?;
    Ca::from_pem(cert_pem, key_pem).map_err(tls_error)
}

/// Записывает УЦ, только если его ещё нет: повторная установка не меняет доверие воркеров.
pub fn save_ca(layout: &Layout, ca: &Ca) -> Result<(), CtlError> {
    let dir = layout.ca_dir();
    fsx::ensure_dir(&layout.root, &dir, 0o700)?;
    fsx::write_new(&dir.join("ca.key"), ca.key_pem().as_bytes(), 0o600)?;
    fsx::write_new(&dir.join("ca.crt"), ca.cert_pem.as_bytes(), 0o644)?;
    Ok(())
}

/// Имя или адрес для SAN: DNS-имя из букв, цифр, точек и дефисов или IP-адрес.
fn valid_name(name: &str) -> bool {
    if name.parse::<IpAddr>().is_ok() {
        return true;
    }
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with(['-', '.'])
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// `canterlot tls add-name`: новый сертификат хаба от того же УЦ с прежними именами и новым,
/// затем пересоздание хаба. Отпечаток УЦ не меняется, поэтому воркеры доверяют дальше.
/// Под блокировкой хоста и с записью операции; повтор после сбоя продолжает её.
pub async fn add_name(
    name: &str,
    layout: &Layout,
    runner: &dyn crate::runner::Runner,
    host: &crate::install::Host,
) -> Result<crate::ops::OpRecord, CtlError> {
    use crate::{
        ops::{self, OpKind, OpRecord, OpResult},
        stack::{cmd, compose, run_ok},
        state::InstallState,
    };
    if !valid_name(name) {
        return Err(CtlError::BadName(name.into()));
    }
    crate::hub_update::elevate(host)?;
    let ops_dir = layout.ops_dir();
    fsx::ensure_dir(&layout.root, &ops_dir, 0o700)?;
    let _lock = ops::lock(&ops_dir)?;
    let mut state = InstallState::load(layout)?
        .filter(|s| s.components.hub)
        .ok_or(CtlError::HubNotInstalled)?;
    let current = fs::read_link(layout.hub_current())
        .ok()
        .and_then(|t| t.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .ok_or_else(|| CtlError::Other("hub_current_missing".into()))
        .and_then(|v| crate::cli::Version::parse(&v))?;
    let mut rec = match ops::unfinished(&ops_dir)? {
        Some(rec)
            if rec.kind == OpKind::TlsAddName && rec.details.name.as_deref() == Some(name) =>
        {
            rec
        }
        Some(rec) => return Err(CtlError::Unfinished(rec)),
        None => {
            let mut rec = OpRecord::new(OpKind::TlsAddName, Some(current.clone()));
            rec.details.name = Some(name.to_owned());
            ops::begin(&ops_dir, rec)?
        }
    };
    if state.hub_names.iter().any(|n| n == name) && rec.phase == "begin" {
        // Имя уже в сертификате: перевыпуск и перезапуск не нужны.
        ops::finish(&ops_dir, &mut rec, OpResult::Done)?;
        return Ok(rec);
    }
    if !state.hub_names.iter().any(|n| n == name) {
        ops::advance(&ops_dir, &mut rec, "issue")?;
        let mut known = state.hub_names.clone();
        known.push(name.to_owned());
        let ca = load_ca(layout)?;
        let (cert, key) = issue_hub_cert(&ca, &hub_names(&known))?;
        let dir = layout.hub_etc().join("tls");
        fsx::write_atomic_mode(&dir.join("hub.key"), key.as_bytes(), 0o640)?;
        fsx::write_atomic_mode(&dir.join("hub.crt"), cert.as_bytes(), 0o640)?;
        // Новые файлы созданы root; хаб читает их через группу.
        run_ok(
            runner,
            "chown",
            cmd(
                "chown",
                &[
                    "-h",
                    &format!("0:{}", state.hub_gid),
                    "--",
                    &dir.join("hub.key").display().to_string(),
                    &dir.join("hub.crt").display().to_string(),
                ],
            ),
        )
        .await?;
        state.hub_names = known;
        state.save(layout)?;
    }
    ops::advance(&ops_dir, &mut rec, "restart")?;
    run_ok(
        runner,
        "compose up hub",
        compose(
            layout,
            &["up", "-d", "--force-recreate", "--no-deps", "hub"],
        ),
    )
    .await?;
    crate::hub_update::probe(runner, layout, host, &current).await?;
    ops::finish(&ops_dir, &mut rec, OpResult::Done)?;
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::{extensions::GeneralName, prelude::*};

    #[test]
    fn hub_cert_has_all_names_and_chains_to_ca() {
        let ca = new_ca().unwrap();
        let names = hub_names(&["hub.example.internal".into(), "192.0.2.10".into()]);
        assert_eq!(
            names,
            [
                "hub.example.internal",
                "192.0.2.10",
                "localhost",
                "127.0.0.1"
            ]
        );
        let (cert_pem, key_pem) = issue_hub_cert(&ca, &names).unwrap();
        assert!(key_pem.contains("PRIVATE KEY"));

        let (_, ca_cert) = X509Certificate::from_der(&ca.cert_der).unwrap();
        assert!(ca_cert.is_ca());
        let ca_years = (ca_cert.validity().not_after.timestamp()
            - ca_cert.validity().not_before.timestamp())
            / 86_400;
        assert!(ca_years >= 3650, "CA lifetime {ca_years} days");

        let der = canterlot_pki::pem_der(&cert_pem).unwrap();
        let (_, cert) = X509Certificate::from_der(&der).unwrap();
        cert.verify_signature(Some(ca_cert.public_key())).unwrap();
        assert_eq!(cert.issuer(), ca_cert.subject());
        assert!(!cert.is_ca());
        let san = cert.subject_alternative_name().unwrap().unwrap();
        let mut dns = Vec::new();
        let mut ips = Vec::new();
        for name in &san.value.general_names {
            match name {
                GeneralName::DNSName(n) => dns.push(n.to_string()),
                GeneralName::IPAddress(bytes) => ips.push(bytes.to_vec()),
                _ => {}
            }
        }
        assert_eq!(dns, ["hub.example.internal", "localhost"]);
        assert_eq!(ips, [vec![192, 0, 2, 10], vec![127, 0, 0, 1]]);
    }

    #[test]
    fn save_and_load_ca_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().to_path_buf(), None);
        let ca = new_ca().unwrap();
        save_ca(&layout, &ca).unwrap();
        let loaded = load_ca(&layout).unwrap();
        assert_eq!(loaded.cert_der, ca.cert_der);
        assert_eq!(pin_of(&loaded.cert_der), pin_of(&ca.cert_der));
        // Повторное сохранение другого УЦ не заменяет существующий.
        save_ca(&layout, &new_ca().unwrap()).unwrap();
        assert_eq!(load_ca(&layout).unwrap().cert_der, ca.cert_der);
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(layout.ca_dir().join("ca.key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        // Новый сертификат хаба подписывается загруженным УЦ.
        issue_hub_cert(&loaded, &hub_names(&[])).unwrap();
    }
}

#[cfg(test)]
mod redirect_tests {
    use super::*;

    fn url(text: &str) -> url::Url {
        url::Url::parse(text).unwrap()
    }

    #[test]
    fn https_redirects_may_not_downgrade_to_http() {
        assert!(!redirect_allowed(
            &url("https://github.com/releases/v1"),
            &url("http://mirror.example/v1")
        ));
        assert!(redirect_allowed(
            &url("https://github.com/releases/v1"),
            &url("https://objects.example/v1")
        ));
        // Локальный HTTP-источник выпусков в тестах остаётся допустимым.
        assert!(redirect_allowed(
            &url("http://127.0.0.1:8080/a"),
            &url("http://127.0.0.1:8080/b")
        ));
        assert!(redirect_allowed(
            &url("http://127.0.0.1:8080/a"),
            &url("https://objects.example/v1")
        ));
    }
}
