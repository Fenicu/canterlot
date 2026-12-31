//! Безопасная проекция диагностики машины для PWA и MCP.
//!
//! Читает только сохранённые на хабе факты, эпизоды, курсоры и метаданные машины,
//! не обращаясь к воркеру и не меняя состояние. Закрытые коды и пояснения не дают
//! произвольным строкам из отчётов попасть в ответ или ошибку.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::session::{DiagnosticsEvidence, Registry};

pub const DEFAULT_LIMIT: i64 = 20;
pub const MAX_LIMIT: i64 = 50;
pub const RETENTION_DAYS: i64 = 7;
const CURSOR_VERSION: &str = "1";
const MAX_CURSOR_BYTES: usize = 200;
const MAX_STOPS: usize = 20;
const MAX_SOURCES: usize = 50;
const STALE_AFTER_FALLBACK: Duration = Duration::from_secs(90);
const KNOWN_HARNESSES: [&str; 4] = ["claude_code", "codex", "opencode", "pi"];

pub struct ProjectionInput<'a> {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub registry: Option<&'a Registry>,
    pub now: DateTime<Utc>,
    pub limit: i64,
    pub cursor: Option<&'a str>,
    pub stale_after: Option<Duration>,
}

impl<'a> ProjectionInput<'a> {
    pub fn new(owner_id: Uuid, machine_id: Uuid) -> Self {
        Self {
            owner_id,
            machine_id,
            registry: None,
            now: Utc::now(),
            limit: DEFAULT_LIMIT,
            cursor: None,
            stale_after: None,
        }
    }
}

pub enum ProjectionError {
    NotFound,
    InvalidCursor,
    InvalidLimit,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ProjectionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MachineDiagnosticsView {
    pub generated_at: String,
    pub machine: DiagnosticsMachineView,
    pub versions: DiagnosticsVersionsView,
    pub capabilities: DiagnosticsCapabilitiesView,
    pub connection: DiagnosticsConnectionView,
    pub journals: DiagnosticsJournalsView,
    pub metrics: DiagnosticsMetricsView,
    pub heartbeat: DiagnosticsHeartbeatView,
    pub sync: DiagnosticsSyncView,
    pub excerpts: Vec<DiagnosticsExcerptView>,
    pub chronology: DiagnosticsChronologyView,
    pub configuration: ConfigurationPreflightView,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsMachineView {
    pub id: Uuid,
    pub role: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsVersionsView {
    pub hub: String,
    pub worker: DiagnosticsVersionView,
    pub components: Vec<DiagnosticsComponentView>,
    pub components_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsVersionView {
    pub value: Option<String>,
    pub source: String,
    pub reported_at: Option<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsComponentView {
    pub id: String,
    pub status: String,
    pub installed_version: Option<String>,
    pub min_version: Option<String>,
    pub latest_version: Option<String>,
    pub sandbox_unavailable: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsCapabilitiesView {
    pub source: String,
    pub reported_at: Option<String>,
    pub items: Vec<String>,
    pub explicit_empty: bool,
    pub filtered: bool,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsConnectionView {
    pub role: String,
    pub availability: String,
    pub availability_source: String,
    pub availability_at: Option<String>,
    pub live_presence: String,
    pub live_source: String,
    pub observed_opens: i64,
    pub observed_closes: i64,
    pub coverage_lost: i64,
    pub open_episodes: i64,
    pub last_observed_disconnect_at: Option<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsJournalsView {
    pub cj: DiagnosticsJournalView,
    pub sessions: DiagnosticsSessionJournalsView,
    pub stops: Vec<DiagnosticsJournalStopView>,
    pub stops_truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsJournalView {
    pub state: String,
    pub committed_seq: Option<i64>,
    pub lag: Option<i64>,
    pub updated_at: Option<String>,
    pub source: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsSessionJournalsView {
    pub open: i64,
    pub closed: i64,
    pub discarded: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsJournalStopView {
    pub journal: String,
    pub reason: String,
    pub seq: Option<i64>,
    pub stopped_at: String,
    pub certainty: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsMetricsView {
    pub state: String,
    pub source: String,
    pub stale_after_ms: u64,
    pub observed_at: Option<String>,
    pub received_at: Option<String>,
    pub observed_age_ms: Option<u64>,
    pub received_age_ms: Option<u64>,
    pub stale: bool,
    pub invalidated: bool,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsHeartbeatView {
    pub age_ms: Option<u64>,
    pub source: String,
    pub certainty: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsSyncView {
    pub source: String,
    pub window_days: i64,
    pub sources: Vec<DiagnosticsCursorView>,
    pub sources_truncated: bool,
    pub lost_total: i64,
    pub lost_current: i64,
    pub gap_occurrences: i64,
    pub lag: Option<i64>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsCursorView {
    pub current: bool,
    pub last_seq: i64,
    pub last_accepted: bool,
    pub lost: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsExcerptView {
    pub code: String,
    pub occurrences: i64,
    pub late_occurrences: i64,
    pub last_received_at: Option<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsChronologyView {
    pub items: Vec<DiagnosticsChronologyItem>,
    pub next_cursor: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DiagnosticsChronologyItem {
    pub kind: String,
    pub code: String,
    pub reason: Option<String>,
    pub source: String,
    pub certainty: String,
    pub observed_at: Option<String>,
    pub observed_at_ms: Option<u64>,
    pub received_at: Option<String>,
    pub delay_ms: Option<i64>,
    pub occurrences: Option<i64>,
    pub late: bool,
    pub inference: Option<String>,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfigurationPreflightView {
    pub source: String,
    pub generated_at: String,
    pub report: String,
    pub read_only: bool,
    pub checks: Vec<ConfigurationCheckView>,
    pub harnesses: Vec<ConfigurationHarnessView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfigurationCheckView {
    pub check: String,
    pub status: String,
    pub reason: String,
    pub required: Vec<String>,
    pub missing: Vec<String>,
    pub source: String,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ConfigurationHarnessView {
    pub harness: String,
    pub status: String,
    pub reason: String,
    pub installed_version: Option<String>,
    pub min_version: Option<String>,
    pub latest_version: Option<String>,
    pub sandbox_unavailable: bool,
    pub source: String,
    pub explanation: String,
}

struct MachineRow {
    role: String,
    availability: String,
    availability_at: Option<DateTime<Utc>>,
    disconnected_at: Option<DateTime<Utc>>,
    worker_version: Option<String>,
    reported_at: Option<DateTime<Utc>>,
    capabilities: Vec<String>,
    cj_journal_id: Option<Uuid>,
    missing_harnesses: serde_json::Value,
    accepts_remote_work: bool,
}

struct FactRow {
    id: Uuid,
    code: String,
    occurrences: i64,
    observed_at_ms: Option<i64>,
    received_at: DateTime<Utc>,
    late: bool,
}

struct EpisodeRow {
    connection_id: Uuid,
    opened_at: DateTime<Utc>,
    closed_at: Option<DateTime<Utc>>,
    coverage_lost_at: Option<DateTime<Utc>>,
    close_reason: Option<String>,
}

struct ChronEntry {
    sort_at: DateTime<Utc>,
    tie: String,
    item: DiagnosticsChronologyItem,
}

const CHECK_SPECS: &[(&str, &[&str])] = &[
    ("diagnostics", &[canterlot_proto::diagnostics::CAPABILITY]),
    (
        "jobs_inplace",
        &[crate::session::CAPABILITY_JOBS_INPLACE_V1],
    ),
    (
        "resource_lease",
        &[crate::session::CAPABILITY_RESOURCE_LEASE_V1],
    ),
    ("remote_work", &[crate::session::CAPABILITY_REMOTE_SPAWN_V1]),
    ("mcp_servers", &[crate::session::CAPABILITY_MCP_SERVERS_V1]),
    ("mcp_config", &[crate::session::CAPABILITY_MCP_CONFIG_V1]),
    (
        "opencode_catalog",
        &[crate::session::CAPABILITY_OPENCODE_CATALOG_V1],
    ),
    (
        "opencode_login",
        &[crate::session::CAPABILITY_OPENCODE_LOGIN_V1],
    ),
    ("watchdog", &[crate::session::CAPABILITY_WATCHDOG_V1]),
    (
        "cli_versions",
        &[crate::session::CAPABILITY_CLI_VERSIONS_V1],
    ),
    ("cli_missing", &[crate::session::CAPABILITY_CLI_MISSING_V1]),
    (
        "slash_catalog",
        &[crate::session::CAPABILITY_SLASH_CATALOG_V1],
    ),
    (
        "schedule_precheck",
        &[crate::session::CAPABILITY_SCHEDULE_PRECHECK_V1],
    ),
    (
        "go_declarations",
        &[crate::session::CAPABILITY_GO_DECLARATIONS_V1],
    ),
    (
        "go_native_catalog",
        &[
            crate::session::CAPABILITY_GO_DECLARATIONS_V1,
            crate::session::CAPABILITY_GO_NATIVE_CATALOG_V1,
        ],
    ),
    (
        "go_native_execution",
        &[
            crate::session::CAPABILITY_GO_NATIVE_EXECUTION_V1,
            canterlot_proto::go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
        ],
    ),
    ("goals", &[crate::session::CAPABILITY_GOALS_V1]),
    ("runners", &[crate::session::CAPABILITY_RUNNERS_V1]),
    (
        "session_tools",
        &[crate::session::CAPABILITY_SESSION_TOOLS_V1],
    ),
    (
        "instructions",
        &[crate::session::CAPABILITY_INSTRUCTIONS_V1],
    ),
    ("alarms", &[crate::session::CAPABILITY_ALARMS_V1]),
    ("nudge", &[crate::session::CAPABILITY_NUDGE_V1]),
    (
        "secret_requests",
        &[crate::session::CAPABILITY_SECRET_REQUESTS_V2],
    ),
    (
        "credential_expiry",
        &[crate::session::CAPABILITY_CREDENTIAL_EXPIRY_V1],
    ),
    (
        "provider_credits",
        &[crate::session::CAPABILITY_PROVIDER_CREDITS_V1],
    ),
];

fn format_time(at: DateTime<Utc>) -> String {
    crate::conversations::time(at)
}

fn age_ms(now: DateTime<Utc>, at: DateTime<Utc>) -> u64 {
    u64::try_from((now - at).num_milliseconds().max(0)).unwrap_or(u64::MAX)
}

fn safe_version(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() || value.len() > 32 {
        return None;
    }
    let (core, pre) = match value.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some(_) => return None,
        None => (value, None),
    };
    let mut parts = core.split('.');
    let (major, minor, patch) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || [major, minor, patch]
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if let Some(pre) = pre {
        const LABELS: [&str; 8] = [
            "alpha", "beta", "rc", "pre", "dev", "next", "canary", "nightly",
        ];
        let valid = pre.split('.').all(|segment| {
            if segment.is_empty() {
                return false;
            }
            if segment.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
            LABELS.iter().any(|label| {
                segment
                    .strip_prefix(label)
                    .is_some_and(|rest| rest.is_empty() || rest.bytes().all(|b| b.is_ascii_digit()))
            })
        });
        if !valid {
            return None;
        }
    }
    Some(value.to_owned())
}

fn safe_role(role: &str) -> String {
    match role {
        "worker" | "runner" => role.to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn known_harness(id: &str) -> bool {
    KNOWN_HARNESSES.contains(&id)
}

fn known_capability(name: &str) -> bool {
    crate::grpc::KNOWN_OPTIONAL_CAPABILITIES.contains(&name)
        || name == canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1
        || name
            == canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1
        || name == canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1
        || name == canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1
        || matches!(
            name,
            "fork_at_v1:claude_code" | "fork_at_v1:codex" | "fork_at_v1:opencode" | "fork_at_v1:pi"
        )
}

fn safe_fact_code(code: &str) -> &'static str {
    match code {
        "connected" => "connected",
        "journal_withheld" => "journal_withheld",
        "journal_refused" => "journal_refused",
        "gap" => "gap",
        "watch_observed" => "watch_observed",
        _ => "unknown_reason",
    }
}

pub(super) fn safe_close_reason(reason: &str) -> &'static str {
    match reason {
        "resource_exhausted"
        | "credential_revoked"
        | "deadline_exceeded"
        | "invalid_argument"
        | "failed_precondition"
        | "permission_denied"
        | "internal"
        | "cancelled"
        | "unavailable"
        | "transport_error"
        | "session_cancelled"
        | "stream_end"
        | "command_stored_timeout"
        | "connection_replaced" => match reason {
            "resource_exhausted" => "resource_exhausted",
            "credential_revoked" => "credential_revoked",
            "deadline_exceeded" => "deadline_exceeded",
            "invalid_argument" => "invalid_argument",
            "failed_precondition" => "failed_precondition",
            "permission_denied" => "permission_denied",
            "internal" => "internal",
            "cancelled" => "cancelled",
            "unavailable" => "unavailable",
            "transport_error" => "transport_error",
            "session_cancelled" => "session_cancelled",
            "stream_end" => "stream_end",
            "command_stored_timeout" => "command_stored_timeout",
            _ => "connection_replaced",
        },
        _ => "unknown_reason",
    }
}

fn safe_journal_reason(reason: &str) -> &'static str {
    match reason {
        "storage_lost_data" => "storage_lost_data",
        "unknown_record" => "unknown_record",
        "invalid_record" => "invalid_record",
        "foreign_journal" => "foreign_journal",
        "foreign_execution" => "foreign_execution",
        "journal_kind_mismatch" => "journal_kind_mismatch",
        "batch_limit" => "batch_limit",
        "rejected_value" => "rejected_value",
        "execution" => "execution",
        _ => "unknown_reason",
    }
}

fn fact_explanation(code: &str) -> &'static str {
    match code {
        "connected" => "The worker registered its diagnostics connection.",
        "journal_withheld" => {
            "A journal was withheld because the peer did not negotiate the required capability."
        }
        "journal_refused" => {
            "The hub refused a journal record; that journal stays stopped until the cause is fixed."
        }
        "gap" => "The worker reported missing diagnostic observations without their content.",
        "watch_observed" => "The hub recorded a watchdog observation for the machine.",
        _ => "A stored diagnostic code is outside the closed safe vocabulary.",
    }
}

fn close_explanation(reason: &str) -> &'static str {
    match reason {
        "transport_error" => "The hub observed the control stream end with a transport error.",
        "stream_end" => "The hub observed the control stream end normally.",
        "session_cancelled" => {
            "The hub cancelled the session while shutting down; this is not a worker failure."
        }
        "deadline_exceeded" => "The hub observed the session reach its deadline.",
        "resource_exhausted" => "The hub observed the session exceed a resource limit.",
        "credential_revoked" => "The hub closed the session because its credential was revoked.",
        "invalid_argument" => "The hub closed the session after an invalid protocol frame.",
        "failed_precondition" => "The hub closed the session because a precondition failed.",
        "permission_denied" => "The hub closed the session after a permission refusal.",
        "internal" => "The hub closed the session after an internal error.",
        "cancelled" => "The session was cancelled before a normal stream end.",
        "unavailable" => "The hub observed the stream become unavailable.",
        "command_stored_timeout" => "The hub closed the session after a command receipt timeout.",
        "connection_replaced" => {
            "A newer connection replaced the previous diagnostics source; this is not proof of a network disconnect."
        }
        _ => "The stored close reason is outside the closed safe vocabulary.",
    }
}

fn journal_explanation(reason: &str) -> &'static str {
    match reason {
        "storage_lost_data" => {
            "Machine storage lost journal records below the hub cursor; the journal is sealed."
        }
        "unknown_record" => "The hub does not know this journal record type; update hub or worker.",
        "invalid_record" => "The hub rejected a malformed journal record.",
        "foreign_journal" => "The journal belongs to another machine.",
        "foreign_execution" => "The journal refers to another execution.",
        "journal_kind_mismatch" => "The journal kind does not match this stream.",
        "batch_limit" => "The journal batch exceeded its limit.",
        "rejected_value" => "The hub rejected a journal value.",
        "execution" => "The journal record does not match a live execution.",
        _ => "The stored journal stop reason is outside the closed safe vocabulary.",
    }
}

fn known_capabilities(raw: &[String]) -> (Vec<String>, bool) {
    let mut items = Vec::new();
    let mut filtered = false;
    for name in raw {
        if known_capability(name) {
            if !items.contains(name) {
                items.push(name.clone());
            }
        } else {
            filtered = true;
        }
    }
    if items.len() != raw.len() {
        filtered = true;
    }
    (items, filtered)
}

fn machine_tag(machine_id: Uuid) -> String {
    let digest = Sha256::digest(machine_id.as_bytes());
    hex_prefix(&digest, 8)
}

fn hex_prefix(bytes: &[u8], len: usize) -> String {
    let mut out = String::with_capacity(len * 2);
    for byte in bytes.iter().take(len) {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn tie_hash(value: &[u8]) -> String {
    let digest = Sha256::digest(value);
    hex_prefix(&digest, 16)
}

fn encode_cursor(machine_id: Uuid, at: DateTime<Utc>, tie: &str) -> String {
    let raw = format!(
        "{CURSOR_VERSION}:{}:{}:{}",
        machine_tag(machine_id),
        at.timestamp_micros(),
        tie
    );
    URL_SAFE_NO_PAD.encode(raw)
}

fn decode_cursor(machine_id: Uuid, cursor: &str) -> Option<(i64, String)> {
    if cursor.is_empty() || cursor.len() > MAX_CURSOR_BYTES {
        return None;
    }
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(cursor).ok()?).ok()?;
    let mut parts = raw.split(':');
    if parts.next()? != CURSOR_VERSION {
        return None;
    }
    if parts.next()? != machine_tag(machine_id) {
        return None;
    }
    let micros = parts.next()?.parse::<i64>().ok()?;
    let tie = parts.next()?;
    if parts.next().is_some()
        || tie.len() != 32
        || !tie
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some((micros, tie.to_owned()))
}

async fn read_machine(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<MachineRow, ProjectionError> {
    let row = sqlx::query(
        "select role,availability,availability_at,disconnected_at,worker_version,reported_at,
                capabilities,cj_journal_id,missing_harnesses,accepts_remote_work
         from machines where id=$1 and owner_id=$2",
    )
    .bind(machine_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ProjectionError::NotFound)?;
    Ok(MachineRow {
        role: row.try_get("role")?,
        availability: row.try_get("availability")?,
        availability_at: row.try_get("availability_at")?,
        disconnected_at: row.try_get("disconnected_at")?,
        worker_version: row.try_get("worker_version")?,
        reported_at: row.try_get("reported_at")?,
        capabilities: row.try_get("capabilities")?,
        cj_journal_id: row.try_get("cj_journal_id")?,
        missing_harnesses: row.try_get("missing_harnesses")?,
        accepts_remote_work: row.try_get("accepts_remote_work")?,
    })
}

async fn versions(
    conn: &mut PgConnection,
    machine_id: Uuid,
    row: &MachineRow,
) -> Result<DiagnosticsVersionsView, sqlx::Error> {
    let worker_value = row
        .reported_at
        .and_then(|_| safe_version(row.worker_version.as_deref()));
    let worker = DiagnosticsVersionView {
        value: worker_value,
        source: if row.reported_at.is_some() {
            "worker_report".into()
        } else {
            "none".into()
        },
        reported_at: row.reported_at.map(format_time),
        explanation: if row.reported_at.is_some() {
            "Version reported by the worker; an unknown or filtered value stays null.".into()
        } else {
            "No worker report has supplied a worker version.".into()
        },
    };
    let mut components: BTreeMap<String, DiagnosticsComponentView> = BTreeMap::new();
    if row.reported_at.is_some() {
        let rows = sqlx::query(
            "select harness,installed_version,min_version,latest_version,sandbox_unavailable
             from machine_harnesses where machine_id=$1 order by harness",
        )
        .bind(machine_id)
        .fetch_all(&mut *conn)
        .await?;
        for entry in rows {
            let id: String = entry.try_get("harness")?;
            if !known_harness(&id) {
                continue;
            }
            let installed: String = entry.try_get("installed_version")?;
            let min: String = entry.try_get("min_version")?;
            let latest: String = entry.try_get("latest_version")?;
            let sandbox: String = entry.try_get("sandbox_unavailable")?;
            components.insert(
                id.clone(),
                DiagnosticsComponentView {
                    id,
                    status: "installed".into(),
                    installed_version: safe_version(Some(&installed)),
                    min_version: safe_version(Some(&min)),
                    latest_version: safe_version(Some(&latest)),
                    sandbox_unavailable: !sandbox.is_empty(),
                    source: "worker_report".into(),
                },
            );
        }
        if let Some(missing) = row.missing_harnesses.as_array() {
            for entry in missing {
                let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                if !known_harness(id) || components.contains_key(id) {
                    continue;
                }
                components.insert(
                    id.to_owned(),
                    DiagnosticsComponentView {
                        id: id.to_owned(),
                        status: "missing".into(),
                        installed_version: None,
                        min_version: None,
                        latest_version: None,
                        sandbox_unavailable: false,
                        source: "worker_report".into(),
                    },
                );
            }
        }
    }
    Ok(DiagnosticsVersionsView {
        hub: env!("CARGO_PKG_VERSION").to_owned(),
        worker,
        components: components.into_values().collect(),
        components_source: if row.reported_at.is_some() {
            "worker_report".into()
        } else {
            "none".into()
        },
    })
}

fn capabilities(
    evidence: Option<&DiagnosticsEvidence>,
    row: &MachineRow,
) -> DiagnosticsCapabilitiesView {
    let (raw, source, reported_at, explanation) = match evidence {
        Some(evidence) => (
            evidence.capabilities.clone(),
            "live_connection",
            None,
            "Capabilities negotiated on the current live connection; an empty list is an explicit empty set.",
        ),
        None if row.reported_at.is_some() => (
            row.capabilities.clone(),
            "worker_report",
            row.reported_at.map(format_time),
            "Negotiated capabilities from the last worker report; an empty list is an explicit empty set.",
        ),
        None => (
            Vec::new(),
            "none",
            None,
            "No live connection or worker report supplies negotiated capabilities.",
        ),
    };
    let explicit_empty = source != "none" && raw.is_empty();
    let (items, filtered) = known_capabilities(&raw);
    DiagnosticsCapabilitiesView {
        source: source.into(),
        reported_at,
        items,
        explicit_empty,
        filtered,
        explanation: explanation.into(),
    }
}

fn connection(
    row: &MachineRow,
    registry_present: bool,
    evidence: Option<&DiagnosticsEvidence>,
    episodes: &[EpisodeRow],
) -> DiagnosticsConnectionView {
    let live_presence = if !registry_present {
        "unknown"
    } else if evidence.is_some() {
        "present"
    } else {
        "absent"
    };
    let availability = match row.availability.as_str() {
        "available" | "degraded" | "unavailable" => row.availability.as_str(),
        _ => "unknown",
    };
    let observed_closes = episodes
        .iter()
        .filter(|episode| episode.closed_at.is_some())
        .count();
    let coverage_lost = episodes
        .iter()
        .filter(|episode| episode.coverage_lost_at.is_some())
        .count();
    let open_episodes = episodes
        .iter()
        .filter(|episode| episode.closed_at.is_none() && episode.coverage_lost_at.is_none())
        .count();
    DiagnosticsConnectionView {
        role: safe_role(&row.role),
        availability: availability.into(),
        availability_source: "hub_database".into(),
        availability_at: row.availability_at.map(format_time),
        live_presence: live_presence.into(),
        live_source: if registry_present {
            "hub_registry".into()
        } else {
            "none".into()
        },
        observed_opens: i64::try_from(episodes.len()).unwrap_or(i64::MAX),
        observed_closes: i64::try_from(observed_closes).unwrap_or(i64::MAX),
        coverage_lost: i64::try_from(coverage_lost).unwrap_or(i64::MAX),
        open_episodes: i64::try_from(open_episodes).unwrap_or(i64::MAX),
        last_observed_disconnect_at: row.disconnected_at.map(format_time),
        explanation: "Availability is the hub's persisted decision; live presence comes from this hub process's registry and is absent after restart or disconnect.".into(),
    }
}

async fn journals(
    conn: &mut PgConnection,
    machine_id: Uuid,
    row: &MachineRow,
) -> Result<DiagnosticsJournalsView, sqlx::Error> {
    let cj_row = match row.cj_journal_id {
        Some(journal) => {
            sqlx::query(
                "select committed_seq,updated_at,closed,discarded
                 from journal_cursors
                 where machine_id=$1 and kind='cj' and journal_id=$2",
            )
            .bind(machine_id)
            .bind(journal)
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    let sessions_row = sqlx::query(
        "select count(*) filter (where not closed and not discarded) as open,
                count(*) filter (where closed) as closed,
                count(*) filter (where discarded) as discarded
         from journal_cursors where machine_id=$1 and kind='sj'",
    )
    .bind(machine_id)
    .fetch_one(&mut *conn)
    .await?;
    let session_journals = DiagnosticsSessionJournalsView {
        open: sessions_row.try_get("open")?,
        closed: sessions_row.try_get("closed")?,
        discarded: sessions_row.try_get("discarded")?,
    };
    let stop_rows = sqlx::query(
        "select kind,reason,seq,stopped_at from journal_stops
         where machine_id=$1 order by stopped_at desc,journal_id desc limit $2",
    )
    .bind(machine_id)
    .bind(i64::try_from(MAX_STOPS + 1).unwrap_or(i64::MAX))
    .fetch_all(&mut *conn)
    .await?;
    let stops_truncated = stop_rows.len() > MAX_STOPS;
    let mut stops = Vec::with_capacity(stop_rows.len().min(MAX_STOPS));
    for stop in stop_rows.into_iter().take(MAX_STOPS) {
        let kind: String = stop.try_get("kind")?;
        let reason: String = stop.try_get("reason")?;
        let reason = safe_journal_reason(&reason);
        let at: DateTime<Utc> = stop.try_get("stopped_at")?;
        stops.push(DiagnosticsJournalStopView {
            journal: if kind == "cj" { "cj" } else { "sj" }.into(),
            reason: reason.into(),
            seq: stop.try_get("seq")?,
            stopped_at: format_time(at),
            certainty: "observed".into(),
            explanation: journal_explanation(reason).into(),
        });
    }
    // Сводка стопов считается отдельно от усечённого списка и только для текущего CJ.
    let (cj_sealed, cj_stopped) = match row.cj_journal_id {
        Some(journal) => {
            let summary = sqlx::query(
                "select
                   exists(select 1 from journal_stops s
                     left join journal_cursors c on c.journal_id=s.journal_id
                     where s.machine_id=$1 and s.journal_id=$2 and s.kind='cj'
                       and s.reason=$3 and not coalesce(c.discarded,false)) as sealed,
                   exists(select 1 from journal_stops s
                     left join journal_cursors c on c.journal_id=s.journal_id
                     where s.machine_id=$1 and s.journal_id=$2 and s.kind='cj'
                       and (s.reason=$3 or s.seq > coalesce(c.committed_seq,0))
                       and not coalesce(c.discarded,false)) as stopped",
            )
            .bind(machine_id)
            .bind(journal)
            .bind(crate::ingest::STORAGE_LOST_DATA)
            .fetch_one(&mut *conn)
            .await?;
            (
                summary.try_get::<bool, _>("sealed")?,
                summary.try_get::<bool, _>("stopped")?,
            )
        }
        None => (false, false),
    };
    let (state, committed_seq, updated_at): (&str, Option<i64>, Option<String>) = match cj_row {
        Some(crs) => {
            let committed: i64 = crs.try_get("committed_seq")?;
            let updated: DateTime<Utc> = crs.try_get("updated_at")?;
            let closed: bool = crs.try_get("closed")?;
            let discarded: bool = crs.try_get("discarded")?;
            let state = if discarded {
                "discarded"
            } else if cj_sealed {
                "sealed"
            } else if cj_stopped {
                "stopped"
            } else if closed {
                "closed"
            } else {
                "open"
            };
            (state, Some(committed), Some(format_time(updated)))
        }
        None if cj_sealed => ("sealed", None, None),
        None if cj_stopped => ("stopped", None, None),
        None if row.cj_journal_id.is_some() => ("open", None, None),
        None => ("unknown", None, None),
    };
    let explanation = match state {
        "sealed" => {
            "The command journal is sealed after storage lost records below the hub cursor."
        }
        "stopped" => {
            "The command journal is stopped until the refused record or condition is resolved."
        }
        "discarded" => "The command journal was discarded after its execution was deleted.",
        "closed" => "The command journal cursor is closed.",
        "open" => "A command journal cursor is known for this machine.",
        _ => "No command journal cursor is known for this machine.",
    };
    Ok(DiagnosticsJournalsView {
        cj: DiagnosticsJournalView {
            state: state.into(),
            committed_seq,
            lag: None,
            updated_at,
            source: "hub_database".into(),
            explanation: format!(
                "{explanation} Lag from the worker's local journal head is unknown because it is not persisted."
            ),
        },
        sessions: session_journals,
        stops,
        stops_truncated,
    })
}

async fn metrics(
    conn: &mut PgConnection,
    machine_id: Uuid,
    now: DateTime<Utc>,
    stale_after: Duration,
) -> Result<DiagnosticsMetricsView, sqlx::Error> {
    let row = sqlx::query(
        "select observed_at,received_at,invalidated from machine_metrics where machine_id=$1",
    )
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(DiagnosticsMetricsView {
            state: "missing".into(),
            source: "hub_database".into(),
            stale_after_ms: u64::try_from(stale_after.as_millis()).unwrap_or(u64::MAX),
            observed_at: None,
            received_at: None,
            observed_age_ms: None,
            received_age_ms: None,
            stale: true,
            invalidated: false,
            explanation: "No metrics sample is stored for this machine.".into(),
        });
    };
    let observed_at: Option<DateTime<Utc>> = row.try_get("observed_at")?;
    let received_at: Option<DateTime<Utc>> = row.try_get("received_at")?;
    let invalidated: bool = row.try_get("invalidated")?;
    let observed_at = crate::machine_info::trusted_observation(observed_at, received_at, now);
    let observed_age_ms = observed_at.map(|at| age_ms(now, at));
    let received_age_ms = received_at.map(|at| age_ms(now, at));
    let threshold = u64::try_from(stale_after.as_millis()).unwrap_or(u64::MAX);
    let state = if invalidated {
        "invalidated"
    } else if observed_at.is_none() {
        "unknown_time"
    } else if observed_age_ms.is_some_and(|age| age >= threshold) {
        "stale"
    } else {
        "fresh"
    };
    let stale = state != "fresh";
    let explanation = match state {
        "invalidated" => {
            "The stored sample is invalidated for the current connection and is not evidence of current state."
        }
        "unknown_time" => {
            "The sample has no reliable observation time; receipt time is not substituted for it."
        }
        "stale" => "The sample is older than the configured freshness threshold.",
        "fresh" => "The observation time is known and within the configured freshness threshold.",
        _ => "The metrics sample state is unknown.",
    };
    Ok(DiagnosticsMetricsView {
        state: state.into(),
        source: "hub_database".into(),
        stale_after_ms: threshold,
        observed_at: observed_at.map(format_time),
        received_at: received_at.map(format_time),
        observed_age_ms,
        received_age_ms,
        stale,
        invalidated,
        explanation: explanation.into(),
    })
}

fn heartbeat(evidence: Option<&DiagnosticsEvidence>) -> DiagnosticsHeartbeatView {
    let age = evidence
        .and_then(|evidence| evidence.heartbeat_age)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX));
    DiagnosticsHeartbeatView {
        age_ms: age,
        source: if age.is_some() {
            "hub_registry".into()
        } else {
            "none".into()
        },
        certainty: if age.is_some() {
            "observed".into()
        } else {
            "unknown".into()
        },
        explanation: if age.is_some() {
            "Age of the last Control heartbeat in this hub process; metrics never refresh it."
                .into()
        } else {
            "No live heartbeat is known; heartbeat state is not persisted across a hub restart or disconnect.".into()
        },
    }
}

async fn sync(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<DiagnosticsSyncView, sqlx::Error> {
    let rows: Vec<(i64, bool, i64, bool)> = sqlx::query_as(
        "select c.seq,c.accepted,c.lost,
                (c.journal_id = m.cj_journal_id
                 and c.restore_generation = (select restore_generation from installation limit 1)) as is_current
         from diagnostic_cursors c join machines m on m.id=c.machine_id
         where c.machine_id=$1
         order by is_current desc,c.seq desc limit $2",
    )
    .bind(machine_id)
    .bind(i64::try_from(MAX_SOURCES + 1).unwrap_or(i64::MAX))
    .fetch_all(&mut *conn)
    .await?;
    let sources_truncated = rows.len() > MAX_SOURCES;
    let sources = rows
        .into_iter()
        .take(MAX_SOURCES)
        .map(
            |(last_seq, last_accepted, lost, current)| DiagnosticsCursorView {
                current,
                last_seq,
                last_accepted,
                lost,
            },
        )
        .collect();
    let lost_total: i64 = sqlx::query_scalar(
        "select coalesce(sum(lost),0)::bigint from diagnostic_cursors where machine_id=$1",
    )
    .bind(machine_id)
    .fetch_one(&mut *conn)
    .await?;
    let lost_current: i64 = sqlx::query_scalar(
        "select coalesce(sum(c.lost),0)::bigint
         from diagnostic_cursors c join machines m on m.id=c.machine_id
         where c.machine_id=$1 and c.journal_id=m.cj_journal_id
           and c.restore_generation=(select restore_generation from installation limit 1)",
    )
    .bind(machine_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(DiagnosticsSyncView {
        source: "hub_database".into(),
        window_days: RETENTION_DAYS,
        sources,
        sources_truncated,
        lost_total,
        lost_current,
        gap_occurrences: 0,
        lag: None,
        explanation: "Durable diagnostic cursors preserve accounted losses independently of the retained fact history; gap occurrences are counted from retained facts and retransmission lag beyond the last stored cursor is unknown.".into(),
    })
}

async fn read_facts(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<Vec<FactRow>, sqlx::Error> {
    let rows = sqlx::query(
        "select id,code,occurrences,observed_at_ms,received_at,late
         from diagnostic_facts
         where machine_id=$1 and received_at > clock_timestamp() - interval '7 days'
         order by received_at desc,id desc limit 2000",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(FactRow {
                id: row.try_get("id")?,
                code: row.try_get("code")?,
                occurrences: row.try_get("occurrences")?,
                observed_at_ms: row.try_get("observed_at_ms")?,
                received_at: row.try_get("received_at")?,
                late: row.try_get("late")?,
            })
        })
        .collect()
}

async fn read_episodes(
    conn: &mut PgConnection,
    machine_id: Uuid,
) -> Result<Vec<EpisodeRow>, sqlx::Error> {
    let rows = sqlx::query(
        "select connection_id,opened_at,closed_at,coverage_lost_at,close_reason
         from diagnostic_episodes
         where machine_id=$1
           and ((closed_at is null and coverage_lost_at is null)
                or coalesce(closed_at,coverage_lost_at) > clock_timestamp() - interval '7 days')
         order by opened_at desc,connection_id desc limit 2000",
    )
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(EpisodeRow {
                connection_id: row.try_get("connection_id")?,
                opened_at: row.try_get("opened_at")?,
                closed_at: row.try_get("closed_at")?,
                coverage_lost_at: row.try_get("coverage_lost_at")?,
                close_reason: row.try_get("close_reason")?,
            })
        })
        .collect()
}

fn excerpts(facts: &[FactRow]) -> Vec<DiagnosticsExcerptView> {
    let mut grouped: BTreeMap<&'static str, (i64, i64, Option<DateTime<Utc>>)> = BTreeMap::new();
    for fact in facts {
        let code = safe_fact_code(&fact.code);
        let entry = grouped.entry(code).or_insert((0, 0, None));
        entry.0 = entry.0.saturating_add(fact.occurrences);
        if fact.late {
            entry.1 = entry.1.saturating_add(fact.occurrences);
        }
        entry.2 = Some(match entry.2 {
            Some(at) => at.max(fact.received_at),
            None => fact.received_at,
        });
    }
    let mut rows: Vec<(String, i64, i64, Option<String>, &'static str)> = grouped
        .into_iter()
        .map(|(code, (occurrences, late, last))| {
            (
                code.to_owned(),
                occurrences,
                late,
                last.map(format_time),
                fact_explanation(code),
            )
        })
        .collect();
    rows.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(8);
    rows.into_iter()
        .map(
            |(code, occurrences, late_occurrences, last_received_at, explanation)| {
                DiagnosticsExcerptView {
                    code,
                    occurrences,
                    late_occurrences,
                    last_received_at,
                    explanation: explanation.into(),
                }
            },
        )
        .collect()
}

fn chronology(
    machine_id: Uuid,
    facts: &[FactRow],
    episodes: &[EpisodeRow],
    cursor: Option<(i64, String)>,
    limit: i64,
) -> Result<DiagnosticsChronologyView, sqlx::Error> {
    let mut entries: Vec<ChronEntry> = Vec::with_capacity(facts.len() + episodes.len() * 2);
    for fact in facts {
        let code = safe_fact_code(&fact.code);
        let observed_at = fact
            .observed_at_ms
            .filter(|ms| *ms > 0)
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| {
                crate::machine_info::sample_observed_at(None, machine_id, ms, fact.received_at)
            });
        let observed_at_ms = fact
            .observed_at_ms
            .filter(|ms| *ms > 0)
            .and_then(|ms| u64::try_from(ms).ok());
        let delay_ms = observed_at.map(|at| (fact.received_at - at).num_milliseconds());
        let inference = if fact.late {
            Some("late_from_replaced_connection")
        } else if observed_at.is_none() && observed_at_ms.is_some() {
            Some("observation_time_unreliable")
        } else if observed_at.is_none() {
            Some("observation_time_missing")
        } else if delay_ms.is_some_and(|delay| delay > 0) {
            Some("received_after_observation")
        } else {
            None
        };
        let source = if code == "watch_observed" {
            "hub_watch"
        } else {
            "worker_batch"
        };
        let certainty = if code == "watch_observed" {
            "observed"
        } else {
            "reported"
        };
        entries.push(ChronEntry {
            sort_at: fact.received_at,
            tie: tie_hash(format!("fact:{}", fact.id).as_bytes()),
            item: DiagnosticsChronologyItem {
                kind: "diagnostic_fact".into(),
                code: code.into(),
                reason: None,
                source: source.into(),
                certainty: certainty.into(),
                observed_at: observed_at.map(format_time),
                observed_at_ms,
                received_at: Some(format_time(fact.received_at)),
                delay_ms,
                occurrences: Some(fact.occurrences),
                late: fact.late,
                inference: inference.map(str::to_owned),
                explanation: fact_explanation(code).into(),
            },
        });
    }
    for episode in episodes {
        entries.push(ChronEntry {
            sort_at: episode.opened_at,
            tie: tie_hash(format!("open:{}", episode.connection_id).as_bytes()),
            item: DiagnosticsChronologyItem {
                kind: "connection_event".into(),
                code: "connection_opened".into(),
                reason: None,
                source: "hub_diagnostics".into(),
                certainty: "observed".into(),
                observed_at: Some(format_time(episode.opened_at)),
                observed_at_ms: None,
                received_at: None,
                delay_ms: None,
                occurrences: None,
                late: false,
                inference: None,
                explanation:
                    "The hub registered the diagnostics source for a connection; this is the hub observation time."
                        .into(),
            },
        });
        if let Some(closed_at) = episode.closed_at {
            let reason = safe_close_reason(episode.close_reason.as_deref().unwrap_or(""));
            entries.push(ChronEntry {
                sort_at: closed_at,
                tie: tie_hash(format!("close:{}", episode.connection_id).as_bytes()),
                item: DiagnosticsChronologyItem {
                    kind: "connection_event".into(),
                    code: "connection_closed".into(),
                    reason: Some(reason.into()),
                    source: "hub_diagnostics".into(),
                    certainty: "observed".into(),
                    observed_at: Some(format_time(closed_at)),
                    observed_at_ms: None,
                    received_at: None,
                    delay_ms: None,
                    occurrences: None,
                    late: false,
                    inference: (reason == "connection_replaced")
                        .then(|| "replacement_not_proven_disconnect".to_owned()),
                    explanation: close_explanation(reason).into(),
                },
            });
        }
        if let Some(lost_at) = episode.coverage_lost_at {
            entries.push(ChronEntry {
                sort_at: lost_at,
                tie: tie_hash(format!("lost:{}", episode.connection_id).as_bytes()),
                item: DiagnosticsChronologyItem {
                    kind: "connection_event".into(),
                    code: "coverage_lost".into(),
                    reason: None,
                    source: "hub_diagnostics".into(),
                    certainty: "unknown".into(),
                    observed_at: Some(format_time(lost_at)),
                    observed_at_ms: None,
                    received_at: None,
                    delay_ms: None,
                    occurrences: None,
                    late: false,
                    inference: Some("close_time_and_reason_unknown".into()),
                    explanation:
                        "The hub lost observation coverage for this connection (for example after a restart or skipped close); the close time and reason are unknown and this is not recorded as a disconnect."
                            .into(),
                },
            });
        }
    }
    entries.sort_by(|a, b| b.sort_at.cmp(&a.sort_at).then_with(|| b.tie.cmp(&a.tie)));
    if let Some((cursor_micros, cursor_tie)) = &cursor {
        entries.retain(|entry| {
            let micros = entry.sort_at.timestamp_micros();
            (micros, entry.tie.as_str()) < (*cursor_micros, cursor_tie.as_str())
        });
    }
    let total = entries.len();
    let take = usize::try_from(limit).unwrap_or(0).min(MAX_LIMIT as usize);
    let mut next_cursor = None;
    if total > take
        && let Some(last) = entries.get(take.saturating_sub(1))
    {
        next_cursor = Some(encode_cursor(machine_id, last.sort_at, &last.tie));
    }
    let items = entries
        .into_iter()
        .take(take)
        .map(|entry| entry.item)
        .collect();
    Ok(DiagnosticsChronologyView {
        items,
        next_cursor,
        source: "hub_database".into(),
    })
}

fn preflight(
    row: &MachineRow,
    capabilities: &DiagnosticsCapabilitiesView,
    versions: &DiagnosticsVersionsView,
    now: DateTime<Utc>,
) -> ConfigurationPreflightView {
    let report = if row.reported_at.is_some() {
        "reported"
    } else {
        "not_reported"
    };
    let cap_source = capabilities.source.clone();
    let known_caps = capabilities.source != "none";
    let mut checks = Vec::with_capacity(CHECK_SPECS.len());
    for (check, required) in CHECK_SPECS {
        let required_list: Vec<String> = required.iter().map(|cap| (*cap).to_owned()).collect();
        if *check == "remote_work" && !row.accepts_remote_work {
            checks.push(ConfigurationCheckView {
                check: (*check).into(),
                status: "does_not_apply".into(),
                reason: "owner_disabled".into(),
                required: required_list,
                missing: Vec::new(),
                source: "hub_database".into(),
                explanation:
                    "The owner has not allowed remote work on this machine; no capability check is needed."
                        .into(),
            });
            continue;
        }
        if !known_caps {
            checks.push(ConfigurationCheckView {
                check: (*check).into(),
                status: "unknown".into(),
                reason: "capabilities_unknown".into(),
                required: required_list,
                missing: Vec::new(),
                source: cap_source.clone(),
                explanation:
                    "No live connection or worker report supplies negotiated capabilities, so applicability is unknown."
                        .into(),
            });
            continue;
        }
        let missing: Vec<String> = required
            .iter()
            .filter(|cap| !capabilities.items.iter().any(|item| item.as_str() == **cap))
            .map(|cap| (*cap).to_owned())
            .collect();
        let (status, reason, explanation) = if missing.is_empty() {
            (
                "applies",
                "capability_present",
                "The negotiated capabilities include every capability required for this configuration.",
            )
        } else {
            (
                "does_not_apply",
                "capability_absent",
                "At least one required capability is absent from the negotiated capabilities.",
            )
        };
        checks.push(ConfigurationCheckView {
            check: (*check).into(),
            status: status.into(),
            reason: reason.into(),
            required: required_list,
            missing,
            source: cap_source.clone(),
            explanation: explanation.into(),
        });
    }
    let mut harnesses = Vec::new();
    if row.reported_at.is_some() {
        for component in &versions.components {
            let installed = component.status == "installed";
            harnesses.push(ConfigurationHarnessView {
                harness: component.id.clone(),
                status: if installed {
                    "applies"
                } else {
                    "does_not_apply"
                }
                .into(),
                reason: if installed { "installed" } else { "missing" }.into(),
                installed_version: component.installed_version.clone(),
                min_version: component.min_version.clone(),
                latest_version: component.latest_version.clone(),
                sandbox_unavailable: component.sandbox_unavailable,
                source: "worker_report".into(),
                explanation: if !installed {
                    "The worker report lists this component as missing on the machine."
                } else if component.sandbox_unavailable {
                    "The worker report lists this component as installed; its sandbox is unavailable in closed metadata."
                } else {
                    "The worker report lists this component as installed."
                }
                .into(),
            });
        }
    }
    ConfigurationPreflightView {
        source: "hub_metadata".into(),
        generated_at: format_time(now),
        report: report.into(),
        read_only: true,
        checks,
        harnesses,
    }
}

pub async fn machine_diagnostics(
    pool: &PgPool,
    input: ProjectionInput<'_>,
) -> Result<MachineDiagnosticsView, ProjectionError> {
    if !(1..=MAX_LIMIT).contains(&input.limit) {
        return Err(ProjectionError::InvalidLimit);
    }
    let cursor = input
        .cursor
        .map(|cursor| decode_cursor(input.machine_id, cursor).ok_or(ProjectionError::InvalidCursor))
        .transpose()?;
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let row = read_machine(&mut tx, input.owner_id, input.machine_id).await?;
    let versions = versions(&mut tx, input.machine_id, &row).await?;
    let evidence = input
        .registry
        .and_then(|registry| registry.diagnostics_evidence(input.machine_id));
    let capabilities = capabilities(evidence.as_ref(), &row);
    let facts = read_facts(&mut tx, input.machine_id).await?;
    let episodes = read_episodes(&mut tx, input.machine_id).await?;
    let connection = connection(&row, input.registry.is_some(), evidence.as_ref(), &episodes);
    let journals = journals(&mut tx, input.machine_id, &row).await?;
    let metrics = metrics(
        &mut tx,
        input.machine_id,
        input.now,
        input.stale_after.unwrap_or(STALE_AFTER_FALLBACK),
    )
    .await?;
    let heartbeat = heartbeat(evidence.as_ref());
    let mut sync = sync(&mut tx, input.machine_id).await?;
    sync.gap_occurrences = facts
        .iter()
        .filter(|fact| fact.code == "gap")
        .fold(0_i64, |total, fact| total.saturating_add(fact.occurrences));
    let excerpts = excerpts(&facts);
    let chronology = chronology(input.machine_id, &facts, &episodes, cursor, input.limit)?;
    let configuration = preflight(&row, &capabilities, &versions, input.now);
    tx.commit().await?;
    Ok(MachineDiagnosticsView {
        generated_at: format_time(input.now),
        machine: DiagnosticsMachineView {
            id: input.machine_id,
            role: safe_role(&row.role),
        },
        versions,
        capabilities,
        connection,
        journals,
        metrics,
        heartbeat,
        sync,
        excerpts,
        chronology,
        configuration,
    })
}
