//! Публичный статус провайдеров: хаб сам читает страницы statuspage (Claude, OpenAI) и
//! ленту статуса OpenCode и сводит нужные компоненты к одному уровню для полосы лимитов
//! и маршрута.
//! Статус только советует: ничего не запрещает и в запрос не кладёт данных владельца.

use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};
use tokio::sync::watch;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    config::{ProviderStatusConfig, StatusFormat, StatusPage},
    events::{self, NewEvent, Scope},
};

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Данные старше стольких периодов опроса больше не говорят ничего: уровень `unknown`.
const STALE_INTERVALS: u32 = 3;
const MAX_INCIDENTS: usize = 3;
const MAX_TEXT_CHARS: usize = 200;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Уровень, важный для маршрута; порядок — от лучшего к худшему.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderStatusLevel {
    Ok,
    Degraded,
    Maintenance,
    PartialOutage,
    MajorOutage,
    Unknown,
}

impl ProviderStatusLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Degraded => "degraded",
            Self::Maintenance => "maintenance",
            Self::PartialOutage => "partial_outage",
            Self::MajorOutage => "major_outage",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "ok" => Self::Ok,
            "degraded" => Self::Degraded,
            "maintenance" => Self::Maintenance,
            "partial_outage" => Self::PartialOutage,
            "major_outage" => Self::MajorOutage,
            _ => Self::Unknown,
        }
    }

    fn from_component(status: &str) -> Option<Self> {
        Some(match status {
            "operational" => Self::Ok,
            "degraded_performance" => Self::Degraded,
            "under_maintenance" => Self::Maintenance,
            "partial_outage" => Self::PartialOutage,
            "major_outage" => Self::MajorOutage,
            _ => return None,
        })
    }

    fn from_indicator(indicator: &str) -> Option<Self> {
        Some(match indicator {
            "none" => Self::Ok,
            "minor" => Self::Degraded,
            "major" => Self::PartialOutage,
            "critical" => Self::MajorOutage,
            "maintenance" => Self::Maintenance,
            _ => return None,
        })
    }

    /// Сбой, из-за которого маршрут предпочитает другого кандидата.
    pub fn is_outage(self) -> bool {
        matches!(self, Self::PartialOutage | Self::MajorOutage)
    }

    /// Уровень, о котором стоит сказать: не `ok` и не `unknown`.
    pub fn is_notable(self) -> bool {
        !matches!(self, Self::Ok | Self::Unknown)
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::Ok => "operational",
            Self::Degraded => "degraded performance",
            Self::Maintenance => "maintenance",
            Self::PartialOutage => "partial outage",
            Self::MajorOutage => "major outage",
            Self::Unknown => "unknown",
        }
    }
}

/// Незакрытый инцидент страницы статуса.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProviderIncident {
    pub name: String,
    /// Короткая ссылка на инцидент, если страница её дала.
    pub url: Option<String>,
}

/// Отдельный статус Console API в ленте OpenCode: не влияет на уровень поколения Go.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ConsoleStatus {
    /// Уровень службы `console`; `unknown` — данных о ней нет или они устарели.
    pub level: ProviderStatusLevel,
    /// Причины сбоя Console API словами страницы.
    pub description: String,
    /// До трёх незакрытых инцидентов Console API.
    pub incidents: Vec<ProviderIncident>,
}

/// Разобранная страница статуса.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub level: ProviderStatusLevel,
    pub description: String,
    /// Перечисленные в конфиге компоненты не в рабочем состоянии.
    pub components: Vec<String>,
    pub incidents: Vec<ProviderIncident>,
    /// Статус Console API из той же ленты OpenCode; у statuspage его нет.
    pub console: Option<ConsoleStatus>,
    /// Адрес страницы для человека.
    pub url: String,
}

#[derive(Deserialize)]
struct Summary {
    #[serde(default)]
    page: Option<PageInfo>,
    status: PageStatus,
    #[serde(default)]
    components: Vec<Component>,
    #[serde(default)]
    incidents: Vec<Incident>,
}

#[derive(Deserialize)]
struct PageInfo {
    #[serde(default)]
    url: Option<String>,
}

#[derive(Deserialize)]
struct PageStatus {
    indicator: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct Component {
    name: String,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct Incident {
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    shortlink: Option<String>,
}

fn clip(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_TEXT_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn http_url(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let parsed = reqwest::Url::parse(value).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| value.to_owned())
}

/// Корень сайта страницы статуса, если страница не назвала свой адрес.
fn site_of(api_url: &str) -> String {
    reqwest::Url::parse(api_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?;
            Some(match url.port() {
                Some(port) => format!("{}://{host}:{port}", url.scheme()),
                None => format!("{}://{host}", url.scheme()),
            })
        })
        .unwrap_or_else(|| api_url.to_owned())
}

/// Страница для человека, пока ответ не назвал своей: у ленты OpenCode это адрес без
/// `/api/status`, у statuspage — корень сайта.
fn human_url(page: &StatusPage) -> String {
    match page.format {
        StatusFormat::OpenCode => page
            .url
            .strip_suffix("/api/status")
            .filter(|rest| http_url(Some(rest)).is_some())
            .map_or_else(|| site_of(&page.url), str::to_owned),
        StatusFormat::Statuspage => site_of(&page.url),
    }
}

/// Разбирает ответ страницы в её формате. `now` отделяет текущие инциденты от закрытых
/// там, где страница пишет время закрытия.
pub fn read_page(
    body: &[u8],
    page: &StatusPage,
    now: DateTime<Utc>,
) -> Result<Reading, &'static str> {
    match page.format {
        StatusFormat::Statuspage => read_statuspage(body, page),
        StatusFormat::OpenCode => read_opencode(body, page, now),
    }
}

/// Сводит `summary.json` к уровню по перечисленным компонентам. Компонент, которого
/// нет на странице, не учитывается; если нет ни одного — берётся общий индикатор.
fn read_statuspage(body: &[u8], page: &StatusPage) -> Result<Reading, &'static str> {
    let summary: Summary =
        serde_json::from_slice(body).map_err(|_| "provider_status_unreadable")?;
    let mut level: Option<ProviderStatusLevel> = None;
    let mut affected: Vec<String> = Vec::new();
    for component in &summary.components {
        if !page.components.iter().any(|name| name == &component.name) {
            continue;
        }
        let Some(found) = component
            .status
            .as_deref()
            .and_then(ProviderStatusLevel::from_component)
        else {
            continue;
        };
        level = Some(level.map_or(found, |known| known.max(found)));
        if found != ProviderStatusLevel::Ok && !affected.contains(&component.name) {
            affected.push(component.name.clone());
        }
    }
    let level = match level {
        Some(level) => level,
        None => ProviderStatusLevel::from_indicator(&summary.status.indicator)
            .ok_or("provider_status_unreadable")?,
    };
    let incidents = summary
        .incidents
        .iter()
        .filter(|incident| {
            !matches!(
                incident.status.as_deref(),
                Some("resolved" | "postmortem" | "completed")
            )
        })
        .take(MAX_INCIDENTS)
        .map(|incident| ProviderIncident {
            name: clip(&incident.name),
            url: http_url(incident.shortlink.as_deref()),
        })
        .collect();
    Ok(Reading {
        level,
        description: clip(summary.status.description.as_deref().unwrap_or_default()),
        components: affected,
        incidents,
        console: None,
        url: http_url(summary.page.as_ref().and_then(|page| page.url.as_deref()))
            .unwrap_or_else(|| human_url(page)),
    })
}

/// Лента `opencode.ai/status/api/status`. Время в миллисекундах Unix.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenCodeFeed {
    /// `true`: сама страница не доверяет своим данным.
    #[serde(default)]
    stale: bool,
    /// Общий статус страницы обязателен: по нему ответ отличается от чужого формата,
    /// но уровень по нему не считается — он охватывает и консоль, и платные модели.
    #[allow(dead_code)]
    status: String,
    components: Vec<OpenCodeComponent>,
    #[serde(default)]
    incidents: Vec<OpenCodeIncident>,
}

#[derive(Deserialize)]
struct OpenCodeComponent {
    service: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenCodeIncident {
    service: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    resolved_at: Option<i64>,
}

/// `operational`, `degraded`, `outage`. Прочее (`no_data` и новые слова) не даёт уровня,
/// как незнакомый статус компонента statuspage: компонент пропускается.
fn opencode_level(status: &str) -> Option<ProviderStatusLevel> {
    Some(match status {
        "operational" => ProviderStatusLevel::Ok,
        "degraded" => ProviderStatusLevel::Degraded,
        "outage" => ProviderStatusLevel::MajorOutage,
        _ => return None,
    })
}

/// Названия служб так, как их пишет страница для человека.
fn opencode_service(service: &str) -> &str {
    match service {
        "go" => "Go",
        "inference" => "Inference API",
        "console" => "Console API",
        other => other,
    }
}

/// Что случилось: по причине, а без понятной причины — по статусу.
fn opencode_trouble(status: Option<&str>, reason: Option<&str>) -> &'static str {
    match reason {
        Some("errors") => "Elevated error rates",
        Some("latency") => "Slow responses",
        Some("upstream") => "Upstream provider issues",
        _ => match status {
            Some("outage") => "Outage",
            _ => "Degraded performance",
        },
    }
}

/// Уровень — худший из перечисленных служб (`go`, `inference`); служба без понятного
/// статуса или отсутствующая пропускается. Без единой понятной службы уровень `unknown`:
/// общий статус ленты к OpenCode Go не относится. `stale: true` — как неудачный опрос.
fn read_opencode(
    body: &[u8],
    page: &StatusPage,
    now: DateTime<Utc>,
) -> Result<Reading, &'static str> {
    let feed: OpenCodeFeed =
        serde_json::from_slice(body).map_err(|_| "provider_status_unreadable")?;
    if feed.stale {
        return Err("provider_status_stale");
    }
    let listed = |service: &str| page.components.iter().any(|name| name == service);
    let mut level: Option<ProviderStatusLevel> = None;
    let mut affected: Vec<String> = Vec::new();
    let mut troubles: Vec<&str> = Vec::new();
    for component in feed
        .components
        .iter()
        .filter(|c| c.service != "console" && listed(&c.service))
    {
        let Some(found) = component.status.as_deref().and_then(opencode_level) else {
            continue;
        };
        level = Some(level.map_or(found, |known| known.max(found)));
        let name = opencode_service(&component.service).to_owned();
        if found != ProviderStatusLevel::Ok && !affected.contains(&name) {
            affected.push(name);
            let trouble =
                opencode_trouble(component.status.as_deref(), component.reason.as_deref());
            if !troubles.contains(&trouble) {
                troubles.push(trouble);
            }
        }
    }
    let level = level.unwrap_or(ProviderStatusLevel::Unknown);
    let description = match level {
        ProviderStatusLevel::Ok => "All services operational".to_owned(),
        ProviderStatusLevel::Unknown => String::new(),
        _ => troubles.join("; "),
    };
    let now_ms = now.timestamp_millis();
    let incidents = feed
        .incidents
        .iter()
        .filter(|incident| incident.service != "console" && listed(&incident.service))
        .filter(|incident| incident.resolved_at.is_none_or(|at| at > now_ms))
        .take(MAX_INCIDENTS)
        .map(|incident| ProviderIncident {
            name: clip(&format!(
                "{} on {}",
                opencode_trouble(incident.status.as_deref(), incident.reason.as_deref()),
                opencode_service(&incident.service)
            )),
            url: None,
        })
        .collect();
    // Console API читается из той же ленты отдельно и никогда не попадает в уровень
    // поколения, даже если `components` явно перечисляет `console`.
    let mut console_level: Option<ProviderStatusLevel> = None;
    let mut console_troubles: Vec<&str> = Vec::new();
    for component in feed
        .components
        .iter()
        .filter(|component| component.service == "console")
    {
        let Some(found) = component.status.as_deref().and_then(opencode_level) else {
            continue;
        };
        console_level = Some(console_level.map_or(found, |known| known.max(found)));
        if found != ProviderStatusLevel::Ok {
            let trouble =
                opencode_trouble(component.status.as_deref(), component.reason.as_deref());
            if !console_troubles.contains(&trouble) {
                console_troubles.push(trouble);
            }
        }
    }
    let console_level = console_level.unwrap_or(ProviderStatusLevel::Unknown);
    let console_description = match console_level {
        ProviderStatusLevel::Ok | ProviderStatusLevel::Unknown => String::new(),
        _ => console_troubles.join("; "),
    };
    let console_incidents = feed
        .incidents
        .iter()
        .filter(|incident| incident.service == "console")
        .filter(|incident| incident.resolved_at.is_none_or(|at| at > now_ms))
        .take(MAX_INCIDENTS)
        .map(|incident| ProviderIncident {
            name: clip(&format!(
                "{} on {}",
                opencode_trouble(incident.status.as_deref(), incident.reason.as_deref()),
                opencode_service(&incident.service)
            )),
            url: None,
        })
        .collect();
    Ok(Reading {
        level,
        description: clip(&description),
        components: affected,
        incidents,
        console: Some(ConsoleStatus {
            level: console_level,
            description: clip(&console_description),
            incidents: console_incidents,
        }),
        url: human_url(page),
    })
}

/// Статус провайдера в хабе на момент чтения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub provider: String,
    /// Действующий уровень: `unknown`, если данных нет или они устарели.
    pub level: ProviderStatusLevel,
    pub description: String,
    pub components: Vec<String>,
    pub incidents: Vec<ProviderIncident>,
    /// Отдельный статус Console API у OpenCode; `unknown` при отсутствии свежих данных.
    pub console: Option<ConsoleStatus>,
    pub url: String,
    pub fetched_at: Option<DateTime<Utc>>,
    pub changed_at: DateTime<Utc>,
    /// Показаны последние известные данные, но они устарели.
    pub stale: bool,
}

impl Status {
    /// Строка для модели: `partial outage (Claude Code) — <инцидент>, since 16:02 UTC`.
    pub fn summary(&self) -> String {
        let mut text = self.level.words().to_owned();
        if !self.components.is_empty() {
            text.push_str(&format!(" ({})", self.components.join(", ")));
        }
        if let Some(incident) = self.incidents.first() {
            text.push_str(&format!(" — {}", incident.name));
        }
        let since = if self.changed_at.date_naive() == Utc::now().date_naive() {
            self.changed_at.format("%H:%M UTC")
        } else {
            self.changed_at.format("%b %-d %H:%M UTC")
        };
        text.push_str(&format!(", since {since}"));
        text
    }
}

/// Статус провайдера для клиентов.
#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct ProviderStatusView {
    /// Уровень по компонентам, важным для харнесса; `unknown` — данных нет или они устарели.
    pub level: ProviderStatusLevel,
    /// Общая строка страницы, например «Partial System Outage».
    pub description: String,
    /// Важные для харнесса компоненты не в рабочем состоянии.
    pub components: Vec<String>,
    /// До трёх незакрытых инцидентов.
    pub incidents: Vec<ProviderIncident>,
    /// Отдельный статус Console API у OpenCode; отсутствует у остальных провайдеров.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub console: Option<ConsoleStatus>,
    /// Страница статуса для человека.
    pub url: String,
    /// Последнее удачное чтение страницы.
    pub fetched_at: Option<String>,
    /// Когда уровень сменился в последний раз.
    pub changed_at: String,
    /// Последние известные данные старше трёх периодов опроса.
    pub stale: bool,
}

fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl From<&Status> for ProviderStatusView {
    fn from(status: &Status) -> Self {
        Self {
            level: status.level,
            description: status.description.clone(),
            components: status.components.clone(),
            incidents: status.incidents.clone(),
            console: status.console.clone(),
            url: status.url.clone(),
            fetched_at: status.fetched_at.map(wire),
            changed_at: wire(status.changed_at),
            stale: status.stale,
        }
    }
}

fn status_of(row: &sqlx::postgres::PgRow, now: DateTime<Utc>) -> Result<Status, sqlx::Error> {
    let level = ProviderStatusLevel::parse(row.try_get::<&str, _>("level")?);
    let fetched_at: Option<DateTime<Utc>> = row.try_get("fetched_at")?;
    let expires_at: Option<DateTime<Utc>> = row.try_get("expires_at")?;
    let fresh = fetched_at.is_some() && expires_at.is_some_and(|at| at > now);
    let list = |name: &str| -> Result<Value, sqlx::Error> { row.try_get(name) };
    let console: Option<ConsoleStatus> = row
        .try_get::<Option<sqlx::types::Json<ConsoleStatus>>, _>("console")?
        .map(|stored| stored.0);
    let console = if fresh {
        console
    } else {
        console.map(|mut status| {
            status.level = ProviderStatusLevel::Unknown;
            status.description.clear();
            status.incidents.clear();
            status
        })
    };
    Ok(Status {
        provider: row.try_get("provider")?,
        level: if fresh {
            level
        } else {
            ProviderStatusLevel::Unknown
        },
        description: row.try_get("description")?,
        components: serde_json::from_value(list("components")?).unwrap_or_default(),
        incidents: serde_json::from_value(list("incidents")?).unwrap_or_default(),
        console,
        url: row.try_get("url")?,
        fetched_at,
        changed_at: row.try_get("changed_at")?,
        stale: fetched_at.is_some() && !fresh,
    })
}

/// Статус всех провайдеров, которые хаб когда-либо опрашивал.
pub async fn load_all(
    conn: &mut PgConnection,
    now: DateTime<Utc>,
) -> Result<HashMap<String, Status>, sqlx::Error> {
    let rows = sqlx::query(
        "select provider,level,description,components,incidents,console,url,fetched_at,expires_at,
                changed_at
           from provider_status order by provider",
    )
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| status_of(row, now).map(|status| (status.provider.clone(), status)))
        .collect()
}

pub async fn load(
    conn: &mut PgConnection,
    provider: &str,
    now: DateTime<Utc>,
) -> Result<Option<Status>, sqlx::Error> {
    let row = sqlx::query(
        "select provider,level,description,components,incidents,console,url,fetched_at,expires_at,
                changed_at
           from provider_status where provider=$1",
    )
    .bind(provider)
    .fetch_optional(conn)
    .await?;
    row.map(|row| status_of(&row, now)).transpose()
}

/// Записывает итог опроса страницы. Неудача хранит прежние данные: уровень станет
/// `unknown`, когда они устареют. Смена действующего уровня — событие владельцу.
pub async fn record(
    pool: &PgPool,
    page: &StatusPage,
    reading: Result<Reading, &'static str>,
    interval: Duration,
    now: DateTime<Utc>,
) -> Result<ProviderStatusLevel, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query(
        "insert into provider_status(provider,level,url,checked_at,failed,changed_at)
         values($1,'unknown',$2,$3,true,$3) on conflict do nothing",
    )
    .bind(page.provider)
    .bind(human_url(page))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let (announced, announced_console): (
        String,
        Option<sqlx::types::Json<ConsoleStatus>>,
    ) = sqlx::query_as(
        "select announced_level,announced_console from provider_status where provider=$1 for update",
    )
    .bind(page.provider)
    .fetch_one(&mut *tx)
    .await?;
    match reading {
        Ok(reading) => {
            let lifetime = chrono::TimeDelta::from_std(interval * STALE_INTERVALS)
                .unwrap_or(chrono::TimeDelta::minutes(9));
            sqlx::query(
                "update provider_status set level=$2,description=$3,components=$4,incidents=$5,
                   console=$6,url=$7,fetched_at=$8,expires_at=$9,checked_at=$8,failed=false
                 where provider=$1",
            )
            .bind(page.provider)
            .bind(reading.level.as_str())
            .bind(&reading.description)
            .bind(json!(reading.components))
            .bind(json!(reading.incidents))
            .bind(reading.console.clone().map(sqlx::types::Json))
            .bind(&reading.url)
            .bind(now)
            .bind(now + lifetime)
            .execute(&mut *tx)
            .await?;
        }
        Err(_) => {
            sqlx::query("update provider_status set checked_at=$2,failed=true where provider=$1")
                .bind(page.provider)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
    }
    let mut status = load(&mut tx, page.provider, now)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let console_changed = status.console != announced_console.map(|stored| stored.0);
    if status.level.as_str() != announced || console_changed {
        sqlx::query(
            "update provider_status set announced_level=$2,announced_console=$3,changed_at=$4
              where provider=$1",
        )
        .bind(page.provider)
        .bind(status.level.as_str())
        .bind(status.console.clone().map(sqlx::types::Json))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        status.changed_at = now;
        emit_changed(&mut tx, &status).await?;
    }
    tx.commit().await?;
    Ok(status.level)
}

/// `[provider_status].enabled = false`: опроса нет, и хранимое чтение больше не действует.
/// Строки забывают прочитанное, поэтому маршрут, API лимитов и `canterlot_limits` видят
/// `unknown` сразу, а не после истечения данных; провайдер с объявленным уровнем получает
/// событие перехода, и открытые клиенты убирают метку. Возвращает число таких переходов.
pub async fn retire(pool: &PgPool, now: DateTime<Utc>) -> Result<usize, sqlx::Error> {
    let mut tx = crate::db::begin(pool).await?;
    let announced: Vec<String> = sqlx::query_scalar(
        "select provider from provider_status
          where announced_level <> 'unknown' or announced_console is not null
          order by provider for update",
    )
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(
        "update provider_status set level='unknown',description='',components='[]',
           incidents='[]',console=null,fetched_at=null,expires_at=null,failed=false
         where fetched_at is not null or level <> 'unknown' or console is not null
            or announced_level <> 'unknown' or announced_console is not null",
    )
    .execute(&mut *tx)
    .await?;
    for provider in &announced {
        sqlx::query(
            "update provider_status set announced_level='unknown',announced_console=null,
                    changed_at=$2 where provider=$1",
        )
        .bind(provider)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let status = load(&mut tx, provider, now)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        emit_changed(&mut tx, &status).await?;
    }
    tx.commit().await?;
    Ok(announced.len())
}

async fn emit_changed(conn: &mut PgConnection, status: &Status) -> Result<(), sqlx::Error> {
    let owners: Vec<Uuid> = sqlx::query_scalar("select id from owners order by id")
        .fetch_all(&mut *conn)
        .await?;
    let view = serde_json::to_value(ProviderStatusView::from(status))
        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    for owner_id in owners {
        events::append(
            &mut *conn,
            NewEvent {
                scope: Scope::Conversations { owner_id },
                kind: "provider_status_changed",
                conversation_id: None,
                execution_id: None,
                payload: json!({"provider": status.provider, "status": view}),
                correlation_id: Uuid::now_v7(),
            },
        )
        .await?;
    }
    Ok(())
}

pub fn client() -> Result<reqwest::Client, reqwest::Error> {
    crate::tls::client_builder()
        .user_agent("canterlot-hub")
        .timeout(FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
}

async fn fetch(client: &reqwest::Client, page: &StatusPage) -> Result<Reading, &'static str> {
    let mut response = client
        .get(&page.url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| "provider_status_unreachable")?;
    if !response.status().is_success() {
        return Err("provider_status_http_error");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "provider_status_unreachable")?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err("provider_status_too_large");
        }
        body.extend_from_slice(&chunk);
    }
    read_page(&body, page, Utc::now())
}

/// Один проход по всем страницам.
pub async fn poll_once(
    pool: &PgPool,
    client: &reqwest::Client,
    pages: &[StatusPage],
    interval: Duration,
) -> Result<(), sqlx::Error> {
    for page in pages {
        let reading = fetch(client, page).await;
        if let Err(reason) = reading {
            // Сбой чужой страницы — не ошибка хаба: INFO не тревожит проверку выкатки.
            tracing::info!(
                kind = "provider_status_fetch_failed",
                provider = page.provider,
                reason,
                "provider status page unavailable"
            );
        }
        record(pool, page, reading, interval, Utc::now()).await?;
    }
    Ok(())
}

/// Фоновый опрос под advisory lock: второй хаб не опрашивает.
pub async fn run(pool: PgPool, config: ProviderStatusConfig, shutdown: watch::Receiver<bool>) {
    let pages = config.pages();
    let interval = config.interval.max(ProviderStatusConfig::MIN_INTERVAL);
    let supervisor = pool.clone();
    crate::singleton::supervise(&supervisor, "provider_status", shutdown, move || {
        let pool = pool.clone();
        let pages = pages.clone();
        async move {
            let client = match client() {
                Ok(client) => client,
                Err(_) => {
                    tracing::warn!(
                        kind = "provider_status_client_error",
                        "provider status client unavailable"
                    );
                    return;
                }
            };

            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if let Err(error) = poll_once(&pool, &client, &pages, interval).await {
                    tracing::warn!(
                        kind = "provider_status_database",
                        error = %crate::dberr::describe(&error),
                        "provider status not stored"
                    );
                }
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = include_str!("../tests/fixtures/provider_status/claude_summary.json");
    const OPENAI: &str = include_str!("../tests/fixtures/provider_status/openai_summary.json");
    const CLAUDE_REAL: &str =
        include_str!("../tests/fixtures/provider_status/claude_summary_real_2026-11-12.json");
    const OPENAI_REAL: &str =
        include_str!("../tests/fixtures/provider_status/openai_summary_real_2026-11-12.json");
    const OPENCODE: &str = include_str!("../tests/fixtures/provider_status/opencode_status.json");

    /// Время чтения в тестах: `updatedAt` образца, а не часы машины.
    fn at() -> DateTime<Utc> {
        DateTime::from_timestamp_millis(1_795_920_272_498).unwrap()
    }

    fn read(body: &[u8], page: &StatusPage) -> Result<Reading, &'static str> {
        read_page(body, page, at())
    }

    fn page(provider: &'static str) -> StatusPage {
        ProviderStatusConfig::default()
            .pages()
            .into_iter()
            .find(|page| page.provider == provider)
            .unwrap()
    }

    fn with_components(provider: &'static str, components: &[&str]) -> StatusPage {
        StatusPage {
            components: components.iter().map(|name| (*name).to_owned()).collect(),
            ..page(provider)
        }
    }

    #[test]
    fn claude_takes_the_worst_listed_component() {
        let reading = read(CLAUDE.as_bytes(), &page("claude")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::PartialOutage);
        assert_eq!(
            reading.components,
            ["Claude API (api.anthropic.com)", "Claude Code"],
            "only listed components, in page order"
        );
        assert_eq!(reading.description, "Partial System Outage");
        assert_eq!(reading.url, "https://status.claude.com");
        assert_eq!(
            reading.incidents,
            [ProviderIncident {
                name: "Elevated errors on Claude Code".into(),
                url: Some("https://stspg.io/abc123".into()),
            }],
            "resolved incidents are dropped"
        );
    }

    #[test]
    fn codex_ignores_the_overall_indicator_and_unlisted_components() {
        let reading = read(OPENAI.as_bytes(), &page("codex")).unwrap();
        assert_eq!(
            reading.level,
            ProviderStatusLevel::Degraded,
            "image generation and the desktop app do not count"
        );
        assert_eq!(
            reading.components,
            ["Login"],
            "a repeated name is listed once"
        );
        assert_eq!(reading.incidents.len(), 2);
        assert_eq!(reading.incidents[1].url, None);
    }

    /// Тот же ответ страницы с заведомо аварийным общим индикатором: `ok` тогда значит,
    /// что уровень взят из компонента, а не из общего индикатора.
    fn with_indicator(body: &str, indicator: &str) -> Vec<u8> {
        let mut summary: Value = serde_json::from_str(body).unwrap();
        summary["status"]["indicator"] = Value::String(indicator.to_owned());
        serde_json::to_vec(&summary).unwrap()
    }

    /// Страницы, снятые 2026-11-12: у Claude общий индикатор `minor` из-за claude.ai,
    /// у OpenAI всё в порядке. Настроенные компоненты обеих страниц рабочие.
    #[test]
    fn real_pages_parse_and_their_configured_components_are_operational() {
        for (body, provider, names) in [
            (
                CLAUDE_REAL,
                "claude",
                &["Claude Code", "Claude API (api.anthropic.com)"][..],
            ),
            (OPENAI_REAL, "codex", &["Responses", "Login"][..]),
        ] {
            let raw: Value = serde_json::from_str(body).unwrap();
            let components = raw["components"].as_array().unwrap();
            let alarmed = with_indicator(body, "critical");
            for name in names {
                let statuses: Vec<&str> = components
                    .iter()
                    .filter(|component| component["name"] == *name)
                    .map(|component| component["status"].as_str().unwrap())
                    .collect();
                assert!(!statuses.is_empty(), "{provider}: {name} is on the page");
                assert!(
                    statuses.iter().all(|status| *status == "operational"),
                    "{provider}: {name} is operational, got {statuses:?}"
                );
                // Страница ищет каждый компонент по имени и не откатывается к общему индикатору.
                let reading = read(&alarmed, &with_components(provider, &[name])).unwrap();
                assert_eq!(reading.level, ProviderStatusLevel::Ok, "{provider}: {name}");
            }
            let reading = read(body.as_bytes(), &page(provider)).unwrap();
            assert_eq!(reading.level, ProviderStatusLevel::Ok, "{provider}");
            assert!(
                reading.components.is_empty(),
                "{provider}: no configured component is out"
            );
        }
    }

    /// На странице OpenAI два компонента `Login`; повтор не должен ни менять уровень, ни
    /// дублировать имя в списке пострадавших.
    #[test]
    fn real_openai_page_tolerates_duplicate_component_names() {
        let raw: Value = serde_json::from_str(OPENAI_REAL).unwrap();
        let logins = raw["components"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|component| component["name"] == "Login")
            .count();
        assert_eq!(logins, 2, "the page lists Login twice");
        let reading = read(OPENAI_REAL.as_bytes(), &page("codex")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        assert!(reading.components.is_empty());
    }

    #[test]
    fn missing_components_fall_back_to_the_overall_indicator() {
        let reading = read(OPENAI.as_bytes(), &with_components("codex", &["Gone"])).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Degraded, "minor");
        assert!(reading.components.is_empty());
        for (indicator, level) in [
            ("none", ProviderStatusLevel::Ok),
            ("minor", ProviderStatusLevel::Degraded),
            ("major", ProviderStatusLevel::PartialOutage),
            ("critical", ProviderStatusLevel::MajorOutage),
            ("maintenance", ProviderStatusLevel::Maintenance),
        ] {
            let body = json!({"status": {"indicator": indicator, "description": "x"}});
            let reading = read(body.to_string().as_bytes(), &page("claude")).unwrap();
            assert_eq!(reading.level, level, "{indicator}");
            assert_eq!(
                reading.url, "https://status.claude.com",
                "derived from the api url"
            );
        }
    }

    #[test]
    fn one_present_component_is_enough_and_unknown_statuses_are_ignored() {
        let body = json!({
            "status": {"indicator": "critical", "description": "Major"},
            "components": [
                {"name": "Claude Code", "status": "operational"},
                {"name": "Claude API (api.anthropic.com)", "status": "something_new"}
            ]
        });
        let reading = read(body.to_string().as_bytes(), &page("claude")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
    }

    #[test]
    fn unreadable_pages_are_errors() {
        assert!(read(b"<html>", &page("claude")).is_err());
        let body = json!({"status": {"indicator": "purple"}});
        assert!(read(body.to_string().as_bytes(), &page("claude")).is_err());
    }

    #[test]
    fn incidents_are_capped_and_clipped() {
        let long = "x".repeat(500);
        let incidents: Vec<Value> = (0..5)
            .map(|index| {
                json!({"name": format!("{index}{long}"), "status": "investigating",
                       "shortlink": "javascript:alert(1)"})
            })
            .collect();
        let body = json!({"status": {"indicator": "major"}, "incidents": incidents});
        let reading = read(body.to_string().as_bytes(), &page("claude")).unwrap();
        assert_eq!(reading.incidents.len(), 3);
        assert_eq!(
            reading.incidents[0].name.chars().count(),
            201,
            "200 and an ellipsis"
        );
        assert_eq!(reading.incidents[0].url, None, "only http links");
    }

    #[test]
    fn levels_order_and_classify() {
        use ProviderStatusLevel::*;
        assert!(Ok < Degraded && Degraded < Maintenance && Maintenance < PartialOutage);
        assert!(PartialOutage < MajorOutage);
        assert!(PartialOutage.is_outage() && MajorOutage.is_outage());
        assert!(!Degraded.is_outage() && !Maintenance.is_outage());
        assert!(!Ok.is_notable() && !Unknown.is_notable() && Degraded.is_notable());
        for level in [
            Ok,
            Degraded,
            Maintenance,
            PartialOutage,
            MajorOutage,
            Unknown,
        ] {
            assert_eq!(ProviderStatusLevel::parse(level.as_str()), level);
        }
    }

    #[test]
    fn summary_names_components_incident_and_time() {
        let changed_at = Utc::now()
            .date_naive()
            .and_hms_opt(16, 2, 0)
            .unwrap()
            .and_utc();
        let status = Status {
            provider: "claude".into(),
            level: ProviderStatusLevel::PartialOutage,
            description: "Partial System Outage".into(),
            components: vec!["Claude Code".into()],
            incidents: vec![ProviderIncident {
                name: "Elevated errors".into(),
                url: None,
            }],
            console: None,
            url: "https://status.claude.com".into(),
            fetched_at: Some(changed_at),
            changed_at,
            stale: false,
        };
        assert_eq!(
            status.summary(),
            "partial outage (Claude Code) — Elevated errors, since 16:02 UTC"
        );
    }

    /// Ответ OpenCode с заменёнными полями компонентов: `None` убирает компонент.
    fn opencode_with(changes: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut feed: Value = serde_json::from_str(OPENCODE).unwrap();
        let components = feed["components"].as_array_mut().unwrap();
        for (service, status) in changes {
            match status {
                Some(status) => {
                    let component = components
                        .iter_mut()
                        .find(|component| component["service"] == *service)
                        .unwrap();
                    component["status"] = json!(status);
                    if *status == "operational" {
                        component["reason"] = json!("none");
                    }
                }
                None => components.retain(|component| component["service"] != *service),
            }
        }
        serde_json::to_vec(&feed).unwrap()
    }

    #[test]
    fn opencode_takes_go_and_inference_and_names_ongoing_incidents() {
        let reading = read(OPENCODE.as_bytes(), &page("opencode")).unwrap();
        assert_eq!(
            reading.level,
            ProviderStatusLevel::Degraded,
            "console is degraded too but does not count"
        );
        assert_eq!(reading.components, ["Go"]);
        assert_eq!(reading.description, "Elevated error rates");
        assert_eq!(reading.url, "https://opencode.ai/status");
        assert_eq!(
            reading.incidents,
            [
                ProviderIncident {
                    name: "Elevated error rates on Go".into(),
                    url: None,
                },
                ProviderIncident {
                    name: "Upstream provider issues on Inference API".into(),
                    url: None,
                },
            ],
            "payg and resolved incidents are dropped; resolvedAt in the future is ongoing"
        );
    }

    #[test]
    fn opencode_levels_follow_component_statuses() {
        let opencode = page("opencode");
        let reading = read(&opencode_with(&[("go", Some("operational"))]), &opencode).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        assert!(reading.components.is_empty());
        assert_eq!(reading.description, "All services operational");

        let reading = read(&opencode_with(&[("inference", Some("outage"))]), &opencode).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::MajorOutage);
        assert_eq!(reading.components, ["Inference API", "Go"], "page order");
        assert_eq!(reading.description, "Outage; Elevated error rates");

        // Незнакомый статус пропускается, как у statuspage: уровень даёт второй компонент.
        let reading = read(
            &opencode_with(&[("go", Some("no_data")), ("inference", Some("degraded"))]),
            &opencode,
        )
        .unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Degraded);
        assert_eq!(reading.components, ["Inference API"]);

        // Отсутствующий компонент тоже пропускается.
        let reading = read(&opencode_with(&[("go", None)]), &opencode).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);

        // Без известного статуса у обоих компонентов уровень неизвестен; общий статус
        // страницы охватывает и консоль, поэтому не берётся.
        let reading = read(
            &opencode_with(&[("go", Some("no_data")), ("inference", None)]),
            &opencode,
        )
        .unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Unknown);
        assert!(reading.components.is_empty());
    }

    #[test]
    fn opencode_stale_or_unreadable_feed_is_an_error() {
        let opencode = page("opencode");
        let mut feed: Value = serde_json::from_str(OPENCODE).unwrap();
        feed["stale"] = json!(true);
        assert_eq!(
            read(&serde_json::to_vec(&feed).unwrap(), &opencode),
            Err("provider_status_stale")
        );
        assert!(read(b"<html>", &opencode).is_err());
        // Ответ statuspage не принимается за ленту OpenCode, и наоборот.
        assert!(read(CLAUDE.as_bytes(), &opencode).is_err());
        assert!(read(OPENCODE.as_bytes(), &page("claude")).is_err());
    }

    #[test]
    fn opencode_incidents_are_capped_and_titled_by_reason_or_status() {
        let incidents: Vec<Value> = ["errors", "latency", "something_new", "none", "upstream"]
            .iter()
            .enumerate()
            .map(|(index, reason)| {
                json!({"id": format!("go-{index}"), "service": "go", "startedAt": 1,
                       "status": if *reason == "none" { "outage" } else { "degraded" },
                       "reason": reason})
            })
            .collect();
        let mut feed: Value = serde_json::from_str(OPENCODE).unwrap();
        feed["incidents"] = json!(incidents);
        let reading = read(&serde_json::to_vec(&feed).unwrap(), &page("opencode")).unwrap();
        let names: Vec<&str> = reading
            .incidents
            .iter()
            .map(|incident| incident.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Elevated error rates on Go",
                "Slow responses on Go",
                "Degraded performance on Go"
            ]
        );
        feed["incidents"] = json!([{"service": "inference", "status": "outage", "reason": "none",
                                    "startedAt": 1}]);
        let reading = read(&serde_json::to_vec(&feed).unwrap(), &page("opencode")).unwrap();
        assert_eq!(reading.incidents[0].name, "Outage on Inference API");
    }

    fn console_feed(console_status: &str, incidents: Value) -> Vec<u8> {
        let body = json!({
            "stale": false,
            "status": "outage",
            "components": [
                {"service": "console", "status": console_status, "reason": "errors"},
                {"service": "logs", "status": "outage", "reason": "errors"},
                {"service": "free", "status": "outage", "reason": "errors"},
                {"service": "payg", "status": "outage", "reason": "errors"},
                {"service": "go", "status": "operational", "reason": "none"},
                {"service": "inference", "status": "operational", "reason": "none"}
            ],
            "incidents": incidents
        });
        serde_json::to_vec(&body).unwrap()
    }

    #[test]
    fn opencode_console_incidents_are_separate_from_generation() {
        let incidents = json!([
            {"id": "console-1", "service": "console", "startedAt": 1_795_919_972_498i64,
             "status": "outage", "reason": "errors"},
            {"id": "console-closed", "service": "console", "startedAt": 1,
             "resolvedAt": 1_795_920_272_000i64, "status": "outage", "reason": "latency"},
            {"id": "logs-1", "service": "logs", "startedAt": 1,
             "status": "outage", "reason": "errors"}
        ]);
        let reading = read(&console_feed("outage", incidents), &page("opencode")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        assert!(reading.components.is_empty());
        assert!(
            reading.incidents.is_empty(),
            "generation incidents do not include console or other services"
        );
        let console = reading.console.expect("console is parsed separately");
        assert_eq!(console.level, ProviderStatusLevel::MajorOutage);
        assert_eq!(console.description, "Elevated error rates");
        assert_eq!(
            console.incidents,
            [ProviderIncident {
                name: "Elevated error rates on Console API".into(),
                url: None,
            }]
        );
    }

    #[test]
    fn opencode_console_ignores_unrelated_services_and_unknown_statuses() {
        let reading = read(&console_feed("no_data", json!([])), &page("opencode")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        assert!(reading.incidents.is_empty());
        let console = reading.console.expect("console field");
        assert_eq!(console.level, ProviderStatusLevel::Unknown);
        assert!(console.incidents.is_empty());

        let body = json!({
            "stale": false,
            "status": "major_outage",
            "components": [
                {"service": "console", "status": "operational", "reason": "none"},
                {"service": "logs", "status": "outage", "reason": "errors"},
                {"service": "free", "status": "outage", "reason": "errors"},
                {"service": "payg", "status": "outage", "reason": "errors"},
                {"service": "go", "status": "operational", "reason": "none"},
                {"service": "inference", "status": "operational", "reason": "none"}
            ],
            "incidents": [{"service": "logs", "startedAt": 1, "status": "outage", "reason": "errors"}]
        });
        let reading = read(&serde_json::to_vec(&body).unwrap(), &page("opencode")).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        let console = reading.console.expect("console field");
        assert_eq!(console.level, ProviderStatusLevel::Ok);
        assert!(console.incidents.is_empty());
    }

    #[test]
    fn opencode_console_is_excluded_from_generation_even_when_configured() {
        let page = with_components("opencode", &["go", "inference", "console"]);
        let reading = read(&console_feed("outage", json!([])), &page).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Ok);
        assert!(reading.components.is_empty());
        assert!(reading.incidents.is_empty());
        assert_eq!(
            reading.console.expect("console status").level,
            ProviderStatusLevel::MajorOutage
        );

        let only_console = with_components("opencode", &["console"]);
        let reading = read(&console_feed("outage", json!([])), &only_console).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::Unknown);
        assert!(reading.components.is_empty());

        let generation_outage = json!({
            "stale": false,
            "status": "outage",
            "components": [
                {"service": "console", "status": "outage", "reason": "errors"},
                {"service": "go", "status": "outage", "reason": "latency"},
                {"service": "inference", "status": "operational", "reason": "none"}
            ],
            "incidents": [
                {"id": "console-1", "service": "console", "startedAt": 1, "status": "outage", "reason": "errors"},
                {"id": "go-1", "service": "go", "startedAt": 1, "status": "outage", "reason": "latency"}
            ]
        });
        let body = serde_json::to_vec(&generation_outage).unwrap();
        let reading = read(&body, &page).unwrap();
        assert_eq!(reading.level, ProviderStatusLevel::MajorOutage);
        assert_eq!(reading.components, ["Go"]);
        assert_eq!(
            reading.incidents,
            [ProviderIncident {
                name: "Slow responses on Go".into(),
                url: None,
            }]
        );
        assert_eq!(
            reading.console.expect("console status").level,
            ProviderStatusLevel::MajorOutage
        );
    }
}
