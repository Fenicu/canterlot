//! Безопасная проекция чтения `go_profiles` для `settings.read`: видимые
//! владельцу аккаунты, источники, потребители, окна, сохранённые права и
//! сохранённые нативные разрешения. Только чтение в снимке вызывающего.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::SecondsFormat;
use serde_json::Map;
use sqlx::PgConnection;
use uuid::Uuid;

use super::*;
use crate::{
    go_native_approval::choices::{GoNativeChoice, GoNativeChoiceStatus},
    go_native_approval::owner::{LiveNativePair, LivePairStatus, StoredNativeProfile},
    go_sources::{
        self, GoAccountBlockerView, GoAccountEvidenceView, GoAccountView, GoAccountWindowsView,
        GoPairLifecycleMode, GoPollFailureView, GoSourcesError, GoWindowStatusView, GoWindowView,
    },
    session::CAPABILITY_GO_NATIVE_CATALOG_V1,
};

const TITLE: &str = "Профили и выбор Go";
const DESCRIPTION: &str = "Обзор аккаунтов, профилей, источников, лимитов и сохранённых прав OpenCode Go без записи и запуска";
const NOTICE: &str = "Read-only projection. Saved permissions are not live grants; native live readiness is unknown where release gates are unavailable. Nothing is changed or launched.";
const MAX_MACHINE_NAME_CHARS: usize = 80;
const MAX_BLOCKER_CODES: usize = 16;

fn wire_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn live_status_value(reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({"known": false, "reason": reason}),
        None => json!({"known": true, "reason": null}),
    }
}

fn paid_readiness_value(live_reason: Option<&str>) -> Value {
    json!({
        "known": false,
        "reason": live_reason.unwrap_or("paid_readiness_not_established"),
    })
}

#[cfg(test)]
fn native_live() -> Value {
    live_status_value(Some("release_gate_unavailable"))
}

const CHOICE_STATUS_KEYS: [&str; 6] = [
    "unsupported",
    "source_unavailable",
    "unapproved",
    "awaiting_measurement",
    "measured",
    "known_free",
];

fn choice_status_key(status: GoNativeChoiceStatus) -> &'static str {
    match status {
        GoNativeChoiceStatus::Unsupported => "unsupported",
        GoNativeChoiceStatus::SourceUnavailable => "source_unavailable",
        GoNativeChoiceStatus::Unapproved => "unapproved",
        GoNativeChoiceStatus::AwaitingMeasurement => "awaiting_measurement",
        GoNativeChoiceStatus::Measured => "measured",
        GoNativeChoiceStatus::KnownFree => "known_free",
    }
}

#[derive(Clone)]
struct LiveMachineFacts {
    catalog_ready: bool,
    choice_eligible: bool,
    start_ready: bool,
    choice_labels: BTreeSet<String>,
}

struct LiveContextSnapshot {
    digest: String,
    machines: BTreeMap<Uuid, LiveMachineFacts>,
}

async fn live_context_snapshot(
    conn: &mut PgConnection,
    context: &ToolContext,
    owner_machines: &BTreeSet<Uuid>,
    owner: Uuid,
    restore: Uuid,
) -> Result<LiveContextSnapshot, sqlx::Error> {
    let mut machines: Vec<Uuid> = context
        .registry
        .machines_with_capability(CAPABILITY_GO_NATIVE_CATALOG_V1)
        .into_iter()
        .filter(|machine| owner_machines.contains(machine))
        .collect();
    machines.sort_unstable();
    let mut details = Vec::with_capacity(machines.len());
    let mut live_machines = BTreeMap::new();
    for machine in machines {
        let facts = crate::go_native_approval::choices::machine_choice_facts_in_tx(
            conn,
            &context.registry,
            owner,
            restore,
            machine,
        )
        .await?;
        if let Some(catalog) = facts.catalog.as_ref() {
            let choice_labels: BTreeSet<String> = catalog
                .catalog
                .entries
                .iter()
                .map(|entry| entry.usage_source.clone())
                .collect();
            details.push(json!({
                "machine": machine,
                "connection": facts.connection,
                "incarnation": catalog.incarnation,
                "report_generation": catalog.report_generation,
                "start_data": facts.start_data,
                "credential_eligible": facts.credential_eligible,
                "supported": facts.supported,
                "choice_labels": &choice_labels,
            }));
            live_machines.insert(
                machine,
                LiveMachineFacts {
                    catalog_ready: true,
                    choice_eligible: facts.credential_eligible,
                    start_ready: facts.start_data.is_some(),
                    choice_labels,
                },
            );
        } else {
            details.push(json!({
                "machine": machine,
                "connection": facts.connection,
            }));
            live_machines.insert(
                machine,
                LiveMachineFacts {
                    catalog_ready: false,
                    choice_eligible: false,
                    start_ready: false,
                    choice_labels: BTreeSet::new(),
                },
            );
        }
    }
    Ok(LiveContextSnapshot {
        digest: items_fingerprint(&[Value::Array(details)]),
        machines: live_machines,
    })
}

#[derive(Clone, Copy)]
enum LiveMode {
    Unknown {
        reason: &'static str,
        context_restore: Option<Uuid>,
    },
    Live {
        restore: Uuid,
    },
}

struct LiveProjection<'a> {
    reason: Option<&'static str>,
    pairs: &'a [LiveNativePair],
    choices: &'a [GoNativeChoice],
    machines: Option<&'a BTreeMap<Uuid, LiveMachineFacts>>,
}

fn profile_live(profile: &StoredNativeProfile, live: &LiveProjection<'_>) -> Value {
    if let Some(reason) = live.reason {
        return json!({
            "known": false,
            "preview_available": null,
            "reason": reason,
        });
    }
    let matches: Vec<&LiveNativePair> = live
        .pairs
        .iter()
        .filter(|pair| {
            pair.machine_id == profile.machine_id
                && pair.harness == profile.harness
                && pair.profile == profile.profile
                && pair.usage_source == profile.usage_source
                && pair.generation == profile.generation
                && pair.account_revision == profile.account_revision
                && pair.source_profile_id == profile.source_profile_id
                && pair.source_binding_revision == profile.source_binding_revision
                && pair.state == profile.state
        })
        .collect();
    match matches.as_slice() {
        [pair] => match pair.live {
            LivePairStatus::Available => json!({
                "known": true,
                "preview_available": true,
                "reason": null,
            }),
            LivePairStatus::Unavailable(reason) => json!({
                "known": true,
                "preview_available": false,
                "reason": reason,
            }),
            LivePairStatus::Unknown(reason) => json!({
                "known": false,
                "preview_available": null,
                "reason": reason,
            }),
        },
        [] => json!({
            "known": false,
            "preview_available": null,
            "reason": "live_profile_unavailable",
        }),
        _ => json!({
            "known": false,
            "preview_available": null,
            "reason": "live_profile_ambiguous",
        }),
    }
}

fn choice_status_value(
    account: &str,
    machines: &BTreeSet<Uuid>,
    live: &LiveProjection<'_>,
) -> Value {
    if let Some(reason) = live.reason {
        return json!({"known": false, "reason": reason});
    }
    let Some(live_machines) = live.machines else {
        return json!({"known": false, "reason": "live_catalog_unavailable"});
    };
    let mut relevant = machines.clone();
    for choice in live.choices.iter().filter(|choice| choice.label == account) {
        relevant.insert(choice.machine_id);
    }
    for (machine, facts) in live_machines {
        if facts.choice_labels.contains(account) {
            relevant.insert(*machine);
        }
    }
    if relevant.is_empty() {
        return json!({"known": false, "reason": "choice_evidence_unavailable"});
    }
    for machine in &relevant {
        let Some(facts) = live_machines.get(machine) else {
            return json!({"known": false, "reason": "live_catalog_unavailable"});
        };
        if !facts.catalog_ready {
            return json!({"known": false, "reason": "live_catalog_unavailable"});
        }
        if !facts.choice_eligible {
            return json!({"known": false, "reason": "choice_inventory_unavailable"});
        }
        // Без текущего Start Data допустимы только не зависящие от него статусы;
        // положительные строки могли остаться от промежуточного подключения Data.
        if !facts.start_ready
            && live.choices.iter().any(|choice| {
                choice.label == account
                    && choice.machine_id == *machine
                    && !matches!(
                        choice.status,
                        GoNativeChoiceStatus::Unsupported | GoNativeChoiceStatus::SourceUnavailable
                    )
            })
        {
            return json!({"known": false, "reason": "choice_inventory_unavailable"});
        }
    }
    let mut entries: BTreeMap<&'static str, u64> =
        CHOICE_STATUS_KEYS.iter().map(|key| (*key, 0)).collect();
    let mut models: BTreeMap<&'static str, BTreeSet<(Uuid, String, String)>> = CHOICE_STATUS_KEYS
        .iter()
        .map(|key| (*key, BTreeSet::new()))
        .collect();
    let mut all_models: BTreeSet<(Uuid, String, String)> = BTreeSet::new();
    for choice in live.choices.iter().filter(|choice| choice.label == account) {
        let key = choice_status_key(choice.status);
        *entries.entry(key).or_insert(0) += 1;
        let model = (
            choice.machine_id,
            choice.harness.clone(),
            choice.model.clone(),
        );
        models.entry(key).or_default().insert(model.clone());
        all_models.insert(model);
    }
    let entries_json: Map<String, Value> = entries
        .iter()
        .map(|(key, count)| ((*key).to_owned(), json!(count)))
        .collect();
    let models_json: Map<String, Value> = models
        .iter()
        .map(|(key, set)| ((*key).to_owned(), json!(set.len())))
        .collect();
    let entries_total: u64 = entries.values().sum();
    let models_total = all_models.len();
    json!({
        "known": true,
        "reason": null,
        "entries": entries_json,
        "models": models_json,
        "entries_total": entries_total,
        "models_total": models_total,
    })
}

fn path_like(value: &str) -> bool {
    value.contains('/')
        || value.contains('\\')
        || value == "."
        || value == ".."
        || value.contains("..")
        || value.starts_with('~')
}

pub(super) fn safe_name(value: &str) -> Option<String> {
    if !value.is_empty()
        && value.chars().count() <= MAX_MACHINE_NAME_CHARS
        && !value.chars().any(char::is_control)
        && !path_like(value)
        && crate::memory::secrets::scan(value).is_none()
    {
        Some(value.to_owned())
    } else {
        None
    }
}

pub(super) fn safe_label(value: &str, max_chars: usize) -> Option<String> {
    if !value.is_empty()
        && value.chars().count() <= max_chars
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && !path_like(value)
        && crate::memory::secrets::scan(value).is_none()
    {
        Some(value.to_owned())
    } else {
        None
    }
}

fn source_state(value: &str) -> &'static str {
    match value {
        "ready" => "ready",
        "missing" => "missing",
        "changed" => "changed",
        "linked" => "linked",
        "overpermissive" => "overpermissive",
        "invalid" => "invalid",
        _ => "unknown",
    }
}

fn catalog_state(value: &str) -> &'static str {
    match value {
        "ready" => "ready",
        "missing" => "missing",
        "stale" => "stale",
        "uncertain" => "uncertain",
        "unsupported" => "unsupported",
        _ => "unknown",
    }
}

fn native_state(value: &str) -> &'static str {
    match value {
        "ready" => "ready",
        "uncertain" => "uncertain",
        "invalid" => "invalid",
        _ => "unknown",
    }
}

fn origin_name(value: Option<&str>) -> Option<&'static str> {
    match value {
        Some("converted") => Some("converted"),
        Some("fresh") => Some("fresh"),
        _ => None,
    }
}

fn status_name(status: go_sources::GoAccountStatus) -> &'static str {
    match status {
        go_sources::GoAccountStatus::Ready => "ready",
        go_sources::GoAccountStatus::Conflicted => "conflicted",
        go_sources::GoAccountStatus::Missing => "missing",
        go_sources::GoAccountStatus::Stale => "stale",
    }
}

fn evidence_name(evidence: GoAccountEvidenceView) -> &'static str {
    match evidence {
        GoAccountEvidenceView::None => "none",
        GoAccountEvidenceView::Trial => "trial",
        GoAccountEvidenceView::Published => "published",
    }
}

fn failure_name(failure: Option<&GoPollFailureView>) -> Option<&'static str> {
    Some(match failure? {
        GoPollFailureView::NoKey => "no_key",
        GoPollFailureView::Unauthorized => "unauthorized",
        GoPollFailureView::AccessNotConfirmed => "access_not_confirmed",
        GoPollFailureView::RateLimited => "rate_limited",
        GoPollFailureView::Unavailable => "unavailable",
        GoPollFailureView::InvalidResponse => "invalid_response",
        GoPollFailureView::BindingConflict => "binding_conflict",
    })
}

fn blocker_code(code: &str) -> String {
    if !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        code.to_owned()
    } else {
        "other".to_owned()
    }
}

fn next_steps(
    blockers: &[GoAccountBlockerView],
    evidence: &str,
    lifecycle: &crate::go_sources::GoPairLifecycleView,
) -> Vec<String> {
    let needs_resolution = blockers.iter().any(|blocker| {
        matches!(
            blocker.code.as_str(),
            "legacy_source_conflict"
                | "legacy_scope_conflict"
                | "source_conflict"
                | "source_mismatch"
                | "source_not_ready"
                | "source_missing"
                | "polling_machine_conflict"
                | "polling_machine_missing"
        )
    });
    let legacy_fresh = lifecycle.mode == GoPairLifecycleMode::Legacy
        && lifecycle.origin.as_deref() == Some("fresh");
    let recovery_shape = legacy_fresh && lifecycle.polling_machine_id.is_none();
    let prerequisite_blocked = blockers.iter().any(|blocker| {
        matches!(
            blocker.code.as_str(),
            "snapshot_missing" | "snapshot_stale" | "catalog_missing" | "catalog_stale"
        )
    });
    // Откатанная свежая пара не регистрируется заново и не переводится как
    // прежний вход: её дальнейший путь определяет только предпросмотр
    // восстановления, а до снятия общих препятствий шаг не обещает готовность.
    let lifecycle_step = if recovery_shape {
        (!prerequisite_blocked).then_some("preview_recovery")
    } else if legacy_fresh {
        Some("check_pair_lifecycle")
    } else {
        Some("register_named_pair")
    };
    let mut steps = std::collections::BTreeSet::new();
    if evidence == "trial" && !needs_resolution {
        if let Some(step) = lifecycle_step {
            steps.insert(step);
        }
    }
    for blocker in blockers {
        let step = match blocker.code.as_str() {
            "pair_not_named" if !needs_resolution => match lifecycle_step {
                Some(step) => step,
                None => continue,
            },
            "pair_not_named" => continue,
            "snapshot_missing" | "snapshot_stale" => "wait_for_fresh_measurement",
            "source_missing" | "source_not_ready" | "source_conflict" | "source_mismatch" => {
                "fix_source_declaration"
            }
            "catalog_missing" | "catalog_stale" => "wait_for_ready_catalog",
            "polling_machine_conflict"
            | "polling_machine_missing"
            | "legacy_scope_conflict"
            | "legacy_source_conflict" => "check_pair_lifecycle",
            _ => continue,
        };
        steps.insert(step);
    }
    steps.into_iter().map(str::to_owned).collect()
}

fn window_view(window: &GoWindowView, now: DateTime<Utc>, fresh: bool) -> Value {
    let resets = window.resets_at.as_deref().and_then(parse_time);
    let historical = !fresh || resets.is_none_or(|at| at <= now);
    json!({
        "used_permille": window.used_permille,
        "resets_at": window.resets_at,
        "observed_at": window.observed_at,
        "status": match window.status {
            Some(GoWindowStatusView::Ok) => Some("ok"),
            Some(GoWindowStatusView::RateLimited) => Some("rate_limited"),
            None => None,
        },
        "historical": historical,
    })
}

fn windows_view(windows: Option<&GoAccountWindowsView>, now: DateTime<Utc>, fresh: bool) -> Value {
    match windows {
        Some(windows) => json!({
            "five_hour": windows.five_hour.as_ref().map(|window| window_view(window, now, fresh)),
            "weekly": windows.weekly.as_ref().map(|window| window_view(window, now, fresh)),
            "monthly": windows.monthly.as_ref().map(|window| window_view(window, now, fresh)),
        }),
        None => Value::Null,
    }
}

fn profile_for(
    native: &[StoredNativeProfile],
    account: &str,
    machine_id: Uuid,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
    harness: Option<&str>,
) -> Option<String> {
    let mut matches = native.iter().filter(|profile| {
        profile.usage_source.as_str() == account
            && profile.machine_id == machine_id
            && profile.source_profile_id == source_profile_id
            && profile.source_binding_revision == source_binding_revision
            && profile.account_revision == account_revision
            && harness.is_none_or(|harness| profile.harness.as_str() == harness)
    });
    let first = matches.next()?;
    if matches.all(|profile| profile.profile == first.profile) {
        Some(first.profile.clone())
    } else {
        None
    }
}

fn project_account(
    account: &GoAccountView,
    native: &[StoredNativeProfile],
    live: &LiveProjection<'_>,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Value {
    let evidence = evidence_name(account.evidence);
    let poll = &account.poll;
    let observed = poll.started_at.as_deref().and_then(parse_time);
    let future = observed.is_some_and(|at| at > now);
    let max_age = crate::quota_lifecycle::snapshot_max_age(limits);
    let age_fresh = observed.is_some_and(|at| {
        !future && !go_sources::subscription_readings::reading_is_stale(at, now, max_age)
    });
    let fresh = age_fresh && !poll.last_good_retained;
    let age_seconds = observed.and_then(|at| {
        if at <= now {
            Some(now.signed_duration_since(at).num_seconds().max(0))
        } else {
            None
        }
    });
    let windows = windows_view(account.windows.as_ref(), now, fresh);

    let sources: Vec<Value> = account
        .sources
        .iter()
        .map(|source| {
            json!({
                "machine_id": source.machine_id,
                "machine_name": safe_name(&source.machine_name),
                "profile": profile_for(
                    native,
                    &account.account,
                    source.machine_id,
                    source.profile_id,
                    source.binding_revision,
                    source.account_revision,
                    None,
                ),
                "source_state": source_state(&source.source_state),
                "account_revision": source.account_revision,
            })
        })
        .collect();

    let consumers: Vec<Value> = account
        .consumers
        .iter()
        .map(|consumer| {
            json!({
                "machine_id": consumer.machine_id,
                "machine_name": safe_name(&consumer.machine_name),
                "harness": safe_label(&consumer.harness, 40).unwrap_or_else(|| "unknown".to_owned()),
                "profile": profile_for(
                    native,
                    &account.account,
                    consumer.machine_id,
                    consumer.profile_id,
                    consumer.binding_revision,
                    consumer.account_revision,
                    Some(&consumer.harness),
                ),
                "catalog_state": catalog_state(&consumer.catalog_state),
                "catalog_generation": consumer.catalog_generation,
                "account_revision": consumer.account_revision,
                "models_count": if consumer.catalog_state == "ready" {
                    Some(consumer.models.len())
                } else {
                    None
                },
            })
        })
        .collect();

    let profiles: Vec<Value> = native
        .iter()
        .filter(|profile| profile.usage_source == account.account)
        .map(|profile| {
            json!({
                "profile": profile.profile,
                "machine_id": profile.machine_id,
                "machine_name": safe_name(&profile.machine_name),
                "harness": safe_label(&profile.harness, 40).unwrap_or_else(|| "unknown".to_owned()),
                "usage_source": profile.usage_source,
                "state": native_state(&profile.state),
                "generation": profile.generation,
                "account_revision": profile.account_revision,
                "native_grants": {
                    "approved": profile.approved,
                    "delegates_allowed": profile.delegates_allowed,
                    "owner_auto_allowed": profile.owner_auto_allowed,
                    "delegate_auto_allowed": profile.delegate_auto_allowed,
                    "delegation_revision": profile.delegation_revision,
                    "auto_revision": profile.auto_revision,
                    "live": live_status_value(live.reason),
                },
                "live": profile_live(profile, live),
            })
        })
        .collect();

    let legacy_scopes: Vec<Value> = account
        .legacy_scopes
        .iter()
        .map(|scope| {
            json!({
                "machine_id": scope.machine_id,
                "machine_name": scope.machine_name.as_deref().and_then(safe_name),
                "harness": safe_label(&scope.harness, 40).unwrap_or_else(|| "unknown".to_owned()),
            })
        })
        .collect();

    let blockers: Vec<Value> = account
        .blockers
        .iter()
        .map(|blocker| {
            let mut out = Map::new();
            out.insert("code".to_owned(), json!(blocker_code(&blocker.code)));
            if let Some(machine_id) = blocker.machine_id {
                out.insert("machine_id".to_owned(), json!(machine_id));
            }
            if let Some(harness) = blocker.harness.as_deref().and_then(|h| safe_label(h, 40)) {
                out.insert("harness".to_owned(), json!(harness));
            }
            Value::Object(out)
        })
        .collect();

    let totals = json!({
        "sources": sources.len(),
        "consumers": consumers.len(),
        "profiles": profiles.len(),
        "legacy_scopes": legacy_scopes.len(),
        "blockers": blockers.len(),
    });
    let mut account_machines = BTreeSet::new();
    for source in &account.sources {
        account_machines.insert(source.machine_id);
    }
    for consumer in &account.consumers {
        account_machines.insert(consumer.machine_id);
    }
    for scope in &account.legacy_scopes {
        account_machines.insert(scope.machine_id);
    }
    if let Some(machine) = account.lifecycle.polling_machine_id {
        account_machines.insert(machine);
    }
    for profile in native
        .iter()
        .filter(|profile| profile.usage_source == account.account)
    {
        account_machines.insert(profile.machine_id);
    }
    let choice_status = choice_status_value(&account.account, &account_machines, live);

    json!({
        "account": account.account,
        "status": status_name(account.status),
        "evidence": evidence,
        "measurement": {
            "fresh": fresh,
            "observed_at": poll.started_at,
            "age_seconds": age_seconds,
        },
        "paid_readiness": paid_readiness_value(live.reason),
        "choice_status": choice_status,
        "managed_permissions": {
            "auto_enabled": account.permissions.auto_enabled,
            "delegates_allowed": account.permissions.delegates_allowed,
            "revision": account.permissions.revision,
        },
        "lifecycle": {
            "mode": match account.lifecycle.mode {
                GoPairLifecycleMode::Legacy => "legacy",
                GoPairLifecycleMode::Named => "named",
            },
            "origin": origin_name(account.lifecycle.origin.as_deref()),
            "polling_machine_id": account.lifecycle.polling_machine_id,
            "polling_machine_name": account
                .lifecycle
                .polling_machine_name
                .as_deref()
                .and_then(safe_name),
            "converted_at": account.lifecycle.converted_at,
            "updated_at": account.lifecycle.updated_at,
        },
        "sources": sources,
        "consumers": consumers,
        "profiles": profiles,
        "legacy_scopes": legacy_scopes,
        "windows": windows,
        "poll": {
            "started_at": poll.started_at,
            "fetched_at": poll.fetched_at,
            "received_at": poll.received_at,
            "age_seconds": age_seconds,
            "last_failure_at": poll.last_failure_at,
            "last_failure": failure_name(poll.last_failure.as_ref()),
            "retry_after_seconds": poll.retry_after_seconds,
            "in_flight": poll.in_flight,
            "last_good_retained": poll.last_good_retained,
        },
        "blockers": blockers,
        "next_steps": next_steps(&account.blockers, evidence, &account.lifecycle),
        "incomplete": [],
        "totals": totals,
    })
}

/// Отпечаток видимого состояния без выводимых из времени возраста и свежести.
fn stable_account(mut detail: Value) -> Value {
    if let Some(object) = detail.as_object_mut() {
        let stable_blockers: Vec<Value> = object
            .get("blockers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|blocker| blocker["code"] != "snapshot_stale")
            .cloned()
            .collect();
        for key in [
            "status",
            "measurement",
            "next_steps",
            "incomplete",
            "totals",
        ] {
            object.remove(key);
        }
        object.insert("blockers".to_owned(), Value::Array(stable_blockers));
        if let Some(poll) = object.get_mut("poll").and_then(Value::as_object_mut) {
            poll.remove("age_seconds");
        }
        if let Some(windows) = object.get_mut("windows").and_then(Value::as_object_mut) {
            for window in windows.values_mut() {
                if let Some(window) = window.as_object_mut() {
                    window.remove("historical");
                }
            }
        }
    }
    detail
}

fn summary_from(detail: &Value, native_live_status: &Value) -> Value {
    let mut blocker_codes: Vec<String> = detail["blockers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|blocker| blocker["code"].as_str().map(str::to_owned))
        .collect();
    let mut incomplete: Vec<String> = detail["incomplete"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if blocker_codes.len() > MAX_BLOCKER_CODES {
        blocker_codes.truncate(MAX_BLOCKER_CODES);
        incomplete.push("blocker_codes_truncated".to_owned());
    }
    let profiles: &[Value] = match detail["profiles"].as_array() {
        Some(items) => items.as_slice(),
        None => &[],
    };
    let count_flag = |flag: &str| {
        profiles
            .iter()
            .filter(|profile| profile["native_grants"][flag] == json!(true))
            .count()
    };
    let mut available = 0_u64;
    let mut unavailable = 0_u64;
    let mut unknown = 0_u64;
    for profile in profiles {
        let live = &profile["live"];
        if live["known"] == json!(false) {
            unknown += 1;
        } else if live["preview_available"] == json!(true) {
            available += 1;
        } else {
            unavailable += 1;
        }
    }
    let live_profiles = json!({
        "available": available,
        "unavailable": unavailable,
        "unknown": unknown,
    });
    json!({
        "account": detail["account"],
        "status": detail["status"],
        "evidence": detail["evidence"],
        "measurement": detail["measurement"],
        "paid_readiness": detail["paid_readiness"],
        "choice_status": detail["choice_status"],
        "live_profiles": live_profiles,
        "managed_permissions": detail["managed_permissions"],
        "native_grants": {
            "profiles": detail["totals"]["profiles"],
            "approved": count_flag("approved"),
            "delegates_allowed": count_flag("delegates_allowed"),
            "owner_auto_allowed": count_flag("owner_auto_allowed"),
            "delegate_auto_allowed": count_flag("delegate_auto_allowed"),
            "live": native_live_status,
        },
        "lifecycle": {
            "mode": detail["lifecycle"]["mode"],
            "origin": detail["lifecycle"]["origin"],
            "polling_machine_id": detail["lifecycle"]["polling_machine_id"],
            "polling_machine_name": detail["lifecycle"]["polling_machine_name"],
        },
        "counts": detail["totals"],
        "blocker_codes": blocker_codes,
        "next_steps": detail["next_steps"],
        "incomplete": incomplete,
    })
}

#[derive(Clone, Copy)]
struct Caps {
    sources: usize,
    consumers: usize,
    profiles: usize,
    legacy_scopes: usize,
    blockers: usize,
}

fn cap_array(value: &mut Value, key: &str, cap: usize, flag: &str, flags: &mut Vec<String>) {
    let Some(items) = value.get_mut(key).and_then(Value::as_array_mut) else {
        return;
    };
    if items.len() > cap {
        items.truncate(cap);
        flags.push(flag.to_owned());
    }
}

fn capped_detail(full: &Value, caps: Caps) -> Value {
    let mut out = full.clone();
    let mut flags = Vec::new();
    cap_array(
        &mut out,
        "sources",
        caps.sources,
        "sources_truncated",
        &mut flags,
    );
    cap_array(
        &mut out,
        "consumers",
        caps.consumers,
        "consumers_truncated",
        &mut flags,
    );
    cap_array(
        &mut out,
        "profiles",
        caps.profiles,
        "profiles_truncated",
        &mut flags,
    );
    cap_array(
        &mut out,
        "legacy_scopes",
        caps.legacy_scopes,
        "legacy_scopes_truncated",
        &mut flags,
    );
    cap_array(
        &mut out,
        "blockers",
        caps.blockers,
        "blockers_truncated",
        &mut flags,
    );
    out["incomplete"] = json!(flags);
    out
}

fn detail_answer(now: DateTime<Utc>, detail: Value, native_live_status: &Value) -> Value {
    let complete = detail["incomplete"].as_array().is_some_and(Vec::is_empty);
    let mut answer = base_response(now);
    answer["value"] = json!({
        "account": detail,
        "native_live": native_live_status,
    });
    answer["value_complete"] = json!(complete);
    answer
}

fn render_detail_answer(
    now: DateTime<Utc>,
    full: &Value,
    native_live_status: &Value,
) -> Result<Value, ToolError> {
    let mut caps = Caps {
        sources: 16,
        consumers: 32,
        profiles: 16,
        legacy_scopes: 32,
        blockers: 32,
    };
    loop {
        let detail = capped_detail(full, caps);
        let answer = detail_answer(now, detail, native_live_status);
        if wire_len(&answer)? <= MAX_SETTINGS_PAGE_BYTES {
            return Ok(answer);
        }
        if caps.sources == 1
            && caps.consumers == 1
            && caps.profiles == 1
            && caps.legacy_scopes == 1
            && caps.blockers == 1
        {
            break;
        }
        caps.sources = (caps.sources / 2).max(1);
        caps.consumers = (caps.consumers / 2).max(1);
        caps.profiles = (caps.profiles / 2).max(1);
        caps.legacy_scopes = (caps.legacy_scopes / 2).max(1);
        caps.blockers = (caps.blockers / 2).max(1);
    }
    let mut fallback = full.clone();
    let mut flags = Vec::new();
    for (key, flag) in [
        ("sources", "sources_truncated"),
        ("consumers", "consumers_truncated"),
        ("profiles", "profiles_truncated"),
        ("legacy_scopes", "legacy_scopes_truncated"),
        ("blockers", "blockers_truncated"),
    ] {
        if full[key].as_array().is_some_and(|items| !items.is_empty()) {
            flags.push(flag.to_owned());
        }
        fallback[key] = json!([]);
    }
    flags.push("detail_too_large".to_owned());
    flags.sort();
    flags.dedup();
    fallback["incomplete"] = json!(flags);
    let answer = detail_answer(now, fallback, native_live_status);
    if wire_len(&answer)? <= MAX_SETTINGS_PAGE_BYTES {
        return Ok(answer);
    }
    let compact = json!({
        "account": full["account"],
        "status": full["status"],
        "evidence": full["evidence"],
        "paid_readiness": full["paid_readiness"],
        "managed_permissions": full["managed_permissions"],
        "sources": [],
        "consumers": [],
        "profiles": [],
        "legacy_scopes": [],
        "blockers": [],
        "next_steps": [],
        "incomplete": ["detail_too_large"],
        "totals": full["totals"],
    });
    let answer = detail_answer(now, compact, native_live_status);
    if wire_len(&answer)? <= MAX_SETTINGS_PAGE_BYTES {
        return Ok(answer);
    }
    let minimal = json!({
        "account": full["account"],
        "incomplete": ["detail_too_large"],
    });
    let answer = detail_answer(now, minimal, native_live_status);
    if wire_len(&answer)? <= MAX_SETTINGS_PAGE_BYTES {
        Ok(answer)
    } else {
        Err(ToolError::with_message(
            ToolErrorCode::Internal,
            "go_profiles_detail_unavailable",
        ))
    }
}
fn base_response(now: DateTime<Utc>) -> Value {
    let observed = wire_time(now);
    json!({
        "setting": "go_profiles",
        "title": TITLE,
        "description": DESCRIPTION,
        "family": "limits",
        "family_title": "Лимиты",
        "scope": "owner",
        "effect": "live_read_only",
        "actions": ["read"],
        "form_version": 1,
        "revision": 0,
        "source": "live",
        "observed_at": observed.clone(),
        "saved": null,
        "effective": null,
        "provenance": {
            "source": "live",
            "saved": false,
            "defaulted": false,
            "scope": "owner",
            "observed_at": observed,
            "basis": "go_profiles_live_projection",
            "default_name": null,
            "effective_basis": "read_only_projection",
        },
        "selected": null,
        "next_cursor": null,
        "read_proof": null,
        "notice": NOTICE,
    })
}

fn list_response(
    now: DateTime<Utc>,
    items: &[Value],
    limit: usize,
    total: usize,
    has_more: bool,
    next_cursor: Value,
    native_live_status: &Value,
) -> Value {
    let mut answer = base_response(now);
    answer["value"] = json!({
        "accounts": items,
        "native_live": native_live_status,
        "incomplete": [],
    });
    answer["value_complete"] = json!(!has_more);
    answer["next_cursor"] = next_cursor.clone();
    answer["page"] = json!({
        "limit": limit,
        "count": items.len(),
        "total": total,
        "has_more": has_more,
        "next_cursor": next_cursor,
    });
    answer
}

fn too_large_page(
    now: DateTime<Utc>,
    limit: usize,
    total: usize,
    serialized_bytes: usize,
    native_live_status: &Value,
) -> Value {
    let mut answer = base_response(now);
    answer["value"] = json!({
        "accounts": [],
        "native_live": native_live_status,
        "incomplete": ["page_too_large"],
        "too_large": {
            "serialized_bytes": serialized_bytes,
            "page_limit_bytes": MAX_SETTINGS_PAGE_BYTES,
        },
    });
    answer["value_complete"] = json!(false);
    answer["next_cursor"] = Value::Null;
    answer["page"] = json!({
        "limit": limit,
        "count": 0,
        "total": total,
        "has_more": true,
        "next_cursor": null,
    });
    answer
}

fn map_inventory_error(error: GoSourcesError) -> ToolError {
    match error {
        GoSourcesError::Db(error) => error.into(),
        _ => ToolError::with_message(ToolErrorCode::Internal, "go_profiles_unavailable"),
    }
}

async fn owner_machine_ids(
    conn: &mut PgConnection,
    owner: Uuid,
) -> Result<BTreeSet<Uuid>, sqlx::Error> {
    Ok(
        sqlx::query_scalar("select id from machines where owner_id=$1")
            .bind(owner)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect(),
    )
}

fn map_approval_error(error: crate::go_native_approval::ApprovalError) -> ToolError {
    match error {
        crate::go_native_approval::ApprovalError::Db(error) => error.into(),
    }
}

pub(super) async fn read_go_profiles(
    context: &ToolContext,
    caller: &Caller,
    args: SettingReadArgs,
    conn: &mut PgConnection,
    go_live: Option<GoLiveReadContext>,
) -> Result<Value, ToolError> {
    let role = current_role(conn, caller).await?;
    if !role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "go_profiles is available only to a live root session with owner settings proposal authority",
        ));
    }
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    let requested_limit = match args.limit {
        Some(value) if (1..=MAX_SETTINGS_PAGE as i64).contains(&value) => Some(value as usize),
        Some(_) => return Err(invalid("limit must be between 1 and 50")),
        None => None,
    };
    let now = observed_at(conn).await?;
    let restore = restore_generation(conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => not_found(),
            error => error.into(),
        })?;

    let live_mode = match go_live {
        None => LiveMode::Unknown {
            reason: "release_gate_unavailable",
            context_restore: None,
        },
        Some(live) if !live.enabled => LiveMode::Unknown {
            reason: "gate_disabled",
            context_restore: Some(live.restore_generation),
        },
        Some(live) if live.restore_generation != restore => LiveMode::Unknown {
            reason: "restore_mismatch",
            context_restore: Some(live.restore_generation),
        },
        Some(live) => LiveMode::Live {
            restore: live.restore_generation,
        },
    };
    let owner_machines = owner_machine_ids(conn, caller.owner_id).await?;
    let before = match live_mode {
        LiveMode::Live {
            restore: live_restore,
        } => Some(
            live_context_snapshot(
                conn,
                context,
                &owner_machines,
                caller.owner_id,
                live_restore,
            )
            .await?,
        ),
        LiveMode::Unknown { .. } => None,
    };
    let native_arg = match live_mode {
        LiveMode::Live {
            restore: live_restore,
        } => Some((&context.registry, live_restore)),
        LiveMode::Unknown { .. } => None,
    };
    let mut inventory = go_sources::inventory_in_tx(
        conn,
        native_arg,
        caller.owner_id,
        now,
        context.limits.as_ref(),
    )
    .await
    .map_err(map_inventory_error)?;
    let inventory_choices = inventory.native_choices.take();
    let native =
        crate::go_native_approval::owner::stored_profiles_in_tx(conn, caller.owner_id, restore)
            .await?;
    let live_pairs = match live_mode {
        LiveMode::Live {
            restore: live_restore,
        } => Some(
            crate::go_native_approval::owner::live_pairs_in_tx(
                conn,
                &context.registry,
                caller.owner_id,
                live_restore,
                context.limits.as_ref(),
            )
            .await
            .map_err(map_approval_error)?,
        ),
        LiveMode::Unknown { .. } => None,
    };
    let after = match live_mode {
        LiveMode::Live {
            restore: live_restore,
        } => Some(
            live_context_snapshot(
                conn,
                context,
                &owner_machines,
                caller.owner_id,
                live_restore,
            )
            .await?,
        ),
        LiveMode::Unknown { .. } => None,
    };
    let (live_reason, live_pairs, choices, machines, live_context) = match live_mode {
        LiveMode::Unknown {
            reason,
            context_restore,
        } => (
            Some(reason),
            Vec::new(),
            Vec::new(),
            None,
            format!(
                "unknown:{reason}:{}:{restore}",
                context_restore
                    .map(|value| value.to_string())
                    .unwrap_or_default()
            ),
        ),
        LiveMode::Live {
            restore: live_restore,
        } => {
            let before = before.expect("live probe before reads");
            let after = after.expect("live probe after reads");
            if before.digest != after.digest {
                return Err(refresh());
            }
            (
                None,
                live_pairs.unwrap_or_default(),
                inventory_choices.unwrap_or_default(),
                Some(after.machines),
                format!("live:{live_restore}:{restore}:{}", after.digest),
            )
        }
    };
    let live_projection = LiveProjection {
        reason: live_reason,
        pairs: &live_pairs,
        choices: &choices,
        machines: machines.as_ref(),
    };
    let native_live_status = live_status_value(live_reason);

    let mut accounts: Vec<&GoAccountView> = inventory.accounts.iter().collect();
    accounts.sort_by(|left, right| left.account.as_bytes().cmp(right.account.as_bytes()));
    let mut projected = Vec::with_capacity(accounts.len());
    for account in accounts {
        let detail = project_account(
            account,
            &native,
            &live_projection,
            now,
            context.limits.as_ref(),
        );
        let stable = stable_account(detail.clone());
        projected.push((account.account.clone(), detail, stable));
    }

    if let Some(raw_account) = args.go_account.as_deref() {
        if args.cursor.is_some() {
            return Err(invalid("cursor is only for paged go_profiles list reads"));
        }
        if requested_limit.is_some() {
            return Err(invalid("limit is only for list reads"));
        }
        if !valid_account(raw_account) {
            return Err(not_found());
        }
        let Some((_, full, _)) = projected
            .iter()
            .find(|(account, _, _)| account == raw_account)
        else {
            return Err(not_found());
        };
        return render_detail_answer(now, full, &native_live_status);
    }

    let summaries: Vec<Value> = projected
        .iter()
        .map(|(_, detail, _)| summary_from(detail, &native_live_status))
        .collect();
    let stable: Vec<Value> = projected
        .iter()
        .map(|(_, _, stable)| stable.clone())
        .collect();
    let fingerprint = items_fingerprint(&[Value::Array(stable)]);
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let selection: Option<String> = None;

    let (offset, limit) = if let Some(token) = args.cursor.as_deref() {
        let Some(Continuation::GoProfiles(state)) = load_continuation(token) else {
            return Err(refresh());
        };
        if token.is_empty()
            || state.owner_id != caller.owner_id
            || state.conversation_id != caller.conversation_id
            || state.execution_id != caller.execution_id
            || state.machine_id != caller.machine_id
            || state.rights_fingerprint != rights_fingerprint
            || state.restore_generation != restore
            || state.live_context != live_context
            || state.selection != selection
            || state.fingerprint != fingerprint
        {
            return Err(refresh());
        }
        if let Some(limit) = requested_limit
            && limit != state.limit
        {
            return Err(invalid("limit does not match the continuation"));
        }
        (state.offset, state.limit)
    } else {
        (0, requested_limit.unwrap_or(DEFAULT_SETTINGS_PAGE))
    };

    let total = summaries.len();
    let start = offset.min(total);
    let remaining = total - start;
    let mut take = remaining.min(limit);
    if take == 0 {
        return Ok(list_response(
            now,
            &[],
            limit,
            total,
            false,
            Value::Null,
            &native_live_status,
        ));
    }
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            json!("x".repeat(32))
        } else {
            Value::Null
        };
        let mut answer = list_response(
            now,
            &summaries[start..start + take],
            limit,
            total,
            has_more,
            placeholder,
            &native_live_status,
        );
        let bytes = wire_len(&answer)?;
        if bytes <= MAX_SETTINGS_PAGE_BYTES {
            if has_more {
                let token = store_continuation(Continuation::GoProfiles(GoProfilesState {
                    owner_id: caller.owner_id,
                    conversation_id: caller.conversation_id,
                    execution_id: caller.execution_id,
                    machine_id: caller.machine_id,
                    rights_fingerprint: rights_fingerprint.clone(),
                    restore_generation: restore,
                    live_context: live_context.clone(),
                    selection: selection.clone(),
                    fingerprint: fingerprint.clone(),
                    offset: start + take,
                    limit,
                    expires_at: expiry(),
                }));
                answer["next_cursor"] = json!(token);
                answer["page"]["next_cursor"] = json!(token);
            }
            return Ok(answer);
        }
        if take == 1 {
            return Ok(too_large_page(
                now,
                limit,
                total,
                bytes,
                &native_live_status,
            ));
        }
        take -= 1;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;

    fn sample_detail(blockers: Vec<Value>) -> Value {
        let blocker_count = blockers.len();
        json!({
            "account": "go-test",
            "status": "stale",
            "evidence": "none",
            "measurement": {"fresh": false, "observed_at": null, "age_seconds": null},
            "paid_readiness": native_live(),
            "managed_permissions": {
                "auto_enabled": false,
                "delegates_allowed": false,
                "revision": 0
            },
            "lifecycle": {
                "mode": "named",
                "origin": "fresh",
                "polling_machine_id": null,
                "polling_machine_name": null,
                "converted_at": null,
                "updated_at": null
            },
            "sources": [],
            "consumers": [],
            "profiles": [],
            "legacy_scopes": [],
            "windows": null,
            "poll": {
                "started_at": null,
                "fetched_at": null,
                "received_at": null,
                "age_seconds": null,
                "last_failure_at": null,
                "last_failure": null,
                "retry_after_seconds": null,
                "in_flight": false,
                "last_good_retained": false
            },
            "blockers": blockers,
            "next_steps": [],
            "incomplete": [],
            "totals": {
                "sources": 0,
                "consumers": 0,
                "profiles": 0,
                "legacy_scopes": 0,
                "blockers": blocker_count
            }
        })
    }

    #[test]
    fn stable_account_keeps_stable_blockers_and_ignores_time_derived_ones() {
        let base = stable_account(sample_detail(vec![]));
        let time_only = stable_account(sample_detail(vec![json!({"code": "snapshot_stale"})]));
        assert_eq!(base, time_only);
        let conflict = stable_account(sample_detail(vec![json!({
            "code": "source_mismatch",
            "machine_id": Uuid::from_u128(1),
            "harness": "opencode"
        })]));
        assert_ne!(base, conflict);
    }

    #[test]
    fn choice_status_requires_trustworthy_machine_evidence_for_verified_zero() {
        let machine = Uuid::from_u128(7);
        let mut machines = BTreeMap::new();
        machines.insert(
            machine,
            LiveMachineFacts {
                catalog_ready: true,
                choice_eligible: true,
                start_ready: true,
                choice_labels: BTreeSet::new(),
            },
        );
        let linked = BTreeSet::from([machine]);
        {
            let live = LiveProjection {
                reason: None,
                pairs: &[],
                choices: &[],
                machines: Some(&machines),
            };
            let zero = choice_status_value("go-test", &linked, &live);
            assert_eq!(zero["known"], json!(true));
            assert_eq!(zero["entries_total"], 0);
            assert_eq!(zero["models_total"], 0);

            let missing = BTreeSet::new();
            assert_eq!(
                choice_status_value("go-test", &missing, &live),
                json!({"known": false, "reason": "choice_evidence_unavailable"})
            );
        }

        machines.get_mut(&machine).unwrap().choice_eligible = false;
        let live = LiveProjection {
            reason: None,
            pairs: &[],
            choices: &[],
            machines: Some(&machines),
        };
        assert_eq!(
            choice_status_value("go-test", &linked, &live),
            json!({"known": false, "reason": "choice_inventory_unavailable"})
        );
    }

    fn machine_facts(
        catalog_ready: bool,
        choice_eligible: bool,
        start_ready: bool,
        labels: &[&str],
    ) -> LiveMachineFacts {
        LiveMachineFacts {
            catalog_ready,
            choice_eligible,
            start_ready,
            choice_labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        }
    }

    fn choice_row(
        account: &str,
        machine: Uuid,
        model: &str,
        status: GoNativeChoiceStatus,
    ) -> GoNativeChoice {
        GoNativeChoice {
            label: account.to_owned(),
            machine_id: machine,
            harness: "opencode".to_owned(),
            model: model.to_owned(),
            effort: "low".to_owned(),
            status,
            owner_auto_allowed: false,
            revision: None,
        }
    }

    #[test]
    fn choice_status_rejects_stale_usable_choices_without_current_start_data() {
        let stale_machine = Uuid::from_u128(11);
        let live_machine = Uuid::from_u128(12);
        let mut machines = BTreeMap::new();
        machines.insert(
            stale_machine,
            machine_facts(true, true, false, &["go-stale", "go-stale-free"]),
        );
        machines.insert(
            live_machine,
            machine_facts(true, true, true, &["go-stale", "go-other"]),
        );
        let choices = vec![
            choice_row(
                "go-stale",
                stale_machine,
                "paid",
                GoNativeChoiceStatus::Measured,
            ),
            choice_row(
                "go-stale-free",
                stale_machine,
                "free",
                GoNativeChoiceStatus::KnownFree,
            ),
            choice_row(
                "go-stale",
                live_machine,
                "current-paid",
                GoNativeChoiceStatus::Measured,
            ),
            choice_row(
                "go-other",
                live_machine,
                "other-free",
                GoNativeChoiceStatus::KnownFree,
            ),
        ];
        let live = LiveProjection {
            reason: None,
            pairs: &[],
            choices: &choices,
            machines: Some(&machines),
        };
        for account in ["go-stale", "go-stale-free"] {
            assert_eq!(
                choice_status_value(account, &BTreeSet::new(), &live),
                json!({"known": false, "reason": "choice_inventory_unavailable"}),
                "{account}"
            );
        }
        let other = choice_status_value("go-other", &BTreeSet::new(), &live);
        assert_eq!(other["known"], json!(true));
        assert_eq!(other["entries"]["known_free"], 1);
        assert_eq!(other["models"]["known_free"], 1);
        assert_eq!(other["entries_total"], 1);
        assert_eq!(other["models_total"], 1);

        for status in [
            GoNativeChoiceStatus::Measured,
            GoNativeChoiceStatus::KnownFree,
        ] {
            let one = vec![choice_row("go-stale", stale_machine, "one", status)];
            let live = LiveProjection {
                reason: None,
                pairs: &[],
                choices: &one,
                machines: Some(&machines),
            };
            assert_eq!(
                choice_status_value("go-stale", &BTreeSet::new(), &live),
                json!({"known": false, "reason": "choice_inventory_unavailable"}),
                "{status:?}"
            );
        }
    }

    #[test]
    fn choice_status_preserves_empty_unsupported_source_unavailable_and_positive_control() {
        let empty = Uuid::from_u128(21);
        let unsupported = Uuid::from_u128(22);
        let source = Uuid::from_u128(23);
        let positive = Uuid::from_u128(24);
        let no_catalog = Uuid::from_u128(25);
        let mut machines = BTreeMap::new();
        machines.insert(empty, machine_facts(true, true, false, &["go-empty"]));
        machines.insert(
            unsupported,
            machine_facts(true, true, false, &["go-unsupported"]),
        );
        machines.insert(source, machine_facts(true, true, false, &["go-source"]));
        machines.insert(positive, machine_facts(true, true, true, &["go-positive"]));
        machines.insert(
            no_catalog,
            machine_facts(false, false, false, &["go-nocat"]),
        );
        let choices = vec![
            choice_row(
                "go-unsupported",
                unsupported,
                "unsupported-model",
                GoNativeChoiceStatus::Unsupported,
            ),
            choice_row(
                "go-source",
                source,
                "source-model",
                GoNativeChoiceStatus::SourceUnavailable,
            ),
            choice_row(
                "go-positive",
                positive,
                "paid-model",
                GoNativeChoiceStatus::Measured,
            ),
            choice_row(
                "go-positive",
                positive,
                "free-model",
                GoNativeChoiceStatus::KnownFree,
            ),
        ];
        let live = LiveProjection {
            reason: None,
            pairs: &[],
            choices: &choices,
            machines: Some(&machines),
        };

        let zero = choice_status_value("go-empty", &BTreeSet::from([empty]), &live);
        assert_eq!(zero["known"], json!(true));
        assert_eq!(zero["entries_total"], 0);
        assert_eq!(zero["models_total"], 0);
        for key in CHOICE_STATUS_KEYS {
            assert_eq!(zero["entries"][key], 0, "{key}");
            assert_eq!(zero["models"][key], 0, "{key}");
        }

        let unsupported_status = choice_status_value("go-unsupported", &BTreeSet::new(), &live);
        assert_eq!(unsupported_status["known"], json!(true));
        assert_eq!(unsupported_status["entries"]["unsupported"], 1);
        assert_eq!(unsupported_status["models"]["unsupported"], 1);
        assert_eq!(unsupported_status["entries_total"], 1);
        assert_eq!(unsupported_status["models_total"], 1);

        let source_status = choice_status_value("go-source", &BTreeSet::new(), &live);
        assert_eq!(source_status["known"], json!(true));
        assert_eq!(source_status["entries"]["source_unavailable"], 1);
        assert_eq!(source_status["models"]["source_unavailable"], 1);
        assert_eq!(source_status["entries_total"], 1);
        assert_eq!(source_status["models_total"], 1);

        let positive_status = choice_status_value("go-positive", &BTreeSet::new(), &live);
        assert_eq!(positive_status["known"], json!(true));
        assert_eq!(positive_status["entries"]["measured"], 1);
        assert_eq!(positive_status["models"]["measured"], 1);
        assert_eq!(positive_status["entries"]["known_free"], 1);
        assert_eq!(positive_status["models"]["known_free"], 1);
        assert_eq!(positive_status["entries_total"], 2);
        assert_eq!(positive_status["models_total"], 2);

        assert_eq!(
            choice_status_value("go-missing", &BTreeSet::new(), &live),
            json!({"known": false, "reason": "choice_evidence_unavailable"})
        );
        assert_eq!(
            choice_status_value("go-nocat", &BTreeSet::new(), &live),
            json!({"known": false, "reason": "live_catalog_unavailable"})
        );
    }
}
