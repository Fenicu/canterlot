//! Лимиты подписки Kimi: отдельный короткий процесс Pi с расширением `usage.mjs`.
//!
//! Вход читает и обновляет сам Pi, токен остаётся в его процессе. Сюда приходит один кадр,
//! и здесь он проверяется вторым списком разрешённого: незнакомые поля не читаются и в
//! журнал не попадают.

use std::{ffi::OsString, fs, io, path::Path, time::Duration};

use canterlot_proto::worker::v1::LimitWindow;
use serde_json::Value;

use super::{
    PiInstall, PiProbeError,
    catalog::{ProbeSession, assemble_probe_agent, env, home},
    owner_agent_dir, write_assets, write_usage_extension,
};
use crate::config::PiConfig;
use crate::machine::limits::rfc3339_ms;

/// Срок кадра: старт Pi, обновление входа и запрос расширения со своим сроком 15 секунд.
const FRAME_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageWindow {
    pub window: LimitWindow,
    pub used_permille: u32,
    /// Ноль — время сброса неизвестно.
    pub resets_at_ms: u64,
}

/// Ответ расширения: код состояния из списка и окна, только при `ok`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageReply {
    pub status: String,
    pub windows: Vec<UsageWindow>,
}

fn known_status(status: &str) -> bool {
    matches!(
        status,
        "ok" | "no_auth" | "unsupported_auth" | "auth_refresh_failed" | "bad_json" | "timeout"
    ) || status.strip_prefix("http_").is_some_and(|code| {
        (1..=3).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn parse_window(value: &Value) -> Option<UsageWindow> {
    let window = match value.get("window")?.as_str()? {
        "five_hour" => LimitWindow::FiveHour,
        "monthly" => LimitWindow::Monthly,
        _ => return None,
    };
    let ratio = value.get("used_ratio")?.as_f64()?;
    if !ratio.is_finite() {
        return None;
    }
    Some(UsageWindow {
        window,
        used_permille: (ratio.clamp(0.0, 1.0) * 1000.0).round() as u32,
        resets_at_ms: value
            .get("reset_at")
            .and_then(Value::as_str)
            .and_then(rfc3339_ms)
            .unwrap_or(0),
    })
}

/// Разбор текста уведомления. `None` — это не кадр расширения (чужой nonce или форма).
pub fn parse_frame(message: &str, nonce: &str) -> Option<UsageReply> {
    let value: Value = serde_json::from_str(message).ok()?;
    if value.get("nonce")?.as_str()? != nonce {
        return None;
    }
    let status = value.get("status")?.as_str()?;
    let status = if known_status(status) {
        status
    } else {
        "unknown"
    };
    let mut windows: Vec<UsageWindow> = Vec::new();
    if status == "ok" {
        for found in value["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(parse_window)
        {
            if windows.iter().all(|seen| seen.window != found.window) {
                windows.push(found);
            }
        }
    }
    Some(UsageReply {
        status: status.to_owned(),
        windows,
    })
}

fn io_error(error: io::Error) -> PiProbeError {
    PiProbeError::Io(error.kind().to_string())
}

/// Один запуск Pi ради кадра лимитов. Модели не посылается ничего: RPC-команд нет.
/// `work` — временный каталог, его убирает вызывающий.
pub async fn probe(
    cfg: &PiConfig,
    install: &PiInstall,
    work: &Path,
) -> Result<UsageReply, PiProbeError> {
    fs::create_dir_all(work.join("home/.local/share")).map_err(io_error)?;
    fs::create_dir_all(work.join("tmp")).map_err(io_error)?;
    let owner = owner_agent_dir(cfg, &home(), &env);
    let agent = assemble_probe_agent(&owner, work).map_err(io_error)?;
    let exec = work.join("exec");
    let assets = write_assets(&exec).map_err(io_error)?;
    let extension = write_usage_extension(&exec).map_err(io_error)?;
    let control: Value = serde_json::from_slice(&fs::read(&assets.control).map_err(io_error)?)
        .map_err(|error| PiProbeError::Io(error.to_string()))?;
    let nonce = control["nonce"].as_str().unwrap_or_default().to_owned();
    let extra: [OsString; 2] = ["-e".into(), extension.into_os_string()];
    let mut session = ProbeSession::start(install, &assets, work, &agent, &extra).await?;
    let reply = tokio::time::timeout(FRAME_TIMEOUT, async {
        loop {
            let frame = session.next_frame().await?;
            if frame["type"] == "extension_ui_request"
                && frame["method"] == "notify"
                && let Some(reply) = frame["message"]
                    .as_str()
                    .and_then(|message| parse_frame(message, &nonce))
            {
                return Ok(reply);
            }
        }
    })
    .await
    .unwrap_or(Err(PiProbeError::Timeout));
    // Мягкая остановка и после отказа: Pi может ещё дописывать обновлённый вход.
    session.close().await;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> Option<UsageReply> {
        parse_frame(&value.to_string(), "n1")
    }

    #[test]
    fn a_good_frame_gives_both_windows() {
        let reply = parse(json!({"nonce": "n1", "status": "ok", "windows": [
            {"window": "five_hour", "used_ratio": 0.2767, "reset_at": "2026-12-03T12:46:37Z"},
            {"window": "monthly", "used_ratio": 0.0341, "reset_at": "2027-01-04T00:00:00Z"},
        ]}))
        .unwrap();
        assert_eq!(reply.status, "ok");
        assert_eq!(
            reply.windows,
            [
                UsageWindow {
                    window: LimitWindow::FiveHour,
                    used_permille: 277,
                    resets_at_ms: rfc3339_ms("2026-12-03T12:46:37Z").unwrap(),
                },
                UsageWindow {
                    window: LimitWindow::Monthly,
                    used_permille: 34,
                    resets_at_ms: rfc3339_ms("2027-01-04T00:00:00Z").unwrap(),
                },
            ]
        );
    }

    #[test]
    fn partial_and_hostile_frames_keep_only_allowlisted_values() {
        let reply = parse(
            json!({"nonce": "n1", "status": "ok", "token": "secret", "windows": [
                {"window": "weekly", "used_ratio": 0.5},
                {"window": "five_hour", "used_ratio": "0.5"},
                {"window": "five_hour", "used_ratio": 7.5, "reset_at": "soon", "extra": "secret"},
                {"window": "five_hour", "used_ratio": 0.1},
                {"window": "monthly", "used_ratio": -1},
                "secret",
            ]}),
        )
        .unwrap();
        assert_eq!(
            reply
                .windows
                .iter()
                .map(|w| (w.window, w.used_permille, w.resets_at_ms))
                .collect::<Vec<_>>(),
            [
                (LimitWindow::FiveHour, 1000, 0),
                (LimitWindow::Monthly, 0, 0)
            ]
        );
        assert!(!format!("{reply:?}").contains("secret"));

        for (status, kept) in [
            ("no_auth", "no_auth"),
            ("http_401", "http_401"),
            ("http_secret", "unknown"),
            ("Bearer secret", "unknown"),
        ] {
            let reply = parse(json!({"nonce": "n1", "status": status, "windows": [
                {"window": "monthly", "used_ratio": 0.1},
            ]}))
            .unwrap();
            assert_eq!(reply.status, kept);
            assert!(reply.windows.is_empty(), "windows only with ok");
        }
        assert_eq!(parse(json!({"nonce": "other", "status": "ok"})), None);
        assert_eq!(
            parse(json!({"nonce": "n1", "marker": "canterlot.gate"})),
            None
        );
        assert_eq!(parse_frame("mcp-ready", "n1"), None);
    }

    /// Двойник Pi: узел, который вместо пакета Pi шлёт чужой кадр и кадр расширения.
    #[tokio::test]
    async fn probe_reads_the_nonce_frame_from_the_process_and_stops_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::TempDir::new().unwrap();
        let node = root.path().join("node");
        fs::write(
            &node,
            r#"#!/bin/sh
case "$*" in *"-e "*canterlot-pi-usage.mjs*) ;; *) exit 1 ;; esac
nonce=$(sed 's/.*"nonce":"\([0-9a-f]*\)".*/\1/' "$CANTERLOT_PI_CONTROL")
printf '%s\n' 'noise'
printf '{"type":"extension_ui_request","method":"notify","message":"{\\"nonce\\":\\"%s\\",\\"status\\":\\"no_auth\\"}"}\n' "$nonce"
cat >/dev/null
"#,
        )
        .unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o700)).unwrap();
        let install = PiInstall {
            package_dir: root.path().join("package"),
            node,
            version: (1, 7, 0),
            version_label: "1.7.0".into(),
            method: crate::machine::cli_versions::InstallMethod::Native,
        };
        let cfg = PiConfig {
            agent_dir: Some(root.path().join("owner")),
            ..PiConfig::default()
        };
        fs::create_dir(root.path().join("owner")).unwrap();

        let reply = probe(&cfg, &install, &root.path().join("work"))
            .await
            .unwrap();

        assert_eq!(reply.status, "no_auth");
    }
}
