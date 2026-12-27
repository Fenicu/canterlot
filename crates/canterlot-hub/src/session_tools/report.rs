//! `limits.report`: те же пары и показания Go, что в снимке списка PWA.
//! Ответ только читает снимки.

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Caller, ToolContext, ToolError, parse_arguments};
use crate::{
    go_sources::{
        GoPollFailureView, GoSubscriptionReading, GoWindowStatusView, subscription_readings,
    },
    limits::ProviderLimits,
    limits_forecast::Forecast,
};

/// Наблюдение старше этого срока считается несвежим: воркер всё равно показывает его,
/// но владелец видит возраст данных.
const FRESH_SECONDS: i64 = 600;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    provider: Option<String>,
}

fn rfc3339(at: chrono::DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Устаревшее окно по тому же правилу, что и PWA (`windowText`): наблюдение старше
/// `limits.stale_after` или сброс уже прошёл. У такого окна нет ни прогноза, ни отсчёта
/// до прошедшего сброса.
#[derive(Debug, Clone, Copy)]
struct Staleness {
    stale: bool,
    reset_passed: bool,
}

fn reset_passed(state: &crate::limits::WindowState, now: chrono::DateTime<Utc>) -> bool {
    state.resets_at.is_some_and(|at| at <= now)
}

fn staleness(
    state: &crate::limits::WindowState,
    now: chrono::DateTime<Utc>,
    stale_after: std::time::Duration,
) -> Staleness {
    let reset_passed = reset_passed(state, now);
    // Статус окна есть у именованного Go. Прежний отчёт округляет возраст до секунд.
    let too_old = if state.status.is_some() {
        subscription_readings::reading_is_stale(state.observed_at, now, stale_after)
    } else {
        (now - state.observed_at).num_seconds()
            > i64::try_from(stale_after.as_secs()).unwrap_or(i64::MAX)
    };
    Staleness {
        stale: reset_passed || too_old,
        reset_passed,
    }
}

fn window_status_name(status: crate::go_usage::WindowStatus) -> &'static str {
    match status {
        crate::go_usage::WindowStatus::Ok => "ok",
        crate::go_usage::WindowStatus::RateLimited => "rate_limited",
    }
}

fn window(
    name: &str,
    state: Option<&crate::limits::WindowState>,
    now: chrono::DateTime<Utc>,
    stale_after: std::time::Duration,
) -> Value {
    match state {
        Some(state) => {
            let Staleness {
                stale,
                reset_passed,
            } = staleness(state, now, stale_after);
            json!({
            "window": name,
            "used_percent": f64::from(state.used_permille) / 10.0,
            "status": state.status.map(window_status_name),
            "resets_at": state.resets_at.map(rfc3339),
            "observed_at": rfc3339(state.observed_at),
            "age_seconds": (now - state.observed_at).num_seconds().max(0),
            "fresh": (now - state.observed_at).num_seconds() <= FRESH_SECONDS,
            "stale": stale,
            "reset_passed": reset_passed,
            "forecast": state.forecast.as_ref().filter(|_| !stale).map(|forecast| {
                serde_json::to_value(crate::http::limits::ForecastView::from(forecast.clone()))
                    .unwrap_or(Value::Null)
            }),
            })
        }
        None => json!({"window": name, "absent": true}),
    }
}

/// Имя из реестра подписок; незнакомый id называется самим собой.
fn name_of(provider: &str) -> &str {
    crate::subscription_registry::by_id(provider).map_or(provider, |s| s.short_label)
}

fn label(provider: &str) -> String {
    format!("{} API budget", name_of(provider))
}

/// Срок до события простыми словами: `9h 30m`, `2d 4h`, `25m`.
fn countdown(delta: chrono::TimeDelta) -> String {
    let minutes = delta.num_minutes().max(0);
    if minutes == 0 {
        return "less than a minute".to_owned();
    }
    let days = minutes / (24 * 60);
    let hours = (minutes % (24 * 60)) / 60;
    let minutes = minutes % 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if minutes > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}

fn rate_percent(permille_per_hour: f64) -> String {
    let value = permille_per_hour / 10.0;
    if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value:.1}")
    }
}

/// Название строки: у провайдера с одной учётной записью оно прежнее, у провайдера с
/// несколькими за названием идёт метка учётной записи. Известный тариф дописывается следом.
fn row_label(row: &ProviderLimits, several_accounts: bool) -> String {
    let name = if several_accounts {
        format!("{} ({})", label(&row.provider), row.account)
    } else {
        label(&row.provider)
    };
    match &row.plan {
        Some(plan) => format!("{name}, plan {plan}"),
        None => name,
    }
}

fn forecast_text(forecast: &Forecast, now: chrono::DateTime<Utc>) -> String {
    let pace = rate_percent(forecast.rate_permille_per_hour);
    match forecast.exhausts_at {
        Some(at) if forecast.before_reset && at <= now => {
            format!("; at the average pace ({pace}%/h) runs out now, before the reset")
        }
        Some(at) if forecast.before_reset => format!(
            "; at the average pace ({pace}%/h) runs out in {}, before the reset",
            countdown(at - now)
        ),
        _ => format!("; at the average pace ({pace}%/h) lasts until the reset"),
    }
}

fn subscription_line(
    row: &ProviderLimits,
    reading: &GoSubscriptionReading,
    now: chrono::DateTime<Utc>,
) -> String {
    use GoPollFailureView::*;

    let mut parts = Vec::new();
    for (name, window, state) in [
        ("five-hour", &reading.five_hour, &row.five_hour),
        ("weekly", &reading.weekly, &row.weekly),
        ("monthly", &reading.monthly, &row.monthly),
    ] {
        parts.push(match window {
            Some(window) => {
                // После сбоя в карточке показан прошлый замер даже до истечения срока.
                let past = if window.historical || reading.last_good_retained {
                    " had"
                } else {
                    ""
                };
                let reset = if state.as_ref().is_some_and(|s| reset_passed(s, now)) {
                    "reset already passed at"
                } else {
                    "reset at"
                };
                let historical = if window.historical {
                    " (historical)"
                } else {
                    ""
                };
                let restriction = if window.status == GoWindowStatusView::RateLimited {
                    ", rate limited"
                } else {
                    ""
                };
                let forecast = state
                    .as_ref()
                    .and_then(|state| state.forecast.as_ref())
                    .filter(|_| !window.historical)
                    .map(|forecast| forecast_text(forecast, now))
                    .unwrap_or_default();
                format!(
                    "{name} window{past} {}% remaining{historical}, {reset} {}{restriction}{forecast}",
                    window.remaining_percent, window.resets_at
                )
            }
            None => format!("{name} window: no reading"),
        });
    }
    if let Some(at) = &reading.observed_at {
        parts.push(format!("observed at {at}"));
    }
    if !reading.source_available {
        parts.push("source unavailable".to_owned());
    }
    if let Some((failure, at)) = reading.last_failure.zip(reading.last_failure_at.as_deref()) {
        let reason = match failure {
            NoKey => "no key",
            Unauthorized => "unauthorized",
            AccessNotConfirmed => "access not confirmed",
            RateLimited => "rate limited",
            Unavailable => "unavailable",
            InvalidResponse => "invalid response",
            BindingConflict => "binding conflict",
        };
        parts.push(format!("refresh failed at {at} ({reason})"));
    }
    if reading.last_good_retained {
        parts.push("last good reading retained".to_owned());
    }
    format!("Go · {}: {}.", reading.account, parts.join("; "))
}

fn line(
    row: &ProviderLimits,
    several_accounts: bool,
    now: chrono::DateTime<Utc>,
    stale_after: std::time::Duration,
) -> String {
    if let Some(reading) = &row.subscription {
        return subscription_line(row, reading, now);
    }
    let mut parts = Vec::new();
    for (name, state) in [
        ("five-hour", row.five_hour.as_ref()),
        ("weekly", row.weekly.as_ref()),
        (
            "Fable weekly",
            if row.provider == "claude" {
                row.weekly_fable.as_ref()
            } else {
                None
            },
        ),
        ("monthly", row.monthly.as_ref()),
    ] {
        if let Some(state) = state {
            let Staleness {
                stale,
                reset_passed,
            } = staleness(state, now, stale_after);
            if reset_passed {
                // Процент относится к прошлому окну: после сброса он уже неверен.
                parts.push(format!(
                    "{name} window: {}, reset already passed",
                    data_from(state.observed_at, now)
                ));
                continue;
            }
            let reset = state
                .resets_at
                .map(|at| format!(", resets in {}", countdown(at - now)))
                .unwrap_or_default();
            let forecast = state
                .forecast
                .as_ref()
                .filter(|_| !stale)
                .map(|forecast| forecast_text(forecast, now))
                .unwrap_or_default();
            let data_age = if stale {
                format!(" (stale, {})", data_from(state.observed_at, now))
            } else {
                String::new()
            };
            let status_note = if state.status == Some(crate::go_usage::WindowStatus::RateLimited) {
                ", rate_limited"
            } else {
                ""
            };
            parts.push(format!(
                "{name} window {}% used{status_note}{data_age}{reset}{forecast}",
                f64::from(state.used_permille) / 10.0
            ));
        }
    }
    let name = row_label(row, several_accounts);
    if parts.is_empty() {
        return format!("{name}: no limit data yet.");
    }
    format!("{name}: {}.", parts.join("; "))
}

/// Строка статуса провайдера, когда он не в порядке; при `ok` и `unknown` ничего.
fn status_line(row: &ProviderLimits) -> Option<String> {
    let status = row
        .status
        .as_ref()
        .filter(|status| status.level.is_notable())?;
    Some(format!(
        "{} status: {}; {}",
        name_of(&row.provider),
        status.summary(),
        status.url
    ))
}

/// Возраст данных окна: `data from 61 h ago` или `data from just now`.
fn data_from(at: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
    format!("data from {}", age(at, now))
}

fn age(at: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
    let seconds = (now - at).num_seconds().max(0);
    if seconds < 60 {
        "just now".to_owned()
    } else if seconds < 3600 {
        format!("{} min ago", seconds / 60)
    } else {
        format!("{} h ago", seconds / 3600)
    }
}

pub async fn report(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: Args = parse_arguments("canterlot_limits", arguments)?;
    let mut tx = crate::snapshot::begin(&context.pool).await?;
    let now = Utc::now();
    let mut rows = crate::limits::shown_with_readings(
        &mut tx,
        caller.owner_id,
        None,
        None,
        now,
        &context.limits,
    )
    .await?;
    tx.commit().await?;
    let stale_after = context.limits.stale_after;
    rows.sort_by(|a, b| {
        let first = args.provider.as_deref();
        let rank = |row: &ProviderLimits| {
            (
                Some(row.provider.as_str()) != first,
                row.provider.clone(),
                row.account.clone(),
            )
        };
        rank(a).cmp(&rank(b))
    });
    // Строка на пару (провайдер, учётная запись); метка записи нужна, только когда у
    // провайдера их несколько, иначе текст прежний.
    let several: std::collections::HashSet<String> = {
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for row in &rows {
            *counts.entry(row.provider.as_str()).or_default() += 1;
        }
        counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(provider, _)| provider.to_owned())
            .collect()
    };
    let providers: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut provider = json!({
                "provider": row.provider,
                "account": row.account,
                "windows": [
                    window("five_hour", row.five_hour.as_ref(), now, stale_after),
                    window("weekly", row.weekly.as_ref(), now, stale_after),
                    window("weekly_fable", row.weekly_fable.as_ref(), now, stale_after),
                    window("monthly", row.monthly.as_ref(), now, stale_after),
                ],
                "five_hour_absent": row.five_hour_absent,
                "weekly_reserve_active": row.weekly_reserve_active,
                "status": row.status.as_ref().map(crate::provider_status::ProviderStatusView::from),
            });
            if let Some(reading) = &row.subscription {
                provider["subscription"] = json!(reading);
            }
            provider
        })
        .collect();
    tracing::info!(
        kind = "agent_call",
        owner_id = %caller.owner_id,
        providers = providers.len(),
        "limits report read"
    );
    let mut text = rows
        .first()
        .map(|row| line(row, several.contains(&row.provider), now, stale_after))
        .unwrap_or_else(|| "no limit data yet in this session".to_owned());
    if let Some(status) = rows.first().and_then(status_line) {
        text.push('\n');
        text.push_str(&status);
    }
    for (index, row) in rows.iter().enumerate().skip(1) {
        text.push('\n');
        text.push_str(&line(
            row,
            several.contains(&row.provider),
            now,
            stale_after,
        ));
        // Публичный статус общий на провайдера: строка статуса идёт один раз.
        if rows[index - 1].provider != row.provider
            && let Some(status) = status_line(row)
        {
            text.push('\n');
            text.push_str(&status);
        }
    }
    if !rows.is_empty() {
        let fresh = rows
            .iter()
            .filter_map(|row| {
                let at = row
                    .five_hour
                    .as_ref()
                    .or(row.weekly.as_ref())
                    .or(row.weekly_fable.as_ref())
                    .or(row.monthly.as_ref())?
                    .observed_at;
                let name = if several.contains(&row.provider) {
                    format!("{} {}", row.provider, row.account)
                } else {
                    row.provider.clone()
                };
                Some(format!("{name} {}", age(at, now)))
            })
            .collect::<Vec<_>>();
        if !fresh.is_empty() {
            text.push_str(&format!("\nObserved: {}.", fresh.join(", ")));
        }
    }
    Ok(json!({
        "providers": providers,
        "text": text,
        "hint": "Fresh means observed within the last ten minutes."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeDelta};
    use std::time::Duration;

    #[test]
    fn report_marks_fractional_expiry_and_exact_reset_without_changing_fresh() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let stale_after = Duration::from_secs(30);
        for (age_ms, reset_ms, stale, reset_passed) in [
            (30_000, 1, false, false),
            (30_001, 1, true, false),
            (29_999, 0, true, true),
        ] {
            let state = crate::limits::WindowState {
                used_permille: 500,
                resets_at: Some(now + TimeDelta::milliseconds(reset_ms)),
                observed_at: now - TimeDelta::milliseconds(age_ms),
                forecast: None,
                status: Some(crate::go_usage::WindowStatus::Ok),
            };
            let report = window("weekly", Some(&state), now, stale_after);
            assert_eq!(report["stale"], stale, "{age_ms} ms");
            assert_eq!(report["reset_passed"], reset_passed, "{reset_ms} ms");
            assert_eq!(report["fresh"], true);
        }
    }
}
