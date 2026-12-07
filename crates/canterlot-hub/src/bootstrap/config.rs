use std::{
    collections::BTreeMap,
    fmt,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    time::Duration,
};

use ipnet::IpNet;
use reqwest::Url;

use super::{AioPaths, BootstrapError, PgTools};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    Off,
    Acme,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl fmt::Display for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[derive(Debug, Clone)]
pub struct BootstrapEnv {
    pub origin: Url,
    pub tls: TlsMode,
    pub owner_login: String,
    pub grpc_public: Option<HostPort>,
    pub upstream_subnet: IpNet,
    pub core_subnet: IpNet,
    pub dictation: bool,
    /// Проверять новые выпуски в хабе; `off` — ни одного запроса в GitHub.
    pub release_check: bool,
    /// Адрес источника выпусков вместо GitHub; `None` — обычная установка.
    pub release_base: Option<String>,
    pub speech_socket: PathBuf,
    pub worker_uid: u32,
    pub worker_gid: u32,
    /// Провайдеры в каталоге моделей OpenCode сверх `opencode-go`.
    pub opencode_providers: Vec<String>,
    /// Фильтр моделей OpenCode: провайдер → шаблоны.
    pub opencode_provider_models: BTreeMap<String, Vec<String>>,
    /// Модель, которая идёт первой в каталоге OpenCode.
    pub opencode_default_model: Option<String>,
    /// База без пароля; пароль берётся из `pg-secret`.
    pub database: Url,
    pub database_wait: Duration,
    /// Клиент PostgreSQL для дампа перед миграцией.
    pub pg_tools: PgTools,
}

impl BootstrapEnv {
    pub fn from_env() -> Result<Self, BootstrapError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Пустое значение равно отсутствующему: compose передаёт незаданные переменные пустыми.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, BootstrapError> {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let value = |name: &str, default: &str| get(name).unwrap_or_else(|| default.to_owned());
        let invalid = BootstrapError::Env;

        let origin = parse_origin(&value("CANTERLOT_ORIGIN", "http://localhost:8480"))
            .ok_or(invalid("CANTERLOT_ORIGIN"))?;
        let tls = match value("CANTERLOT_TLS", "off").as_str() {
            "off" => TlsMode::Off,
            "acme" => TlsMode::Acme,
            "internal" => TlsMode::Internal,
            _ => return Err(invalid("CANTERLOT_TLS")),
        };
        let owner_login = value("CANTERLOT_OWNER_LOGIN", "owner");
        if owner_login
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid("CANTERLOT_OWNER_LOGIN"));
        }
        let grpc_public = get("CANTERLOT_GRPC_PUBLIC")
            .map(|value| parse_host_port(&value).ok_or(invalid("CANTERLOT_GRPC_PUBLIC")))
            .transpose()?;
        let subnet = |name: &'static str, default: &str| {
            parse_subnet(&value(name, default)).ok_or(invalid(name))
        };
        let upstream_subnet = subnet("CANTERLOT_UPSTREAM_SUBNET", "172.30.232.0/24")?;
        if caddy_upstream_ip(upstream_subnet).is_none() {
            return Err(invalid("CANTERLOT_UPSTREAM_SUBNET"));
        }
        let core_subnet = subnet("CANTERLOT_CORE_SUBNET", "172.30.233.0/24")?;
        let dictation = match value("CANTERLOT_DICTATION", "on").as_str() {
            "on" => true,
            "off" => false,
            _ => return Err(invalid("CANTERLOT_DICTATION")),
        };
        let release_check = match value("CANTERLOT_RELEASE_CHECK", "on").as_str() {
            "on" => true,
            "off" => false,
            _ => return Err(invalid("CANTERLOT_RELEASE_CHECK")),
        };
        // Источник выпусков для стендов: адрес API вместе с путём, поэтому правило
        // `CANTERLOT_ORIGIN` (только корень) здесь не подходит.
        let release_base = get("CANTERLOT_RELEASE_BASE")
            .map(|value| {
                let url = Url::parse(&value).map_err(|_| invalid("CANTERLOT_RELEASE_BASE"))?;
                let plain = matches!(url.scheme(), "http" | "https") && url.host_str().is_some();
                plain
                    .then_some(value)
                    .ok_or(invalid("CANTERLOT_RELEASE_BASE"))
            })
            .transpose()?;
        // Воркер не работает от root: агенты в режиме bypass получили бы хост через тома.
        let id = |name: &'static str| {
            value(name, "1000")
                .parse::<u32>()
                .ok()
                .filter(|id| *id != 0 && *id != u32::MAX)
                .ok_or(invalid(name))
        };
        let opencode_providers = get("CANTERLOT_OPENCODE_PROVIDERS")
            .map(|value| parse_providers(&value).ok_or(invalid("CANTERLOT_OPENCODE_PROVIDERS")))
            .transpose()?
            .unwrap_or_default();
        // Только они есть в каталоге: фильтр другого провайдера воркер не принимает и не
        // стартует, а выбор модели другого провайдера молча ничего не делает.
        let listed = |provider: &str| {
            provider == OPENCODE_GO || opencode_providers.iter().any(|name| name == provider)
        };
        let opencode_provider_models = get("CANTERLOT_OPENCODE_PROVIDER_MODELS")
            .map(|value| {
                parse_provider_models(&value)
                    .filter(|filters| filters.keys().all(|provider| listed(provider)))
                    .ok_or(invalid("CANTERLOT_OPENCODE_PROVIDER_MODELS"))
            })
            .transpose()?
            .unwrap_or_default();
        let opencode_default_model = get("CANTERLOT_OPENCODE_DEFAULT_MODEL")
            .map(|value| {
                value
                    .split_once('/')
                    .is_some_and(|(provider, model)| listed(provider) && model_text(model))
                    .then(|| value.clone())
                    .ok_or(invalid("CANTERLOT_OPENCODE_DEFAULT_MODEL"))
            })
            .transpose()?;
        Ok(Self {
            origin,
            tls,
            owner_login,
            grpc_public,
            upstream_subnet,
            core_subnet,
            dictation,
            release_check,
            release_base,
            speech_socket: "/run/canterlot-speech/speech.sock".into(),
            worker_uid: id("CANTERLOT_UID")?,
            worker_gid: id("CANTERLOT_GID")?,
            opencode_providers,
            opencode_provider_models,
            opencode_default_model,
            database: Url::parse("postgres://canterlot@postgres/canterlot")
                .map_err(|_| invalid("database"))?,
            database_wait: Duration::from_secs(60),
            pg_tools: PgTools::default(),
        })
    }
}

/// Провайдер, который воркер показывает всегда (`GO_PROVIDER` его каталога).
const OPENCODE_GO: &str = "opencode-go";

/// Идентификатор провайдера: начало идентификатора модели до первой `/`.
fn provider_id(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Идентификатор модели или шаблон: без пробелов, кавычек и разделителей списков.
fn model_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 200
        && value
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '\'' | '\\' | ',' | '='))
}

/// Элементы списка через запятую; пустые (хвостовая запятая) пропускаются.
fn list(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

fn parse_providers(value: &str) -> Option<Vec<String>> {
    let mut providers: Vec<String> = Vec::new();
    for item in list(value) {
        if !provider_id(item) {
            return None;
        }
        if !providers.iter().any(|name| name == item) {
            providers.push(item.to_owned());
        }
    }
    Some(providers)
}

/// `провайдер=шаблон` через запятую, шаблоны одного провайдера складываются. `*` только в
/// начале и в конце шаблона: то же правило у загрузчика конфига воркера.
fn parse_provider_models(value: &str) -> Option<BTreeMap<String, Vec<String>>> {
    let mut filters: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in list(value) {
        let (provider, pattern) = item.split_once('=')?;
        let core = pattern.strip_prefix('*').unwrap_or(pattern);
        let core = core.strip_suffix('*').unwrap_or(core);
        if !provider_id(provider) || !model_text(pattern) || core.contains('*') {
            return None;
        }
        filters
            .entry(provider.to_owned())
            .or_default()
            .push(pattern.to_owned());
    }
    Some(filters)
}

/// Только `scheme://host[:port]`: так же выглядит заголовок `Origin` браузера.
fn parse_origin(value: &str) -> Option<Url> {
    // Разбор URL молча выбрасывает табы и переводы строк, а хаб принимает не всё, что
    // принимает он: сначала то же правило, что у `allowed_origins` хаба.
    if value.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    crate::config::absolute_http_uri(value.strip_suffix('/').unwrap_or(value))?;
    let url = Url::parse(value).ok()?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    plain.then_some(url)
}

fn parse_host_port(value: &str) -> Option<HostPort> {
    if !crate::enroll::valid_endpoint(value) {
        return None;
    }
    let (host, port) = value.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    // Адрес в каноническом виде, как его читают из сертификата: иначе выпуск на каждом
    // запуске.
    let host = host
        .parse::<IpAddr>()
        .map_or_else(|_| host.to_owned(), |ip| ip.to_string());
    Some(HostPort {
        host,
        port: port.parse().ok()?,
    })
}

fn parse_subnet(value: &str) -> Option<IpNet> {
    let IpNet::V4(net) = value.parse().ok()? else {
        return None;
    };
    Some(IpNet::V4(net.trunc()))
}

/// Статический адрес Caddy в сети `upstream`: десятый адрес IPv4-подсети. То же правило
/// держит compose-файл. `None`, если в подсети такого адреса узла нет.
pub fn caddy_upstream_ip(subnet: IpNet) -> Option<IpAddr> {
    let IpNet::V4(net) = subnet else {
        return None;
    };
    (net.prefix_len() <= 28)
        .then(|| Ipv4Addr::from(u32::from(net.network()).wrapping_add(10)).into())
}

/// `hub.toml` целиком: файл пересоздаётся при каждом запуске, руками его не правят.
pub fn render_hub_toml(env: &BootstrapEnv, paths: &AioPaths) -> String {
    let text = |value: &str| toml::Value::String(value.to_owned()).to_string();
    let path = |value: PathBuf| text(&value.to_string_lossy());
    let caddy = caddy_upstream_ip(env.upstream_subnet).expect("validated subnet");
    let grpc_public = env
        .grpc_public
        .as_ref()
        .map_or_else(|| "hub:7443".to_owned(), ToString::to_string);
    // Стенд подменяет GitHub локальным сервером выпусков; у обычной установки строки нет.
    let release_base = env
        .release_base
        .as_ref()
        .map(|value| format!("base = {}\n", text(value)))
        .unwrap_or_default();
    format!(
        "# Файл пересоздаётся при каждом запуске `canterlot-hub bootstrap`: правки руками\n\
         # пропадут. Настройки задаются переменными в `.env`.\n\
         database_url_file = {database_url}\n\
         grpc_listen = \"0.0.0.0:7443\"\n\
         tls_cert = {cert}\n\
         tls_key = {key}\n\
         tls_ca = {ca}\n\
         manifest = {manifest}\n\
         \n\
         [http]\n\
         listen = \"0.0.0.0:8080\"\n\
         trusted_proxies = [{proxy}]\n\
         owner_login = {owner}\n\
         allowed_origins = [{origin}]\n\
         proxy_secret_file = {secret}\n\
         \n\
         [attachments]\n\
         blob_dir = {blobs}\n\
         \n\
         [auth.geoip]\n\
         path = {geoip}\n\
         \n\
         [dictation]\n\
         enabled = {dictation}\n\
         socket = {socket}\n\
         \n\
         [updates]\n\
         check = {release_check}\n\
         {release_base}\
         \n\
         [enroll]\n\
         grpc_endpoint = {endpoint}\n\
         \n\
         [deployment]\n\
         kind = \"compose\"\n\
         started_file = {started}\n",
        database_url = path(paths.database_url_file()),
        cert = path(paths.tls_dir().join("hub.crt")),
        key = path(paths.tls_dir().join("hub.key")),
        ca = path(paths.tls_dir().join("ca.crt")),
        manifest = path(paths.manifest()),
        proxy = text(&format!("{caddy}/32")),
        owner = text(&env.owner_login),
        origin = text(&env.origin.origin().ascii_serialization()),
        secret = path(paths.proxy_secret_file()),
        blobs = path(paths.data.join("attachments")),
        geoip = path(paths.data.join("geoip/dbip-city-lite.mmdb")),
        dictation = env.dictation,
        release_check = env.release_check,
        release_base = release_base,
        socket = path(env.speech_socket.clone()),
        endpoint = text(&grpc_public),
        started = path(paths.started_marker()),
    )
}
