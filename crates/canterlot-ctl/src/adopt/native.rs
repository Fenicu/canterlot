//! Чтение нативной установки хаба (`docs/deploy/pilot.md` §2–§3) для `canterlot adopt`.
//!
//! Всё берётся из конфигурации: путь `hub.toml`, `database_url_file`, сертификаты, манифест,
//! каталоги данных, необязательные монтирования. Относительные пути разрешаются от каталога
//! конфигурации, как их разрешает сам хаб. Настройка, которую перенос не умеет сохранить,
//! — отказ с её именем; молча выбросить её нельзя.

use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use url::Url;

use crate::{cli::Version, error::CtlError, layout::Layout};

/// Таблицы `HubConfig` этого выпуска. Новый ключ в `hub.toml` — отказ, пока `adopt` его
/// не знает: перенос обязан переписать файл целиком, а не потерять незнакомую таблицу.
const KNOWN_TOP_LEVEL: &[&str] = &[
    "database_url_file",
    "grpc_listen",
    "tls_cert",
    "tls_key",
    "tls_ca",
    "manifest",
    "database",
    "timers",
    "http",
    "limits",
    "activity",
    "hibernate",
    "scheduler",
    "attachments",
    "machines",
    "session_tools",
    "memory",
    "jobs",
    "sessions",
    "enroll",
    "orchestrator",
    "notify",
    "auth",
    "provider_status",
    "dictation",
    "runners",
    "deployment",
    "updates",
    "pricing",
    "model_benchmarks",
];

/// Сокет службы речи по умолчанию, как у `DictationConfig`.
pub const DEFAULT_SPEECH_SOCKET: &str = "/run/canterlot-speech/speech.sock";

fn unsupported(what: impl std::fmt::Display) -> CtlError {
    CtlError::NativeConfigUnsupported(what.to_string())
}

fn invalid(what: impl std::fmt::Display) -> CtlError {
    CtlError::NativeConfigInvalid(what.to_string())
}

/// Путь из конфигурации: относительный считается от каталога `hub.toml`, `..` запрещён.
/// Символические ссылки не разыменовываются: перенос идёт по записанному пути.
fn resolve(config_dir: &Path, value: &str, key: &str) -> Result<PathBuf, CtlError> {
    if value.is_empty() {
        return Err(invalid(format!("{key} is empty")));
    }
    // Двоеточие, кавычка и перевод строки ломают строку монтирования compose; `$`
    // compose раскрыл бы как переменную, а ` #` — как начало комментария. Такие пути
    // перенос не поддерживает и называет настройку.
    if value.contains([':', '"', '\n', '\r', '$']) || value.contains(" #") {
        return Err(invalid(format!(
            "{key} = {value} has characters not allowed in a compose mount"
        )));
    }
    let path = Path::new(value);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        config_dir.join(path)
    };
    if joined
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(invalid(format!(
            "{key} = {value} is not a plain absolute path"
        )));
    }
    Ok(joined)
}

fn table<'a>(root: &'a toml::Table, name: &str) -> Result<Option<&'a toml::Table>, CtlError> {
    match root.get(name) {
        None => Ok(None),
        Some(toml::Value::Table(t)) => Ok(Some(t)),
        Some(_) => Err(invalid(format!("[{name}] is not a table"))),
    }
}

fn table_str(t: &toml::Table, key: &str, full: &str) -> Result<String, CtlError> {
    match t.get(key) {
        Some(toml::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(invalid(format!("{full} is not a string"))),
        None => Err(invalid(format!("{full} is missing"))),
    }
}

fn opt_str(t: &toml::Table, key: &str, full: &str) -> Result<Option<String>, CtlError> {
    match t.get(key) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(format!("{full} is not a string"))),
    }
}

fn opt_bool(t: &toml::Table, key: &str, full: &str) -> Result<Option<bool>, CtlError> {
    match t.get(key) {
        None => Ok(None),
        Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid(format!("{full} is not a boolean"))),
    }
}

/// `host:port` точки gRPC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint {
    pub text: String,
    pub port: u16,
}

fn parse_endpoint(text: &str, key: &str) -> Result<Endpoint, CtlError> {
    let text = text.trim();
    let (host, port) = text
        .rsplit_once(':')
        .ok_or_else(|| invalid(format!("{key} = {text} is not host:port")))?;
    let port: u16 = port
        .parse()
        .map_err(|_| invalid(format!("{key} = {text} has no port")))?;
    if host.is_empty() {
        return Err(invalid(format!("{key} = {text} has no host")));
    }
    Ok(Endpoint {
        text: text.to_owned(),
        port,
    })
}

/// `postgres://canterlot:<password>@127.0.0.1:5432/canterlot` нативной установки.
/// Пароля может не быть: локальный источник проверяет службу по Unix-сокету, и перенос
/// не должен требовать пароль, которым он не пользуется.
#[derive(Clone, Eq, PartialEq)]
pub struct DbUrl {
    pub database: String,
    /// Имя локального хоста из URL: нужно, чтобы проверка источника шла тем же путём,
    /// которым ходит сам нативный хаб. `None` — сокет по умолчанию.
    pub host: Option<String>,
    /// Пароль источника, если он записан в URL. Пароля нет у локального источника:
    /// это не аргумент compose, а свойство нативного подключения.
    pub password: Option<String>,
    /// Порт нативного кластера: compose слушает только 5432, поэтому другой порт
    /// означает, что перенос читал бы не тот кластер.
    pub port: u16,
}

/// Пароль не должен попадать в журналы и отчёты ни через `Debug`, ни через ошибки.
impl std::fmt::Debug for DbUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbUrl")
            .field("database", &self.database)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Локальный хост или каталог Unix-сокета. SQLx считает каталогом любое значение
/// `host`, начинающееся с `/`; остальные локальные имена идут по TCP.
pub fn local_source_host(host: &str) -> bool {
    host.starts_with('/') || matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Стандартный каталог локального сокета PostgreSQL в Debian. Только он допускает
/// документированную строку с TCP-authority и `?host=` поверх неё: SQLx выберет сокет,
/// а `psql` проверки пойдёт туда же.
fn standard_local_socket_dir(host: &str) -> bool {
    matches!(host, "/var/run/postgresql" | "/run/postgresql")
}

/// Явный loopback TCP-authority. Каталог сокета в authority сюда не входит.
fn loopback_tcp_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn multiple_selectors() -> CtlError {
    unsupported(
        "database_url_file has more than one endpoint selector (host or hostaddr); adopt cannot tell which one SQLx would use",
    )
}

/// Хост по умолчанию так же, как его выбирает SQLx: первый существующий локальный
/// сокет из его списка, иначе `localhost`. Без этого `psql` мог бы пойти в другой
/// сокет, чем сам хаб.
fn default_source_host(port: u16) -> String {
    let socket = format!(".s.PGSQL.{port}");
    for candidate in ["/var/run/postgresql", "/private/tmp", "/tmp"] {
        if Path::new(candidate).join(&socket).exists() {
            return candidate.to_owned();
        }
    }
    "localhost".to_owned()
}

fn host_text(host: url::Host<&str>) -> String {
    match host {
        url::Host::Ipv6(ip) => ip.to_string(),
        url::Host::Ipv4(ip) => ip.to_string(),
        url::Host::Domain(domain) => domain.to_owned(),
    }
}

impl DbUrl {
    fn parse(text: &str) -> Result<Self, CtlError> {
        let text = text.trim();
        let url = Url::parse(text).map_err(|_| invalid("database_url_file is not a URL"))?;
        if !matches!(url.scheme(), "postgres" | "postgresql") {
            return Err(invalid("database_url_file scheme is not postgres"));
        }
        let authority = url.host().map(host_text);
        let mut host = authority.clone();
        // SQLx хранит TCP-хост и каталог сокета отдельно, а `fetch_socket` предпочитает
        // сокет. Свернуть несколько селекторов в одно поле значило бы угадывать, куда
        // пойдёт хаб, поэтому принимается не больше одного — кроме документированной
        // строки с loopback TCP-authority и `?host=` на стандартный локальный сокет:
        // там SQLx заведомо выбирает сокет.
        let mut query_selectors = 0usize;
        let mut query_socket: Option<String> = None;
        let mut query_endpoint = false;
        let mut port = url.port().unwrap_or(5432);
        let mut database = url.path().trim_start_matches('/').to_owned();
        let mut user = url.username().to_owned();
        let mut password = url
            .password()
            .filter(|password| !password.is_empty())
            .map(|password| {
                percent_encoding::percent_decode_str(password)
                    .decode_utf8()
                    .map(|password| password.into_owned())
                    .map_err(|_| invalid("database_url_file password is not UTF-8"))
            })
            .transpose()?;
        // Те же параметры, что понимает SQLx. Порядок важен: последнее значение
        // выигрывает, как и при разборе строки подключения хабом.
        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "host" => {
                    query_selectors += 1;
                    if query_selectors > 1 {
                        return Err(multiple_selectors());
                    }
                    query_endpoint = true;
                    let value = value.into_owned();
                    if value.starts_with('/') {
                        query_socket = Some(value.clone());
                    }
                    host = Some(value);
                }
                "hostaddr" => {
                    query_selectors += 1;
                    if query_selectors > 1 {
                        return Err(multiple_selectors());
                    }
                    value
                        .parse::<std::net::IpAddr>()
                        .map_err(|_| invalid("database_url_file hostaddr is not an address"))?;
                    query_endpoint = true;
                    host = Some(value.into_owned());
                }
                "port" => {
                    port = value
                        .parse()
                        .map_err(|_| invalid("database_url_file query port is not a number"))?;
                }
                "dbname" => database = value.into_owned(),
                // SQLx этого параметра не знает: принимать его значило бы разойтись
                // с тем, какую базу выберет сам хаб.
                "database" => {
                    return Err(unsupported(
                        "database_url_file query parameter database is not supported",
                    ));
                }
                "user" => user = value.into_owned(),
                "password" => password = (!value.is_empty()).then(|| value.into_owned()),
                // SQLx их не понимает, а libpq понял бы как перенаправление источника.
                "service" | "servicefile" | "passfile" => {
                    return Err(unsupported(
                        "database_url_file query service, servicefile or passfile is not supported",
                    ));
                }
                _ => {}
            }
        }
        // Query-host для источника с паролем — новая маршрутизация. Старый путь
        // берёт хост только из authority; иначе пришлось бы передавать пароль в argv
        // или молча доверять сокету, который дамп не проверял.
        if query_endpoint && password.is_some() {
            return Err(unsupported(
                "database_url_file query host or hostaddr is supported only for a passwordless local source",
            ));
        }
        // Документированный локальный источник: явный loopback TCP-authority плюс ровно
        // один `?host=` на стандартный каталог сокета. SQLx выбирает сокет, поэтому
        // проверка источника пойдёт туда же. Всё остальное с двумя селекторами —
        // отказ: hostaddr, повтор host, нестандартный или относительный путь, чужой
        // authority.
        let socket_override = authority.as_deref().is_some_and(loopback_tcp_host)
            && query_selectors == 1
            && query_socket
                .as_deref()
                .is_some_and(standard_local_socket_dir)
            && password.is_none();
        if authority.is_some() && query_selectors > 0 && !socket_override {
            return Err(multiple_selectors());
        }
        if let Some(host) = &host
            && !local_source_host(host)
        {
            return Err(unsupported(
                "database_url_file host is not the local cluster",
            ));
        }
        if port != 5432 {
            return Err(unsupported(
                "database_url_file port is not 5432; the compose database listens on 5432",
            ));
        }
        if database != "canterlot" {
            return Err(unsupported("database_url_file database is not canterlot"));
        }
        if user != "canterlot" {
            return Err(unsupported("database_url_file user is not canterlot"));
        }
        Ok(Self {
            database,
            host,
            password,
            port,
        })
    }

    /// Пароль источника, если он записан; у локального подключения без пароля его нет.
    pub fn source_password(&self) -> Option<&str> {
        self.password.as_deref()
    }

    /// Строка для compose: служба `postgres`, база `canterlot` и пароль роли в новом
    /// кластере. Пароль источника передаётся сюда явно: у локального источника без
    /// пароля он сгенерирован для назначения.
    pub fn compose_url(&self, role_password: &str) -> Result<String, CtlError> {
        if role_password.is_empty() {
            return Err(invalid("compose database password is empty"));
        }
        let mut url = Url::parse("postgres://canterlot@postgres:5432/canterlot")
            .map_err(|_| invalid("compose database URL"))?;
        url.set_password(Some(role_password))
            .map_err(|_| invalid("compose database password"))?;
        Ok(url.to_string())
    }

    /// Аргументы `psql`, называющие тот же локальный источник, что выберет SQLx: роль,
    /// база, порт и хост или каталог сокета. Пароль сюда не входит: метод вызывается
    /// только для источника без пароля.
    pub fn source_psql_args(&self) -> Vec<String> {
        let host = self
            .host
            .clone()
            .unwrap_or_else(|| default_source_host(self.port));
        vec![
            "-U".to_owned(),
            "canterlot".to_owned(),
            "-d".to_owned(),
            self.database.clone(),
            "-p".to_owned(),
            self.port.to_string(),
            "-h".to_owned(),
            host,
        ]
    }
}

/// Сертификаты и УЦ нативного хаба.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tls {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub ca_cert: Option<PathBuf>,
    pub ca_key: Option<PathBuf>,
}

/// Снимок файла ключа облачных раннеров: общее чтение и проверка живут в
/// [`crate::cloud_key`], здесь только публичное имя для полей нативной установки.
pub use crate::cloud_key::CloudKey;

/// Всё, что `adopt` читает у нативной установки.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeInstall {
    pub config: PathBuf,
    /// Разобранный `hub.toml` целиком: таблицы, которые перенос не меняет, сохраняются.
    pub doc: toml::Table,
    pub db_url_file: PathBuf,
    pub db: DbUrl,
    pub proxy_secret: PathBuf,
    pub tls: Tls,
    pub manifest: PathBuf,
    pub attachments: PathBuf,
    pub geoip: PathBuf,
    pub notify_token: Option<PathBuf>,
    /// Безопасный снимок ключа Gotify: путь, байты и хеш одного чтения. Заполняется
    /// после проверки доступа учётной записи нативного юнита, до отпечатка и копии.
    pub notify_token_snapshot: Option<CloudKey>,
    /// Ключ облачных раннеров из `[runners.cloud].key_file`: путь, байты и хеш одного
    /// безопасно прочитанного снимка. Права и владелец нативного файла не меняются.
    pub cloud_key: Option<CloudKey>,
    /// Ключ справочных данных Artificial Analysis из `[model_benchmarks].key_file`.
    /// Таблица необязательна: без `key_file` функция выключена.
    pub model_benchmarks_key: Option<PathBuf>,
    /// Безопасный снимок ключа справочных данных: путь, байты и хеш одного чтения.
    /// Заполняется после проверки доступа учётной записи нативного юнита.
    pub model_benchmarks_key_snapshot: Option<CloudKey>,
    pub speech_socket: Option<PathBuf>,
    pub origin: String,
    pub rp_id: Option<String>,
    pub grpc: Endpoint,
    pub grpc_listen_ip: std::net::IpAddr,
    pub grpc_listen_port: u16,
    /// Адрес из `[http].listen`, если он назван: gRPC и порт Caddy публикуются на нём же.
    pub http_listen_ip: Option<std::net::IpAddr>,
    pub front_ip: std::net::IpAddr,
    pub owner_login: String,
    pub hub_names: Vec<String>,
}

impl NativeInstall {
    pub fn config_dir(&self) -> &Path {
        self.config.parent().unwrap_or(Path::new("/"))
    }

    /// Отпечаток настроек, влияющих на перенос: продолжение после сбоя сверяет его,
    /// чтобы не переносить изменившуюся установку по старой записи. Пароль входит
    /// только своим хешем.
    pub fn fingerprint(&self) -> String {
        let mut text = String::new();
        let mut add = |key: &str, value: &str| {
            text.push_str(key);
            text.push('=');
            text.push_str(value);
            text.push('\n');
        };
        add("config", &self.config.display().to_string());
        add("db_url", &self.db_url_file.display().to_string());
        add("db_name", &self.db.database);
        // Для источника с паролем строка та же, что и раньше: продолжение старой записи
        // не должно упираться в отпечаток после обновления утилиты. Локальный источник
        // без пароля отличается и самим отсутствием пароля, и записанным хостом.
        match &self.db.password {
            Some(password) => add(
                "db_password_sha256",
                &hex(&Sha256::digest(password.as_bytes())),
            ),
            None => {
                add("db_password_sha256", "local-no-password");
                add("db_host", self.db.host.as_deref().unwrap_or(""));
            }
        }
        // Пути мало: содержимое копируется в prepare и иначе не обновилось бы, если
        // между подготовкой и окном перевыпустили сертификат или сменили секрет.
        for (key, path) in [
            ("config", Some(&self.config)),
            ("db_url_file", Some(&self.db_url_file)),
            ("proxy", Some(&self.proxy_secret)),
            ("tls_cert", Some(&self.tls.cert)),
            ("tls_key", Some(&self.tls.key)),
            ("tls_ca", self.tls.ca_cert.as_ref()),
            // Ключ УЦ копируется в каталог установщика: смена ключа посреди операции
            // сделала бы копию чужой.
            ("tls_ca_key", self.tls.ca_key.as_ref()),
            ("manifest", Some(&self.manifest)),
        ] {
            let digest = path
                .and_then(|path| std::fs::read(path).ok())
                .map(|bytes| hex(&Sha256::digest(&bytes)))
                .unwrap_or_default();
            add(&format!("{key}_sha256"), &digest);
        }
        // Ключ уведомлений входит в отпечаток только сверенным снимком: файл читается
        // безопасным открытием после проверки доступа нативной учётной записи.
        add(
            "notify_sha256",
            self.notify_token_snapshot
                .as_ref()
                .map(CloudKey::digest)
                .unwrap_or_default(),
        );
        // Ключ облачных раннеров входит в отпечаток снимком, а не повторным чтением:
        // ошибка чтения не должна подменяться пустым хешем.
        match &self.cloud_key {
            Some(key) => {
                add("cloud_key", &key.path().display().to_string());
                add("cloud_key_sha256", key.digest());
            }
            None => {
                add("cloud_key", "");
                add("cloud_key_sha256", "");
            }
        }
        // Ключ справочных данных входит в отпечаток только когда таблица его задаёт.
        // Установка без неё даёт прежний хеш, поэтому незавершённая запись прежней
        // версии продолжается без ложного «настройки изменились».
        if let Some(path) = &self.model_benchmarks_key {
            add("model_benchmarks_key", &path.display().to_string());
            add(
                "model_benchmarks_key_sha256",
                self.model_benchmarks_key_snapshot
                    .as_ref()
                    .map(CloudKey::digest)
                    .unwrap_or_default(),
            );
        }
        add("proxy", &self.proxy_secret.display().to_string());
        add("tls_cert", &self.tls.cert.display().to_string());
        add("tls_key", &self.tls.key.display().to_string());
        add("manifest", &self.manifest.display().to_string());
        add("attachments", &self.attachments.display().to_string());
        add("geoip", &self.geoip.display().to_string());
        add(
            "notify",
            &self
                .notify_token
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        add(
            "speech",
            &self
                .speech_socket
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        add("origin", &self.origin);
        add("rp_id", self.rp_id.as_deref().unwrap_or(""));
        add("grpc", &self.grpc.text);
        add("front", &self.front_ip.to_string());
        add("login", &self.owner_login);
        hex(&Sha256::digest(text.as_bytes()))
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Путь нативного `hub.toml` в раскладке пилота.
pub fn config_path(layout: &Layout) -> PathBuf {
    layout.root.join("etc/canterlot/hub.toml")
}

fn one_front_ip(value: &toml::Value) -> Result<std::net::IpAddr, CtlError> {
    let list = match value {
        toml::Value::Array(list) => list,
        _ => return Err(invalid("[http].trusted_proxies is not an array")),
    };
    let [entry] = list.as_slice() else {
        return Err(unsupported(format!(
            "[http].trusted_proxies has {} entries; adopt needs exactly the front proxy",
            list.len()
        )));
    };
    let toml::Value::String(entry) = entry else {
        return Err(invalid("[http].trusted_proxies holds a non-string"));
    };
    let (ip, prefix) = entry
        .split_once('/')
        .ok_or_else(|| unsupported(format!("[http].trusted_proxies {entry} is not a network")))?;
    let ip: std::net::IpAddr = ip
        .parse()
        .map_err(|_| invalid(format!("[http].trusted_proxies {entry} is not an address")))?;
    let ok = match ip {
        std::net::IpAddr::V4(_) => prefix == "32",
        std::net::IpAddr::V6(_) => prefix == "128",
    };
    if !ok {
        return Err(unsupported(format!(
            "[http].trusted_proxies {entry} is not a single address"
        )));
    }
    Ok(ip)
}

/// Манифест не должен лежать внутри путей, которые откатываются вместе с базой
/// (`docs/deploy/pilot.md` §8.1).
fn manifest_outside_restores(layout: &Layout, manifest: &Path) -> Result<(), CtlError> {
    for path in [
        layout.pg_data(),
        layout.backups(),
        layout.root.join("var/lib/postgresql"),
        layout.root.join("var/lib/canterlot/postgres"),
    ] {
        if manifest.starts_with(&path) {
            return Err(invalid(format!(
                "manifest {} lies inside the database restore path {}",
                manifest.display(),
                path.display()
            )));
        }
    }
    Ok(())
}

/// Читает нативную установку. Ошибки — отказы с именем настройки или пути.
pub fn read(layout: &Layout) -> Result<NativeInstall, CtlError> {
    read_with(layout, None)
}

/// То же с явной точкой gRPC: она нужна, когда нативный `grpc_listen` слушает все адреса.
pub fn read_with(
    layout: &Layout,
    endpoint_override: Option<&str>,
) -> Result<NativeInstall, CtlError> {
    read_at(layout, &config_path(layout), endpoint_override)
}

/// То же с явным путём конфигурации: тесты используют временный корень.
pub fn read_at(
    layout: &Layout,
    config: &Path,
    endpoint_override: Option<&str>,
) -> Result<NativeInstall, CtlError> {
    let text = std::fs::read_to_string(config).map_err(|err| {
        CtlError::Other(format!(
            "native_config_missing: {}: {err}",
            config.display()
        ))
    })?;
    let doc: toml::Table = toml::from_str(&text)
        .map_err(|_| invalid(format!("{} is not valid TOML", config.display())))?;
    for key in doc.keys() {
        if !KNOWN_TOP_LEVEL.contains(&key.as_str()) {
            return Err(unsupported(format!(
                "hub.toml table or key [{key}] is not supported by canterlot adopt"
            )));
        }
    }
    refuse_unmounted_settings(&doc)?;
    let config_dir = config.parent().unwrap_or(Path::new("/"));

    let path_key = |key: &str| -> Result<PathBuf, CtlError> {
        let value = match doc.get(key) {
            Some(toml::Value::String(s)) => s.clone(),
            Some(_) => return Err(invalid(format!("{key} is not a string"))),
            None => return Err(invalid(format!("{key} is missing"))),
        };
        resolve(config_dir, &value, key)
    };

    let db_url_file = path_key("database_url_file")?;
    let db_text = std::fs::read_to_string(&db_url_file).map_err(|err| {
        CtlError::Other(format!(
            "native_db_url_missing: {}: {err}",
            db_url_file.display()
        ))
    })?;
    let db = DbUrl::parse(&db_text)?;

    let grpc_listen = path_key_string(&doc, "grpc_listen")?;
    let (grpc_listen_ip, grpc_listen_port) = grpc_listen
        .rsplit_once(':')
        .ok_or_else(|| invalid(format!("grpc_listen = {grpc_listen} is not address:port")))?;
    let grpc_listen_port: u16 = grpc_listen_port
        .parse()
        .map_err(|_| invalid(format!("grpc_listen = {grpc_listen} has no port")))?;
    if grpc_listen_ip.is_empty() {
        return Err(invalid("grpc_listen has no address"));
    }
    let grpc_listen_ip: std::net::IpAddr = grpc_listen_ip
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map_err(|_| invalid(format!("grpc_listen = {grpc_listen} is not an address")))?;

    let http = table(&doc, "http")?.ok_or_else(|| invalid("[http] is missing"))?;
    let proxy_secret = resolve(
        config_dir,
        &table_str(http, "proxy_secret_file", "[http].proxy_secret_file")?,
        "[http].proxy_secret_file",
    )?;
    let allowed_origins = match http.get("allowed_origins") {
        Some(toml::Value::Array(list)) => list.clone(),
        _ => return Err(invalid("[http].allowed_origins is missing or not an array")),
    };
    let owner_login = table_str(http, "owner_login", "[http].owner_login")?;
    let front_ip = one_front_ip(
        http.get("trusted_proxies")
            .ok_or_else(|| invalid("[http].trusted_proxies is missing"))?,
    )?;
    // Хаб слушал LAN-адрес, а не всё: порт Caddy публикуется на том же адресе.
    let http_listen_ip = match http.get("listen") {
        None => None,
        Some(toml::Value::String(text)) => {
            let (host, _) = text
                .rsplit_once(':')
                .ok_or_else(|| invalid(format!("[http].listen = {text} is not address:port")))?;
            let ip: std::net::IpAddr =
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse()
                    .map_err(|_| invalid(format!("[http].listen = {text} is not an address")))?;
            (!ip.is_unspecified()).then_some(ip)
        }
        Some(_) => return Err(invalid("[http].listen is not a string")),
    };

    let auth = table(&doc, "auth")?;
    let auth_origin = match auth {
        Some(auth) => opt_str(auth, "origin", "[auth].origin")?,
        None => None,
    };
    let rp_id = match auth {
        Some(auth) => opt_str(auth, "rp_id", "[auth].rp_id")?,
        None => None,
    };
    let origin = match auth_origin {
        Some(origin) => origin,
        None => match allowed_origins.first() {
            Some(toml::Value::String(s)) => s.clone(),
            _ => return Err(invalid("[http].allowed_origins is empty")),
        },
    };
    let parsed_origin =
        Url::parse(&origin).map_err(|_| invalid(format!("origin {origin} is not a URL")))?;
    if parsed_origin.scheme() != "https"
        || parsed_origin.host_str().is_none()
        || parsed_origin.path() != "/"
        || parsed_origin.query().is_some()
    {
        return Err(invalid(format!(
            "origin {origin} must be https://<host> without a path"
        )));
    }
    if !allowed_origins
        .iter()
        .filter_map(|v| v.as_str())
        .any(|v| v.trim_end_matches('/') == origin.trim_end_matches('/'))
    {
        return Err(invalid(format!(
            "origin {origin} is not in allowed_origins"
        )));
    }

    let manifest = path_key("manifest")?;
    if !manifest.is_file() {
        return Err(CtlError::Other(format!(
            "manifest_missing: {}",
            manifest.display()
        )));
    }
    // Ключ AA не должен совпадать с манифестом: иначе разбор TOML читал бы секрет и
    // мог бы показать строку источника в диагностике. Отказ — до чтения содержимого.
    if let Some(key) = model_benchmarks_key_path(config_dir, &doc).ok().flatten() {
        use std::os::unix::fs::MetadataExt as _;
        let same_path = key == manifest;
        let same_inode = std::fs::metadata(&key)
            .ok()
            .zip(std::fs::metadata(&manifest).ok())
            .is_some_and(|(left, right)| left.dev() == right.dev() && left.ino() == right.ino());
        if same_path || same_inode {
            return Err(unsupported(
                "manifest and [model_benchmarks].key_file point to the same file; adopt does not parse one secret as the other",
            ));
        }
    }
    manifest_outside_restores(layout, &manifest)?;
    let manifest_text = std::fs::read_to_string(&manifest)?;
    let manifest_doc: toml::Table = toml::from_str(&manifest_text)
        .map_err(|_| invalid(format!("manifest {} is not valid TOML", manifest.display())))?;
    if opt_bool(
        &manifest_doc,
        "restore_in_progress",
        "manifest restore_in_progress",
    )? == Some(true)
    {
        return Err(CtlError::RestoreInProgress);
    }

    let attachments = match table(&doc, "attachments")? {
        Some(t) => resolve(
            config_dir,
            &table_str(t, "blob_dir", "[attachments].blob_dir")?,
            "[attachments].blob_dir",
        )?,
        None => return Err(invalid("[attachments].blob_dir is missing")),
    };
    if !attachments.is_dir() {
        return Err(CtlError::Other(format!(
            "native_attachments_missing: {}",
            attachments.display()
        )));
    }
    let geoip = match table(&doc, "auth")?.and_then(|a| a.get("geoip")) {
        Some(toml::Value::Table(t)) => resolve(
            config_dir,
            &table_str(t, "path", "[auth.geoip].path")?,
            "[auth.geoip].path",
        )?,
        Some(_) => return Err(invalid("[auth.geoip] is not a table")),
        None => return Err(invalid("[auth.geoip].path is missing")),
    };

    let cloud_key = cloud_key_from_doc(layout, config_dir, &doc, &attachments, &geoip)?;
    let model_benchmarks_key =
        model_benchmarks_key_from_doc(layout, config_dir, &doc, &attachments, &geoip)?;
    // Ранний снимок даёт отпечатку содержимое и заранее отвергает негодный файл. Доступ
    // учётной записи службы проверяется позже по метаданным отдельного безопасного
    // открытия в prepare; этот снимок для решения о доступе не используется.
    let model_benchmarks_key_snapshot = match &model_benchmarks_key {
        Some(path) => {
            let (_, key) = crate::cloud_key::read_native_snapshot(
                path,
                "[model_benchmarks].key_file",
                "native_model_benchmarks_key",
            )?;
            validate_model_benchmarks_key(&key)?;
            Some(key)
        }
        None => None,
    };

    let notify_token = match table(&doc, "notify")?.and_then(|n| n.get("gotify")) {
        Some(toml::Value::Table(t)) => opt_str(t, "token_file", "[notify.gotify].token_file")?
            .map(|v| resolve(config_dir, &v, "[notify.gotify].token_file"))
            .transpose()?,
        _ => None,
    };
    if let Some(file) = &notify_token {
        // Байты не читаются при разборе конфигурации: сначала проверяются метаданные,
        // безопасное открытие и доступ нативной учётной записи, уже в prepare.
        match std::fs::symlink_metadata(file) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(CtlError::Other(format!(
                    "native_notify_token_missing: {}",
                    file.display()
                )));
            }
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "native_notify_token_unreadable: {}: {err}",
                    file.display()
                )));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CtlError::NativeConfigUnsupported(format!(
                    "[notify.gotify].token_file = {} is a symbolic link; adopt does not follow it",
                    file.display()
                )));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(CtlError::NativeConfigUnsupported(format!(
                    "[notify.gotify].token_file = {} is not a regular file; adopt copies only a regular file",
                    file.display()
                )));
            }
            Ok(_) => {}
        }
    }

    let dictation = table(&doc, "dictation")?;
    let dictation_enabled = match dictation {
        Some(t) => opt_bool(t, "enabled", "[dictation].enabled")?.unwrap_or(true),
        None => true,
    };
    let speech_socket = if dictation_enabled {
        let configured = match dictation {
            Some(t) => opt_str(t, "socket", "[dictation].socket")?,
            None => None,
        };
        let socket = match configured {
            Some(value) => resolve(config_dir, &value, "[dictation].socket")?,
            None => PathBuf::from(DEFAULT_SPEECH_SOCKET),
        };
        // Сокета может не быть: диктовка мягкая, хаб без неё работает.
        Some(socket)
    } else {
        None
    };

    let tls_cert = path_key("tls_cert")?;
    let tls_key = path_key("tls_key")?;
    let tls_ca = match doc.get("tls_ca") {
        None => None,
        Some(toml::Value::String(_)) => Some(path_key("tls_ca")?),
        Some(_) => return Err(invalid("tls_ca is not a string")),
    };
    for (key, path) in [
        ("tls_cert", Some(&tls_cert)),
        ("tls_key", Some(&tls_key)),
        ("tls_ca", tls_ca.as_ref()),
    ] {
        if let Some(path) = path
            && !path.is_file()
        {
            return Err(CtlError::Other(format!(
                "native_tls_missing: {key} {}",
                path.display()
            )));
        }
    }
    // Ключ УЦ нужен только `tls add-name`: без него сертификат не перевыпустить.
    // Лежит рядом с сертификатом УЦ или в каталоге установщика `etc/canterlot/ca`.
    let ca_key = tls_ca
        .as_ref()
        .and_then(|ca| ca.parent())
        .map(|dir| dir.join("ca.key"))
        .filter(|path| path.is_file())
        .or_else(|| Some(config_dir.join("ca/ca.key")).filter(|path| path.is_file()));

    let grpc = match table(&doc, "enroll")? {
        Some(t) => match opt_str(t, "grpc_endpoint", "[enroll].grpc_endpoint")? {
            Some(text) => {
                let endpoint = parse_endpoint(&text, "[enroll].grpc_endpoint")?;
                // Публикуется порт прослушивания: точка из конфигурации должна называть
                // его же, иначе воркеры пошли бы на порт, которого нет.
                if endpoint.port != grpc_listen_port {
                    return Err(unsupported(format!(
                        "[enroll].grpc_endpoint {text} names port {}, but grpc_listen uses {grpc_listen_port}; adopt publishes the listen port",
                        endpoint.port
                    )));
                }
                endpoint
            }
            None => endpoint_from_listen(
                &grpc_listen,
                grpc_listen_ip,
                grpc_listen_port,
                endpoint_override,
            )?,
        },
        None => endpoint_from_listen(
            &grpc_listen,
            grpc_listen_ip,
            grpc_listen_port,
            endpoint_override,
        )?,
    };

    let cert_pem = std::fs::read_to_string(&tls_cert)?;
    let hub_names = canterlot_pki::cert_names(&cert_pem).unwrap_or_default();

    Ok(NativeInstall {
        config: config.to_path_buf(),
        doc,
        db_url_file,
        db,
        proxy_secret,
        tls: Tls {
            cert: tls_cert,
            key: tls_key,
            ca_cert: tls_ca,
            ca_key,
        },
        manifest,
        attachments,
        geoip,
        notify_token,
        notify_token_snapshot: None,
        cloud_key,
        model_benchmarks_key,
        model_benchmarks_key_snapshot,
        speech_socket,
        origin,
        rp_id,
        grpc,
        grpc_listen_ip,
        grpc_listen_port,
        http_listen_ip,
        front_ip,
        owner_login,
        hub_names,
    })
}

/// Настройки с путями, которые перенос не монтирует. Относительный путь в контейнере
/// разрешался бы от `/etc/canterlot/hub` и молча указывал бы в никуда, поэтому такая
/// настройка отвергается по имени, а не переносится как есть. Ключ облачных раннеров
/// переносится отдельно: [`cloud_key_from_doc`] копирует только сам файл.
fn refuse_unmounted_settings(doc: &toml::Table) -> Result<(), CtlError> {
    if let Some(deployment) = table(doc, "deployment")?
        && let Some(file) = opt_str(deployment, "started_file", "[deployment].started_file")?
    {
        return Err(unsupported(format!(
            "[deployment].started_file = {file} is not mounted into the hub container; adopt cannot carry it"
        )));
    }
    Ok(())
}

/// Ключ сервисного аккаунта из `[runners.cloud]`. Сначала проверяется, что записанный
/// путь не указывает в область, которую установщик создаёт, перезаписывает или удаляет,
/// затем файл читается безопасным открытием. Байты одного снимка дальше идут и в
/// отпечаток, и в копию; содержимое не печатается.
fn cloud_key_from_doc(
    layout: &Layout,
    config_dir: &Path,
    doc: &toml::Table,
    attachments: &Path,
    geoip: &Path,
) -> Result<Option<CloudKey>, CtlError> {
    let Some(runners) = table(doc, "runners")? else {
        return Ok(None);
    };
    let Some(cloud) = runners.get("cloud") else {
        return Ok(None);
    };
    let Some(cloud) = cloud.as_table() else {
        return Err(invalid("[runners.cloud] is not a table"));
    };
    let Some(value) = opt_str(cloud, "key_file", "[runners.cloud].key_file")? else {
        return Ok(None);
    };
    let path = resolve(config_dir, &value, "[runners.cloud].key_file")?;
    refuse_installer_alias(
        layout,
        &path,
        attachments,
        geoip,
        "[runners.cloud].key_file",
        &value,
    )?;
    crate::cloud_key::read_snapshot(&path, "[runners.cloud].key_file").map(Some)
}

/// Путь `[model_benchmarks].key_file`, если таблица его задаёт. Таблица без `key_file`
/// оставляет функцию выключенной; относительный путь считается от нативного `hub.toml`.
/// Сам файл читается позже, после проверки доступа учётной записи службы.
/// `hub-init.toml` — новая точка, которую перенос создаёт только при включённом AA.
/// Она не должна совпадать ни с одним нативным файлом: иначе запись конфигурации
/// затрёт манифест, ключ или другой источник, нужный для возврата.
pub(crate) fn refuse_hub_init_alias(
    layout: &Layout,
    native: &NativeInstall,
) -> Result<(), CtlError> {
    use std::os::unix::fs::MetadataExt as _;
    if native.model_benchmarks_key.is_none() {
        return Ok(());
    }
    let dest = layout.hub_etc().join("hub-init.toml");
    let dest_meta = std::fs::metadata(&dest).ok();
    let mut inputs: Vec<(&str, &Path)> = vec![
        ("hub.toml", &native.config),
        ("database_url_file", &native.db_url_file),
        ("[http].proxy_secret_file", &native.proxy_secret),
        ("tls_cert", &native.tls.cert),
        ("tls_key", &native.tls.key),
        ("manifest", &native.manifest),
    ];
    if let Some(path) = &native.tls.ca_cert {
        inputs.push(("tls_ca", path));
    }
    if let Some(path) = &native.notify_token {
        inputs.push(("[notify.gotify].token_file", path));
    }
    if let Some(key) = &native.cloud_key {
        inputs.push(("[runners.cloud].key_file", key.path()));
    }
    if let Some(path) = &native.model_benchmarks_key {
        inputs.push(("[model_benchmarks].key_file", path));
    }
    for (setting, path) in inputs {
        let same_path = path == dest.as_path();
        let same_inode = dest_meta
            .as_ref()
            .zip(std::fs::metadata(path).ok())
            .is_some_and(|(left, right)| left.dev() == right.dev() && left.ino() == right.ino());
        if same_path || same_inode {
            return Err(unsupported(format!(
                "{} is also the native {setting}; adopt does not overwrite a file needed for native recovery",
                dest.display()
            )));
        }
    }
    Ok(())
}

fn model_benchmarks_key_path(
    config_dir: &Path,
    doc: &toml::Table,
) -> Result<Option<PathBuf>, CtlError> {
    let Some(benchmarks) = table(doc, "model_benchmarks")? else {
        return Ok(None);
    };
    let Some(value) = opt_str(benchmarks, "key_file", "[model_benchmarks].key_file")? else {
        return Ok(None);
    };
    resolve(config_dir, &value, "[model_benchmarks].key_file").map(Some)
}

fn model_benchmarks_key_from_doc(
    layout: &Layout,
    config_dir: &Path,
    doc: &toml::Table,
    attachments: &Path,
    geoip: &Path,
) -> Result<Option<PathBuf>, CtlError> {
    let Some(path) = model_benchmarks_key_path(config_dir, doc)? else {
        return Ok(None);
    };
    let value = path.display().to_string();
    refuse_installer_alias(
        layout,
        &path,
        attachments,
        geoip,
        "[model_benchmarks].key_file",
        &value,
    )?;
    Ok(Some(path))
}

/// Канонический путь даже для ещё не созданного файла: ближайший существующий предок
/// разрешается, остаток приписывается лексически. Нужен, чтобы поймать символические
/// псевдонимы каталогов копии до их создания.
fn effective_canonical(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if current.exists() {
            let mut out = std::fs::canonicalize(current).ok()?;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        missing.push(current.file_name()?.to_os_string());
        current = current.parent()?;
    }
}

/// Ключ справочных данных не должен лежать в каталоге, который уже монтируется в
/// контейнеры, и не должен совпадать с другим переносимым секретом: иначе копия
/// окажется в службе, которой ключ не положен, или один секрет попадёт в две точки.
pub(crate) fn refuse_model_benchmarks_overlap(
    layout: &Layout,
    native: &NativeInstall,
) -> Result<(), CtlError> {
    use std::os::unix::fs::MetadataExt as _;
    let Some(key) = &native.model_benchmarks_key else {
        return Ok(());
    };
    let mut mounted = vec![native.attachments.clone()];
    if let Some(dir) = native.geoip.parent() {
        mounted.push(dir.to_path_buf());
    }
    if let Some(dir) = native
        .speech_socket
        .as_ref()
        .and_then(|socket| socket.parent())
    {
        mounted.push(dir.to_path_buf());
    }
    for dir in &mounted {
        if key.starts_with(dir) {
            return Err(unsupported(format!(
                "[model_benchmarks].key_file = {} lies inside {}, which is mounted into the hub container; adopt cannot keep the key private",
                key.display(),
                dir.display()
            )));
        }
    }
    let key_canonical = effective_canonical(key).ok_or_else(|| {
        unsupported(format!(
            "[model_benchmarks].key_file = {} cannot be resolved to a canonical path; adopt cannot prove mount isolation",
            key.display()
        ))
    })?;
    let staged = layout.model_benchmarks_key();
    let staged_canonical = effective_canonical(&staged).ok_or_else(|| {
        unsupported(format!(
            "the model benchmarks key destination {} cannot be resolved to a canonical path; adopt cannot prove mount isolation",
            staged.display()
        ))
    })?;
    for dir in &mounted {
        if !dir.exists() {
            continue;
        }
        let canonical = std::fs::canonicalize(dir).map_err(|err| {
            unsupported(format!(
                "the mounted directory {} cannot be resolved ({err}); adopt cannot prove model benchmarks key isolation",
                dir.display()
            ))
        })?;
        if key_canonical.starts_with(&canonical) || staged_canonical.starts_with(&canonical) {
            return Err(unsupported(format!(
                "[model_benchmarks].key_file = {} or its staged copy is effectively inside {}, which is mounted into the hub container; adopt cannot keep the key private",
                key.display(),
                dir.display()
            )));
        }
    }
    let key_meta = std::fs::metadata(key).ok();
    let mut sensitive: Vec<(&str, &Path)> = vec![
        ("[http].proxy_secret_file", &native.proxy_secret),
        ("database_url_file", &native.db_url_file),
        ("tls_cert", &native.tls.cert),
        ("tls_key", &native.tls.key),
        ("manifest", &native.manifest),
        ("hub.toml", &native.config),
    ];
    if let Some(path) = &native.tls.ca_cert {
        sensitive.push(("tls_ca", path));
    }
    if let Some(path) = &native.tls.ca_key {
        sensitive.push(("tls_ca_key", path));
    }
    if let Some(path) = &native.notify_token {
        sensitive.push(("[notify.gotify].token_file", path));
    }
    if let Some(key) = &native.cloud_key {
        sensitive.push(("[runners.cloud].key_file", key.path()));
    }
    for (setting, path) in sensitive {
        let same_path = key == path;
        let same_inode = key_meta
            .as_ref()
            .zip(std::fs::metadata(path).ok())
            .is_some_and(|(left, right)| left.dev() == right.dev() && left.ino() == right.ino());
        if same_path || same_inode {
            return Err(unsupported(format!(
                "[model_benchmarks].key_file = {} is also {setting}; adopt would copy the same secret to another mounted destination",
                key.display()
            )));
        }
    }
    for generated in [
        layout.install_toml(),
        layout.notify_token(),
        layout.cloud_key(),
        layout.model_benchmarks_key(),
        layout.hub_etc().join("proxy.secret"),
        layout.hub_etc().join("db.url"),
        layout.hub_etc().join("hub-init.toml"),
    ] {
        if key == &generated {
            return Err(unsupported(format!(
                "[model_benchmarks].key_file = {} is an installer destination; adopt does not read a file it will rewrite",
                key.display()
            )));
        }
    }
    Ok(())
}

/// Безопасный снимок `[notify.gotify].token_file`: `openat2` без символических и
/// магических ссылок, обычный файл с одной жёсткой ссылкой и разумным размером.
#[cfg(test)]
pub(crate) fn read_notify_token(path: &Path) -> Result<CloudKey, CtlError> {
    crate::cloud_key::read_snapshot_named(path, "[notify.gotify].token_file", "native_notify_token")
}

/// Снимок, который обязан совпасть с метаданными, на которых проверялся доступ
/// нативной учётной записи: иначе между проверкой и чтением файл могли подменить.
pub(crate) fn read_notify_token_expected(
    path: &Path,
    expected: &crate::state::CloudKeyReceipt,
) -> Result<CloudKey, CtlError> {
    crate::cloud_key::read_installed_named(
        path,
        "[notify.gotify].token_file",
        Some(expected),
        "native_notify_token",
    )
    .map(|(_, token)| token)
}

/// Проверяет ключ справочных данных теми же правилами, что и сам хаб при старте:
/// непустая строка не длиннее 512 байт из печатных ASCII-символов. Значение не
/// попадает в ошибку.
pub(crate) fn validate_model_benchmarks_key(key: &CloudKey) -> Result<(), CtlError> {
    let valid = std::str::from_utf8(key.bytes())
        .ok()
        .map(str::trim)
        .is_some_and(|value| {
            !value.is_empty()
                && value.len() <= 512
                && value.bytes().all(|byte| byte.is_ascii_graphic())
        });
    if !valid {
        return Err(invalid(
            "[model_benchmarks].key_file does not hold a valid API key",
        ));
    }
    Ok(())
}

/// Нативная настройка не должна совпадать с областью, которую `prepare`, окно, возврат
/// или очистка создают, меняют либо удаляют: копия или смена прав задела бы сам источник.
/// Проверяются и лексический путь, и канонический, если область уже существует.
pub(crate) fn refuse_installer_alias(
    layout: &Layout,
    path: &Path,
    attachments: &Path,
    geoip: &Path,
    setting: &str,
    value: &str,
) -> Result<(), CtlError> {
    let mut roots = vec![
        layout.pg_data(),
        layout.hub_data(),
        layout.backups(),
        layout.ops_dir(),
        layout.staging(),
        layout.caddy_data(),
        layout.root.join("opt/canterlot"),
        layout.hub_etc(),
        layout.ca_dir(),
        layout.manifest_dir(),
        layout.compose_dir(),
        layout.cloud_key_dir(),
        layout.model_benchmarks_key_dir(),
        layout.install_toml(),
        layout
            .root
            .join("etc/systemd/system/canterlot-hub.service.d"),
        attachments.to_path_buf(),
    ];
    if let Some(dir) = geoip.parent() {
        roots.push(dir.to_path_buf());
    }
    let canonical_path = std::fs::canonicalize(path).ok();
    for root in roots {
        let lexical = path.starts_with(&root);
        let canonical = canonical_path.as_ref().is_some_and(|source| {
            std::fs::canonicalize(&root).is_ok_and(|root| source.starts_with(root))
        });
        if lexical || canonical {
            return Err(unsupported(format!(
                "{setting} = {value} lies in installer-managed {}; adopt does not use a file it will create, rewrite or remove",
                root.display()
            )));
        }
    }
    Ok(())
}

fn path_key_string(doc: &toml::Table, key: &str) -> Result<String, CtlError> {
    match doc.get(key) {
        Some(toml::Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(invalid(format!("{key} is not a string"))),
        None => Err(invalid(format!("{key} is missing"))),
    }
}

/// Точка gRPC из адреса прослушивания: публикуется тот же порт, а имя берётся из
/// `--grpc-endpoint`, когда адрес слушает всё или когда нужен другой SAN.
fn endpoint_from_listen(
    listen: &str,
    listen_ip: std::net::IpAddr,
    port: u16,
    endpoint_override: Option<&str>,
) -> Result<Endpoint, CtlError> {
    if let Some(text) = endpoint_override {
        let endpoint = parse_endpoint(text, "--grpc-endpoint")?;
        if endpoint.port != port {
            return Err(unsupported(format!(
                "--grpc-endpoint {text} names port {}, but grpc_listen uses {port}; adopt publishes the listen port",
                endpoint.port
            )));
        }
        return Ok(endpoint);
    }
    if listen_ip.is_unspecified() {
        return Err(unsupported(format!(
            "grpc_listen = {listen} binds every address; pass --grpc-endpoint host:port"
        )));
    }
    Ok(Endpoint {
        text: listen.to_owned(),
        port,
    })
}

/// Итог записи нового `hub.toml` для контейнера: нативная конфигурация с путями раскладки.
/// Всё, что перенос не меняет, сохраняется как есть.
pub fn render_hub_toml(native: &NativeInstall, v: &Version) -> String {
    render_hub_toml_with(native, v, true)
}

/// Конфигурация одноразового `hub-init`: без ключа справочных данных. Сам ключ
/// смонтирован только службе `hub`, а `init` не должен искать отсутствующий файл.
pub fn render_hub_init_toml(native: &NativeInstall, v: &Version) -> String {
    render_hub_toml_with(native, v, false)
}

fn render_hub_toml_with(
    native: &NativeInstall,
    v: &Version,
    include_model_benchmarks: bool,
) -> String {
    let mut doc = native.doc.clone();
    if !include_model_benchmarks {
        doc.remove("model_benchmarks");
    }
    fn set_str(doc: &mut toml::Table, key: &str, value: &str) {
        doc.insert(key.into(), toml::Value::String(value.into()));
    }
    set_str(&mut doc, "database_url_file", "/etc/canterlot/hub/db.url");
    set_str(&mut doc, "grpc_listen", "0.0.0.0:7443");
    set_str(&mut doc, "tls_cert", "/etc/canterlot/hub/tls/hub.crt");
    set_str(&mut doc, "tls_key", "/etc/canterlot/hub/tls/hub.key");
    // Без сертификата УЦ на хосте ключ не задаётся вовсе: путь на отсутствующий файл
    // не дал бы хабу запуститься (enroll читает tls_ca при старте).
    if native.tls.ca_cert.is_some() {
        set_str(&mut doc, "tls_ca", "/etc/canterlot/hub/tls/ca.crt");
    } else {
        doc.remove("tls_ca");
    }
    set_str(
        &mut doc,
        "manifest",
        "/etc/canterlot/manifest/installation.toml",
    );

    let http = doc
        .entry("http")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let toml::Value::Table(http) = http {
        http.insert("listen".into(), toml::Value::String("0.0.0.0:8080".into()));
        http.insert(
            "trusted_proxies".into(),
            toml::Value::Array(vec![toml::Value::String(
                crate::render::COMPOSE_SUBNET.into(),
            )]),
        );
        http.insert(
            "proxy_secret_file".into(),
            toml::Value::String("/etc/canterlot/hub/proxy.secret".into()),
        );
    }
    // Каталоги данных остаются нативными: compose монтирует их по тем же путям.
    if let Some(toml::Value::Table(attachments)) = doc.get_mut("attachments") {
        attachments.insert(
            "blob_dir".into(),
            toml::Value::String(native.attachments.display().to_string()),
        );
    }
    if let Some(toml::Value::Table(auth)) = doc.get_mut("auth") {
        if auth.get("origin").is_none() {
            auth.insert("origin".into(), toml::Value::String(native.origin.clone()));
        }
        if let Some(toml::Value::Table(geoip)) = auth.get_mut("geoip") {
            geoip.insert(
                "path".into(),
                toml::Value::String(native.geoip.display().to_string()),
            );
        }
    }
    if let Some(toml::Value::Table(notify)) = doc.get_mut("notify")
        && let Some(toml::Value::Table(gotify)) = notify.get_mut("gotify")
        && native.notify_token.is_some()
    {
        // Копия лежит в каталоге конфигурации хаба, который смонтирован только ему и
        // только на чтение; нативный путь в контейнере мог бы не существовать.
        gotify.insert(
            "token_file".into(),
            toml::Value::String(crate::render::HUB_NOTIFY_TOKEN.into()),
        );
    }
    // Ключ облачных раннеров лежит в личном каталоге установщика и монтируется только
    // хабу: нативный путь в контейнере не существует, а публиковать его каталог нельзя.
    if native.cloud_key.is_some()
        && let Some(toml::Value::Table(runners)) = doc.get_mut("runners")
        && let Some(toml::Value::Table(cloud)) = runners.get_mut("cloud")
    {
        cloud.insert(
            "key_file".into(),
            toml::Value::String(crate::render::HUB_CLOUD_KEY.into()),
        );
    }
    // Копия ключа справочных данных лежит в отдельном каталоге установщика и
    // монтируется файлом только службе `hub`. Остальные настройки таблицы
    // (`refresh_hours`, `url`) сохраняются как есть.
    if include_model_benchmarks && native.model_benchmarks_key.is_some() {
        let benchmarks = doc
            .entry("model_benchmarks")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(benchmarks) = benchmarks {
            benchmarks.insert(
                "key_file".into(),
                toml::Value::String(crate::render::HUB_MODEL_BENCHMARKS_KEY.into()),
            );
        }
    }
    // Диктовка включается, только если каталог сокета есть на хосте: путь на
    // отсутствующий каталог дал бы хабу недоступный сокет без всякого предупреждения.
    let speech = native
        .speech_socket
        .as_ref()
        .filter(|socket| socket.parent().is_some_and(Path::is_dir));
    if v.key() > crate::render::LAST_HUB_WITHOUT_DICTATION {
        // Таблица пишется всегда: без неё хаб включает диктовку по умолчанию, хотя
        // сокета в контейнере нет.
        let dictation = doc
            .entry("dictation")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(dictation) = dictation {
            match speech {
                Some(socket) => {
                    dictation.insert("enabled".into(), toml::Value::Boolean(true));
                    dictation.insert(
                        "socket".into(),
                        toml::Value::String(socket.display().to_string()),
                    );
                }
                None => {
                    dictation.insert("enabled".into(), toml::Value::Boolean(false));
                    dictation.remove("socket");
                }
            }
        }
    } else {
        doc.remove("dictation");
    }
    if v.key() > crate::render::LAST_HUB_WITHOUT_DEPLOYMENT {
        let deployment = doc
            .entry("deployment")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let toml::Value::Table(deployment) = deployment {
            deployment.insert("kind".into(), toml::Value::String("installer".into()));
        }
    }
    let mut out = String::from(
        "# Generated by canterlot adopt from the native /etc/canterlot/hub.toml; rewritten on every update.\n",
    );
    out.push_str(&toml::to_string_pretty(&doc).unwrap_or_default());
    out
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn layout(root: &Path) -> Layout {
        Layout::new(root.to_path_buf(), None)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn native(root: &Path) -> PathBuf {
        let dir = root.join("etc/canterlot");
        write(
            &dir.join("db.url"),
            "postgres://canterlot:s3cr%40t@127.0.0.1:5432/canterlot\n",
        );
        write(&dir.join("proxy.secret"), "proxy-secret-bytes");
        write(&dir.join("hub.toml"), NATIVE);
        let ca = crate::tls::new_ca().unwrap();
        crate::tls::save_ca(&layout(root), &ca).unwrap();
        let (cert, key) = crate::tls::issue_hub_cert(
            &ca,
            &crate::tls::hub_names(&["hub.example.internal".into()]),
        )
        .unwrap();
        write(&dir.join("tls/hub.crt"), &cert);
        write(&dir.join("tls/hub.key"), &key);
        write(&dir.join("tls/ca.crt"), &ca.cert_pem);
        write(
            &dir.join("manifest/installation.toml"),
            "installation_id = \"00000000-0000-7000-8000-000000000001\"\nrestore_generation = \"00000000-0000-7000-8000-000000000002\"\nrestore_in_progress = false\n",
        );
        fs::create_dir_all(dir.join("attachments")).unwrap();
        write(&dir.join("geoip/dbip-city-lite.mmdb"), "geo");
        write(&dir.join("gotify.token"), "token");
        dir.join("hub.toml")
    }

    const NATIVE: &str = r#"database_url_file = "db.url"
grpc_listen = "192.0.2.10:7443"
tls_cert = "tls/hub.crt"
tls_key = "tls/hub.key"
tls_ca = "tls/ca.crt"
manifest = "manifest/installation.toml"

[timers]
handshake = "10s"

[http]
listen = "192.0.2.10:8080"
trusted_proxies = ["192.0.2.20/32"]
owner_login = "owner"
allowed_origins = ["https://chat.example.com"]
proxy_secret_file = "proxy.secret"

[http.ws]
max_subscriptions = 16

[auth]
rp_id = "chat.example.com"

[auth.geoip]
path = "geoip/dbip-city-lite.mmdb"

[attachments]
blob_dir = "attachments"

[notify.gotify]
url = "https://gotify.example.com"
token_file = "gotify.token"

[dictation]
enabled = true
socket = "/run/canterlot-speech/speech.sock"

[enroll]
grpc_endpoint = "hub.example.internal:7443"

[limits]
weekly_reserve_pct = 95
"#;

    #[test]
    fn reads_every_native_setting_and_resolves_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let got = read(&layout(root)).unwrap();
        assert_eq!(got.db.database, "canterlot");
        assert_eq!(got.db.source_password(), Some("s3cr@t"));
        assert_eq!(got.db.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(
            got.db.compose_url("s3cr@t").unwrap(),
            "postgres://canterlot:s3cr%40t@postgres:5432/canterlot"
        );
        assert_eq!(got.origin, "https://chat.example.com");
        assert_eq!(got.rp_id.as_deref(), Some("chat.example.com"));
        assert_eq!(got.grpc.text, "hub.example.internal:7443");
        assert_eq!(got.grpc.port, 7443);
        assert_eq!(got.grpc_listen_port, 7443);
        assert_eq!(
            got.front_ip,
            "192.0.2.20".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(got.owner_login, "owner");
        assert_eq!(got.attachments, root.join("etc/canterlot/attachments"));
        assert_eq!(
            got.geoip,
            root.join("etc/canterlot/geoip/dbip-city-lite.mmdb")
        );
        assert_eq!(
            got.notify_token.as_deref(),
            Some(root.join("etc/canterlot/gotify.token").as_path())
        );
        assert_eq!(
            got.speech_socket.as_deref(),
            Some(Path::new("/run/canterlot-speech/speech.sock"))
        );
        assert!(got.tls.ca_key.is_some());
        assert!(got.hub_names.iter().any(|n| n == "hub.example.internal"));

        // То, что перенос не меняет, остаётся в новом файле; пути — раскладки.
        let doc = render_hub_toml(&got, &Version::parse("2.0.0").unwrap());
        let doc: toml::Table = toml::from_str(&doc).unwrap();
        assert_eq!(doc["limits"]["weekly_reserve_pct"].as_integer(), Some(95));
        assert_eq!(
            doc["http"]["ws"]["max_subscriptions"].as_integer(),
            Some(16)
        );
        assert_eq!(doc["timers"]["handshake"].as_str(), Some("10s"));
        assert_eq!(doc["grpc_listen"].as_str(), Some("0.0.0.0:7443"));
        assert_eq!(
            doc["attachments"]["blob_dir"].as_str(),
            Some(got.attachments.to_string_lossy().as_ref())
        );
        assert_eq!(doc["deployment"]["kind"].as_str(), Some("installer"));
        // Сокета `/run/canterlot-speech` в тестовой машине нет: диктовка выключается,
        // путь на отсутствующий сокет в конфиг не попадает.
        assert_eq!(doc["dictation"]["enabled"].as_bool(), Some(false));
        assert!(doc["dictation"].get("socket").is_none());
    }

    #[test]
    fn unknown_top_level_settings_are_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config).unwrap()
            + "\n[telemetry]\nendpoint = \"https://collector.example.com\"\n";
        fs::write(&config, text).unwrap();
        match read(&layout(root)) {
            Err(CtlError::NativeConfigUnsupported(text)) => {
                assert!(text.contains("[telemetry]"), "{text}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn refuses_settings_the_move_cannot_carry() {
        let cases: &[(&str, &str)] = &[
            (
                "trusted_proxies = [\"192.0.2.20/32\", \"192.0.2.21/32\"]",
                "trusted_proxies has 2",
            ),
            (
                "trusted_proxies = [\"192.0.2.0/24\"]",
                "not a single address",
            ),
        ];
        for (line, needle) in cases {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let config = native(root);
            let text = fs::read_to_string(&config)
                .unwrap()
                .replace("trusted_proxies = [\"192.0.2.20/32\"]", line);
            fs::write(&config, text).unwrap();
            let err = read(&layout(root)).unwrap_err();
            assert!(err.to_string().contains(needle), "{line}: {err}");
        }
    }

    #[test]
    fn restore_in_progress_refuses_before_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        write(
            &root.join("etc/canterlot/manifest/installation.toml"),
            "installation_id = \"x\"\nrestore_in_progress = true\n",
        );
        assert!(matches!(
            read(&layout(root)),
            Err(CtlError::RestoreInProgress)
        ));
    }

    #[test]
    fn manifest_inside_a_restore_path_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let backup = root.join("var/lib/canterlot/backups/installation.toml");
        write(&backup, "installation_id = \"x\"\n");
        let config = root.join("etc/canterlot/hub.toml");
        let text = fs::read_to_string(&config).unwrap().replace(
            "manifest = \"manifest/installation.toml\"",
            &format!("manifest = \"{}\"", backup.display()),
        );
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("restore path"), "{err}");
    }

    #[test]
    fn wildcard_listen_needs_an_explicit_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config)
            .unwrap()
            .replace(
                "grpc_listen = \"192.0.2.10:7443\"",
                "grpc_listen = \"0.0.0.0:7443\"",
            )
            .replace("grpc_endpoint = \"hub.example.internal:7443\"", "");
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("--grpc-endpoint"), "{err}");
        // Явная точка называется флагом и несёт тот же порт прослушивания.
        let got = read_with(&layout(root), Some("hub.example.internal:7443")).unwrap();
        assert_eq!(got.grpc.text, "hub.example.internal:7443");
        assert_eq!(got.grpc.port, 7443);
    }

    #[test]
    fn endpoint_port_must_match_the_listen_port() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config).unwrap().replace(
            "grpc_endpoint = \"hub.example.internal:7443\"",
            "grpc_endpoint = \"hub.example.internal:7444\"",
        );
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("7444"), "{err}");
        assert!(err.to_string().contains("grpc_listen"), "{err}");
    }

    #[test]
    fn non_default_database_port_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        fs::write(
            root.join("etc/canterlot/db.url"),
            "postgres://canterlot:pw@127.0.0.1:5433/canterlot",
        )
        .unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("port is not 5432"), "{err}");
    }

    #[test]
    fn debug_redacts_the_database_password() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let got = read(&layout(root)).unwrap();
        let text = format!("{:?}", got.db);
        assert!(!text.contains("s3cr@t"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }

    #[test]
    fn a_relative_cloud_key_file_is_carried_into_the_installer_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        write(
            &root.join("etc/canterlot/cloud.key"),
            "{\"synthetic\":\"cloud-key-bytes\"}",
        );
        let text = fs::read_to_string(&config).unwrap()
            + "\n[runners.cloud]\nprovider = \"yandex\"\nkey_file = \"cloud.key\"\nfolder_id = \"synthetic-folder\"\n";
        fs::write(&config, text).unwrap();

        let got = read(&layout(root)).unwrap();
        let doc: toml::Table =
            toml::from_str(&render_hub_toml(&got, &Version::parse("2.0.0").unwrap())).unwrap();
        assert_eq!(
            doc["runners"]["cloud"]["key_file"].as_str(),
            Some("/etc/canterlot/cloud/key.json")
        );
        assert_eq!(
            doc["runners"]["cloud"]["folder_id"].as_str(),
            Some("synthetic-folder")
        );
    }

    #[test]
    fn an_absolute_cloud_key_file_keeps_its_source_but_renders_the_installer_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let source = root.join("synthetic-keys/cloud-key.json");
        write(&source, "{\"synthetic\":\"absolute\"}");
        let text = fs::read_to_string(&config).unwrap()
            + &format!(
                "\n[runners.cloud]\nprovider = \"yandex\"\nkey_file = \"{}\"\n",
                source.display()
            );
        fs::write(&config, text).unwrap();

        let got = read(&layout(root)).unwrap();
        assert_eq!(
            got.cloud_key.as_ref().map(|k| k.path()),
            Some(source.as_path())
        );
        let doc: toml::Table =
            toml::from_str(&render_hub_toml(&got, &Version::parse("2.0.0").unwrap())).unwrap();
        assert_eq!(
            doc["runners"]["cloud"]["key_file"].as_str(),
            Some("/etc/canterlot/cloud/key.json")
        );
        // Нативный абсолютный путь в контейнере не существует: он не остаётся в файле.
        assert!(
            !doc["runners"]["cloud"]["key_file"]
                .as_str()
                .unwrap()
                .contains(&source.display().to_string())
        );
    }

    #[test]
    fn a_cloud_key_symlink_is_refused_without_reading_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let target = root.join("synthetic-target.json");
        write(&target, "{\"synthetic\":\"must-not-be-copied\"}");
        std::os::unix::fs::symlink(&target, root.join("etc/canterlot/cloud.key")).unwrap();
        let text =
            fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
        fs::write(&config, text).unwrap();

        let err = read(&layout(root)).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("[runners.cloud].key_file"), "{text}");
        assert!(text.contains("symbolic link"), "{text}");
        assert!(!text.contains("must-not-be-copied"), "{text}");
    }

    #[test]
    fn a_cloud_key_that_is_not_a_regular_file_is_refused_by_name() {
        for (name, make) in [("a directory", 0), ("a fifo", 1)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let config = native(root);
            let path = root.join("etc/canterlot/cloud.key");
            if make == 0 {
                fs::create_dir(&path).unwrap();
            } else {
                let fifo = std::process::Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap();
                assert!(fifo.success());
            }
            let text = fs::read_to_string(&config).unwrap()
                + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
            fs::write(&config, text).unwrap();
            let err = read(&layout(root)).unwrap_err();
            let text = err.to_string();
            assert!(text.contains("[runners.cloud].key_file"), "{name}: {text}");
            assert!(text.contains("not a regular file"), "{name}: {text}");
        }
    }

    #[test]
    fn a_cloud_key_inside_an_installer_managed_area_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let cases = [
            root.join("etc/canterlot/cloud-key/key.json"),
            root.join("etc/canterlot/hub/foreign.key"),
            root.join("etc/canterlot/attachments/foreign.key"),
            root.join("var/lib/canterlot/backups/foreign.key"),
        ];
        let original = fs::read_to_string(&config).unwrap();
        for source in cases {
            write(&source, "{\"synthetic\":\"managed\"}");
            let text = original.clone()
                + &format!("\n[runners.cloud]\nkey_file = \"{}\"\n", source.display());
            fs::write(&config, text).unwrap();
            let err = read(&layout(root)).unwrap_err();
            assert!(
                err.to_string().contains("installer-managed"),
                "{}: {err}",
                source.display()
            );
            fs::remove_file(&source).unwrap();
        }
    }

    #[test]
    fn a_symlink_in_the_cloud_key_path_is_refused_before_it_is_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let target = root.join("var/lib/canterlot/cloud/key.json");
        write(&target, "{\"synthetic\":\"aliased\"}");
        std::os::unix::fs::symlink(
            root.join("var/lib/canterlot"),
            root.join("etc/canterlot/key-alias"),
        )
        .unwrap();
        let text = fs::read_to_string(&config).unwrap()
            + "\n[runners.cloud]\nkey_file = \"key-alias/cloud/key.json\"\n";
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("symbolic link"), "{text}");
        assert!(!text.contains("aliased"), "{text}");
    }

    #[test]
    fn a_hard_linked_cloud_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let source = root.join("etc/canterlot/cloud.key");
        let alias = root.join("etc/canterlot/cloud.alias");
        write(&source, "{\"synthetic\":\"hardlink\"}");
        fs::hard_link(&source, &alias).unwrap();
        let text =
            fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("multiple hard links"), "{err}");
    }

    #[test]
    fn cloud_key_debug_never_prints_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        write(
            &root.join("etc/canterlot/cloud.key"),
            "{\"synthetic\":\"debug-secret\"}",
        );
        let text =
            fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
        fs::write(&config, text).unwrap();
        let got = read(&layout(root)).unwrap();
        let text = format!("{:?}", got.cloud_key.as_ref().unwrap());
        assert!(!text.contains("debug-secret"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        let whole = format!("{got:?}");
        assert!(!whole.contains("debug-secret"), "{whole}");
    }

    #[test]
    fn a_notify_token_that_is_not_a_regular_file_is_refused_by_name() {
        for (name, make) in [("a directory", 0), ("a fifo", 1)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            native(root);
            let path = root.join("etc/canterlot/gotify.token");
            fs::remove_file(&path).unwrap();
            if make == 0 {
                fs::create_dir(&path).unwrap();
            } else {
                let fifo = std::process::Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap();
                assert!(fifo.success());
            }
            let err = read(&layout(root)).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("[notify.gotify].token_file"),
                "{name}: {text}"
            );
            assert!(text.contains("not a regular file"), "{name}: {text}");
        }
    }

    #[test]
    fn a_notify_token_symlink_is_refused_without_reading_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let target = root.join("synthetic-notify-target");
        write(&target, "synthetic-target-token");
        let path = root.join("etc/canterlot/gotify.token");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let err = read(&layout(root)).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("symbolic link"), "{text}");
        assert!(!text.contains("synthetic-target-token"), "{text}");
    }

    #[test]
    fn a_notify_token_changed_after_the_readability_check_is_refused_before_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("etc/canterlot/gotify.token");
        write(&path, "synthetic-checked-token");
        let expected = crate::state::CloudKeyReceipt::of(
            &std::fs::symlink_metadata(&path).unwrap(),
            String::new(),
        );
        std::fs::write(&path, "synthetic-replaced-token").unwrap();
        let err = read_notify_token_expected(&path, &expected).unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being opened"),
            "{err}"
        );
        assert!(
            !err.to_string().contains("synthetic-replaced-token"),
            "{err}"
        );
    }

    #[test]
    fn a_hard_linked_notify_token_is_refused_without_exposing_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = root.join("etc/canterlot/gotify.token");
        write(&source, "synthetic-hardlink-token");
        fs::hard_link(&source, root.join("etc/canterlot/gotify.alias")).unwrap();
        let err = read_notify_token(&source).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("multiple hard links"), "{text}");
        assert!(!text.contains("synthetic-hardlink-token"), "{text}");
    }

    #[test]
    fn notify_token_debug_and_fingerprint_never_print_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let got = read(&layout(root)).unwrap();
        let path = got.notify_token.clone().unwrap();
        write(&path, "synthetic-debug-secret");
        let snapshot = read_notify_token(&path).unwrap();
        let text = format!("{snapshot:?}");
        assert!(!text.contains("synthetic-debug-secret"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        let mut with = got.clone();
        with.notify_token_snapshot = Some(snapshot);
        assert_ne!(got.fingerprint(), with.fingerprint());
        assert_eq!(with.fingerprint(), with.clone().fingerprint());
    }

    #[test]
    fn a_cloud_key_in_the_service_data_parent_is_not_broadly_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let source = root.join("var/lib/canterlot/yandex-key.json");
        write(&source, "{\"synthetic\":\"service-owned\"}");
        let text = fs::read_to_string(&config).unwrap()
            + &format!("\n[runners.cloud]\nkey_file = \"{}\"\n", source.display());
        fs::write(&config, text).unwrap();
        let got = read(&layout(root)).unwrap();
        assert_eq!(
            got.cloud_key.as_ref().map(|k| k.path()),
            Some(source.as_path())
        );
    }

    #[test]
    fn a_missing_cloud_key_is_refused_before_any_window() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config).unwrap()
            + "\n[runners.cloud]\nkey_file = \"missing-cloud.key\"\n";
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(
            err.to_string().contains("native_cloud_key_missing"),
            "{err}"
        );
        assert!(
            err.to_string().contains("missing-cloud.key"),
            "the setting is named: {err}"
        );
    }

    #[test]
    fn fingerprint_covers_the_cloud_key_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let key = root.join("etc/canterlot/cloud.key");
        write(&key, "{\"synthetic\":\"one\"}");
        let text =
            fs::read_to_string(&config).unwrap() + "\n[runners.cloud]\nkey_file = \"cloud.key\"\n";
        fs::write(&config, text).unwrap();

        let first = read(&layout(root)).unwrap().fingerprint();
        write(&key, "{\"synthetic\":\"two\"}");
        let second = read(&layout(root)).unwrap().fingerprint();
        assert_ne!(first, second);
    }

    #[test]
    fn a_started_file_is_still_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config).unwrap()
            + "\n[deployment]\nstarted_file = \"started-at\"\n";
        fs::write(&config, text).unwrap();
        let err = read(&layout(root)).unwrap_err();
        assert!(
            err.to_string().contains("[deployment].started_file"),
            "{err}"
        );
    }

    #[test]
    fn mount_characters_and_substitutions_are_refused() {
        for (value, needle) in [
            ("att$achments", "compose mount"),
            ("att #achments", "compose mount"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let config = native(root);
            let text = fs::read_to_string(&config).unwrap().replace(
                "blob_dir = \"attachments\"",
                &format!("blob_dir = \"{value}\""),
            );
            fs::write(&config, text).unwrap();
            let err = read(&layout(root)).unwrap_err();
            assert!(err.to_string().contains(needle), "{value}: {err}");
        }
    }

    #[test]
    fn fingerprint_covers_the_content_of_copied_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let first = read(&layout(root)).unwrap().fingerprint();
        fs::write(root.join("etc/canterlot/proxy.secret"), "rotated").unwrap();
        let second = read(&layout(root)).unwrap().fingerprint();
        assert_ne!(first, second);
    }

    #[test]
    fn fingerprint_covers_the_copied_ca_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let first = read(&layout(root)).unwrap();
        let key = first.tls.ca_key.clone().expect("the fixture has a CA key");
        let before = first.fingerprint();
        fs::write(&key, "another key").unwrap();
        let after = read(&layout(root)).unwrap().fingerprint();
        assert_ne!(before, after);
    }

    #[test]
    fn fingerprint_changes_with_the_source_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let first = read(&layout(root)).unwrap();
        let config = root.join("etc/canterlot/hub.toml");
        let text = fs::read_to_string(&config)
            .unwrap()
            .replace("owner_login = \"owner\"", "owner_login = \"admin\"");
        fs::write(&config, text).unwrap();
        let second = read(&layout(root)).unwrap();
        eprintln!(
            "proxy path {:?} content {:?}",
            second.proxy_secret,
            fs::read(&second.proxy_secret)
        );
        assert_ne!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.fingerprint(), first.clone().fingerprint());
    }

    #[test]
    fn render_is_deterministic_and_keeps_secret_out_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let native = read(&layout(root)).unwrap();
        let v = Version::parse("2.0.0").unwrap();
        let one = render_hub_toml(&native, &v);
        let two = render_hub_toml(&native, &v);
        assert_eq!(one, two);
        assert!(!one.contains("s3cr@t"), "{one}");
        // Файл разбирается как hub.toml целевого хаба.
        let _: toml::Table = toml::from_str(&one).unwrap();
    }

    #[test]
    fn a_hub_without_tls_ca_does_not_point_at_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config)
            .unwrap()
            .replace("tls_ca = \"tls/ca.crt\"\n", "");
        fs::write(&config, text).unwrap();
        fs::remove_file(root.join("etc/canterlot/tls/ca.crt")).unwrap();
        let got = read(&layout(root)).unwrap();
        assert!(got.tls.ca_cert.is_none());
        let doc: toml::Table =
            toml::from_str(&render_hub_toml(&got, &Version::parse("2.0.0").unwrap())).unwrap();
        // Путь на отсутствующий файл не дал бы хабу запуститься.
        assert!(!doc.contains_key("tls_ca"), "{doc:?}");
    }

    #[test]
    fn database_url_must_be_the_local_canterlot_database() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for (url, needle) in [
            (
                "postgres://canterlot:pw@db.example.internal:5432/canterlot",
                "host is not the local cluster",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/other",
                "database is not canterlot",
            ),
            (
                "postgres://another:pw@127.0.0.1:5432/canterlot",
                "user is not canterlot",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?port=5433",
                "port is not 5432",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?dbname=other",
                "database is not canterlot",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?database=other",
                "query parameter database",
            ),
            (
                "postgres:///?host=db.example.internal&user=canterlot&dbname=canterlot&password=pw",
                "only for a passwordless local source",
            ),
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let err = read(&layout(root)).unwrap_err();
            assert!(err.to_string().contains(needle), "{url}: {err}");
        }
    }

    #[test]
    fn database_url_diagnostics_do_not_echo_values() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for (url, secret) in [
            (
                "postgres://canterlot:pw@secret-host.example.invalid/canterlot",
                "secret-host",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/secret-db",
                "secret-db",
            ),
            (
                "postgres://secret-user:pw@127.0.0.1:5432/canterlot",
                "secret-user",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?port=5999",
                "5999",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?dbname=secret-db",
                "secret-db",
            ),
            (
                "postgres://canterlot:pw@127.0.0.1:5432/canterlot?user=secret-user",
                "secret-user",
            ),
            (
                "postgres:///?host=secret-host&user=canterlot&dbname=canterlot&password=pw",
                "secret-host",
            ),
            (
                "secretscheme://canterlot:pw@127.0.0.1/canterlot",
                "secretscheme",
            ),
            ("postgres://canterlot:supersecret@/canterlot", "supersecret"),
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let err = read(&layout(root)).unwrap_err().to_string();
            assert!(!err.contains(secret), "{url}: {err}");
        }
    }

    #[test]
    fn a_local_database_url_without_a_password_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for url in [
            "postgresql:///canterlot?user=canterlot\n",
            "postgres:///?host=/var/run/postgresql&user=canterlot&dbname=canterlot\n",
            "postgres://canterlot@localhost:5432/canterlot\n",
            "postgres://canterlot@127.0.0.1/canterlot\n",
            "postgres://canterlot:@localhost/canterlot\n",
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let got = read(&layout(root)).unwrap();
            assert_eq!(got.db.source_password(), None, "{url}");
            assert_eq!(got.db.database, "canterlot", "{url}");
            assert_eq!(
                got.db
                    .compose_url("generated-destination-password")
                    .unwrap(),
                "postgres://canterlot:generated-destination-password@postgres:5432/canterlot",
                "{url}"
            );
        }
    }

    #[test]
    fn a_passwordless_source_keeps_its_host_for_the_source_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        fs::write(
            root.join("etc/canterlot/db.url"),
            "postgres://canterlot@[::1]:5432/canterlot",
        )
        .unwrap();
        let got = read(&layout(root)).unwrap();
        assert_eq!(got.db.host.as_deref(), Some("::1"));
        assert_eq!(
            got.db.source_psql_args(),
            [
                "-U",
                "canterlot",
                "-d",
                "canterlot",
                "-p",
                "5432",
                "-h",
                "::1"
            ]
            .map(str::to_owned)
        );

        // SQLx понимает каталог сокета в query, а не только TCP-хост.
        fs::write(
            root.join("etc/canterlot/db.url"),
            "postgres:///?host=/var/run/postgresql&user=canterlot&dbname=canterlot",
        )
        .unwrap();
        let got = read(&layout(root)).unwrap();
        assert_eq!(got.db.host.as_deref(), Some("/var/run/postgresql"));
        assert_eq!(
            got.db.source_psql_args(),
            [
                "-U",
                "canterlot",
                "-d",
                "canterlot",
                "-p",
                "5432",
                "-h",
                "/var/run/postgresql"
            ]
            .map(str::to_owned)
        );
    }

    #[test]
    fn the_documented_passwordless_local_url_with_a_socket_override_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for url in [
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql\n",
            "postgres://canterlot@127.0.0.1:5432/canterlot?host=/run/postgresql\n",
            "postgres://canterlot@[::1]/canterlot?host=/var/run/postgresql\n",
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let got = read(&layout(root)).unwrap();
            assert_eq!(got.db.source_password(), None, "{url}");
            let socket = if url.contains("?host=/run/postgresql") {
                "/run/postgresql"
            } else {
                "/var/run/postgresql"
            };
            assert_eq!(got.db.host.as_deref(), Some(socket), "{url}");
            assert_eq!(
                got.db.source_psql_args(),
                [
                    "-U",
                    "canterlot",
                    "-d",
                    "canterlot",
                    "-p",
                    "5432",
                    "-h",
                    socket
                ]
                .map(str::to_owned),
                "{url}"
            );
        }
    }

    #[test]
    fn a_query_password_is_still_a_password_bearing_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        fs::write(
            root.join("etc/canterlot/db.url"),
            "postgres://canterlot@localhost/canterlot?password=s3cr%40t",
        )
        .unwrap();
        let got = read(&layout(root)).unwrap();
        assert_eq!(got.db.source_password(), Some("s3cr@t"));
    }

    #[test]
    fn a_password_bearing_source_cannot_select_a_query_socket_or_host() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for url in [
            "postgres:///?host=/var/run/postgresql&user=canterlot&dbname=canterlot&password=pw",
            "postgres:///?hostaddr=127.0.0.1&user=canterlot&dbname=canterlot&password=pw",
            "postgres://canterlot:pw@localhost/canterlot?host=/var/run/postgresql",
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&password=pw",
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let err = read(&layout(root)).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("only for a passwordless local source"),
                "{url}: {text}"
            );
            assert!(
                !text.contains("/var/run/postgresql"),
                "value leaked: {text}"
            );
            assert!(!text.contains("127.0.0.1"), "value leaked: {text}");
        }
    }

    #[test]
    fn mixed_or_repeated_endpoint_selectors_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for url in [
            "postgres:///?host=/var/run/postgresql&hostaddr=127.0.0.1&user=canterlot&dbname=canterlot",
            "postgres:///?host=/var/run/postgresql&host=/tmp&user=canterlot&dbname=canterlot",
            "postgres://canterlot@localhost/canterlot?hostaddr=127.0.0.1",
            "postgres://canterlot@localhost/canterlot?host=/tmp",
            "postgres://canterlot@localhost/canterlot?host=relative",
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql/",
            "postgres://canterlot@db.example.internal/canterlot?host=/var/run/postgresql",
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&hostaddr=127.0.0.1",
            "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&host=/var/run/postgresql",
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let err = read(&layout(root)).unwrap_err();
            let text = err.to_string();
            assert!(
                text.contains("more than one endpoint selector"),
                "{url}: {text}"
            );
            assert!(
                !text.contains("/var/run/postgresql"),
                "value leaked: {text}"
            );
            assert!(!text.contains("127.0.0.1"), "value leaked: {text}");
        }
    }

    #[test]
    fn the_documented_socket_override_does_not_bypass_source_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        for (url, needle) in [
            (
                "postgres://another@localhost/canterlot?host=/var/run/postgresql",
                "user is not canterlot",
            ),
            (
                "postgres://canterlot@localhost/other?host=/var/run/postgresql",
                "database is not canterlot",
            ),
            (
                "postgres://canterlot@localhost:5433/canterlot?host=/var/run/postgresql",
                "port is not 5432",
            ),
            (
                "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&port=5433",
                "port is not 5432",
            ),
            (
                "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&dbname=other",
                "database is not canterlot",
            ),
            (
                "postgres://canterlot@localhost/canterlot?host=/var/run/postgresql&user=another",
                "user is not canterlot",
            ),
        ] {
            fs::write(root.join("etc/canterlot/db.url"), url).unwrap();
            let err = read(&layout(root)).unwrap_err().to_string();
            assert!(err.contains(needle), "{url}: {err}");
            assert!(!err.contains("/var/run/postgresql"), "value leaked: {err}");
        }
    }

    #[test]
    fn carries_model_benchmarks_key_and_keeps_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        write(
            &root.join("etc/canterlot/bench.key"),
            "synthetic-benchmark-key\n",
        );
        let text = fs::read_to_string(&config).unwrap()
            + r#"
[model_benchmarks]
key_file = "bench.key"
refresh_hours = 7
url = "https://bench.example.com/api"
"#;
        fs::write(&config, text).unwrap();

        let got = read(&layout(root)).unwrap();
        assert_eq!(
            got.model_benchmarks_key.as_deref(),
            Some(root.join("etc/canterlot/bench.key").as_path())
        );
        let rendered = render_hub_toml(&got, &Version::parse("2.0.0").unwrap());
        let doc: toml::Table = toml::from_str(&rendered).unwrap();
        assert_eq!(
            doc["model_benchmarks"]["key_file"].as_str(),
            Some("/etc/canterlot/model-benchmarks/key")
        );
        assert_eq!(
            doc["model_benchmarks"]["refresh_hours"].as_integer(),
            Some(7)
        );
        assert_eq!(
            doc["model_benchmarks"]["url"].as_str(),
            Some("https://bench.example.com/api")
        );
        assert!(
            !rendered.contains("synthetic-benchmark-key"),
            "the key value leaked into hub.toml"
        );
        assert!(
            !rendered.contains(&root.join("etc/canterlot/bench.key").display().to_string()),
            "the native key path leaked into hub.toml"
        );
        let init: toml::Table = toml::from_str(&render_hub_init_toml(
            &got,
            &Version::parse("2.0.0").unwrap(),
        ))
        .unwrap();
        assert!(init.get("model_benchmarks").is_none());
        assert_eq!(init["limits"]["weekly_reserve_pct"].as_integer(), Some(95));
    }

    #[test]
    fn fingerprint_covers_the_model_benchmarks_key_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let key = root.join("etc/canterlot/bench.key");
        write(&key, "synthetic-benchmark-one\n");
        let text = fs::read_to_string(&config).unwrap()
            + "\n[model_benchmarks]\nkey_file = \"bench.key\"\n";
        fs::write(&config, text).unwrap();

        let first = read(&layout(root)).unwrap().fingerprint();
        write(&key, "synthetic-benchmark-two\n");
        let second = read(&layout(root)).unwrap().fingerprint();
        assert_ne!(first, second);
    }

    #[test]
    fn model_benchmarks_without_a_key_file_stay_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        let text = fs::read_to_string(&config).unwrap()
            + r#"
[model_benchmarks]
refresh_hours = 9
url = "https://bench.example.com/api"
"#;
        fs::write(&config, text).unwrap();

        let got = read(&layout(root)).unwrap();
        assert_eq!(got.model_benchmarks_key, None);
        let doc: toml::Table =
            toml::from_str(&render_hub_toml(&got, &Version::parse("2.0.0").unwrap())).unwrap();
        assert!(doc["model_benchmarks"].get("key_file").is_none());
        assert_eq!(
            doc["model_benchmarks"]["refresh_hours"].as_integer(),
            Some(9)
        );
        assert_eq!(
            doc["model_benchmarks"]["url"].as_str(),
            Some("https://bench.example.com/api")
        );
    }

    #[test]
    fn refuses_a_model_benchmarks_key_inside_an_installer_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = native(root);
        write(
            &root.join("etc/canterlot/attachments/bench.key"),
            "synthetic-inside-key\n",
        );
        let text = fs::read_to_string(&config).unwrap()
            + r#"
[model_benchmarks]
key_file = "attachments/bench.key"
"#;
        fs::write(&config, text).unwrap();

        let err = read(&layout(root)).unwrap_err();
        assert!(err.to_string().contains("installer-managed"), "{err}");
        assert_eq!(
            fs::read(root.join("etc/canterlot/attachments/bench.key")).unwrap(),
            b"synthetic-inside-key\n"
        );
    }

    #[test]
    fn fingerprint_distinguishes_a_passwordless_source_from_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        native(root);
        let with_password = read(&layout(root)).unwrap().fingerprint();
        fs::write(
            root.join("etc/canterlot/db.url"),
            "postgresql:///canterlot?user=canterlot\n",
        )
        .unwrap();
        let without = read(&layout(root)).unwrap();
        assert_ne!(with_password, without.fingerprint());
        assert_eq!(without.fingerprint(), without.clone().fingerprint());
    }
}
