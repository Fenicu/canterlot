//! Проба каталога команд и названия тарифа Claude Code без хода модели:
//! `control_request initialize` в stream-json. Запуск с теми же флагами изоляции, что и сессия воркера.

use super::process::build_env;
use crate::machine::{
    limits::plan_name,
    slash_catalog::{CatalogEntry, parse_claude},
};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

const PROBE_WAIT: Duration = Duration::from_secs(15);
const LINE_CAP: u64 = 2 * 1024 * 1024;

/// Группа короткого процесса: kill_on_drop убивает только обёртку, не её ребёнка.
struct GroupKill(Option<Pid>);

impl GroupKill {
    fn of(child: &tokio::process::Child) -> Self {
        Self(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(Pid::from_raw),
        )
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

/// Команды и навыки из ответа `initialize`.
pub async fn catalog_probe(executable: &Path) -> Result<Vec<CatalogEntry>, String> {
    Ok(parse_claude(&initialize(executable).await?))
}

/// Название тарифа тем же запросом. Сам ответ дальше не уходит: в нём почта и организация.
pub async fn plan_probe(executable: &Path) -> Result<Option<String>, String> {
    Ok(plan_from_initialize(&initialize(executable).await?))
}

/// Из `account` берётся только `subscriptionType`, соседние поля не читаются.
fn plan_from_initialize(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|frame| frame.get("type").and_then(Value::as_str) == Some("control_response"))
        .find_map(|frame| {
            frame
                .pointer("/response/response/account/subscriptionType")
                .and_then(Value::as_str)
                .and_then(plan_name)
        })
}

/// Строки вывода до ответа `initialize` включительно. Ответ содержит `commands` (команды и
/// навыки) и `account`; запрос не запускает ход.
async fn initialize(executable: &Path) -> Result<String, String> {
    let work = async {
        let mut cmd = Command::new(executable);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--strict-mcp-config",
            "--settings",
            r#"{"permissions":{"allow":[]}}"#,
            "--system-prompt-snapshot",
            "off",
        ])
        .envs(build_env(std::env::vars_os()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut group = GroupKill::of(&child);
        let mut stdin = child.stdin.take().ok_or("no_stdin")?;
        let stdout = child.stdout.take().ok_or("no_stdout")?;
        let mut reader = BufReader::new(stdout).lines();
        let request = r#"{"type":"control_request","request_id":"canterlot-catalog","request":{"subtype":"initialize","params":{}}}
"#;
        stdin
            .write_all(request.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        drop(stdin);
        let mut output = String::new();
        loop {
            let line = reader
                .next_line()
                .await
                .map_err(|e| e.to_string())?
                .ok_or("early_exit")?;
            output.push_str(&line);
            output.push('\n');
            if line.contains("\"type\":\"control_response\"") {
                break;
            }
            if output.len() as u64 > LINE_CAP {
                return Err("oversized".into());
            }
        }
        group.disarm();
        let _ = child.kill().await;
        Ok(output)
    };
    timeout(PROBE_WAIT, work)
        .await
        .map_err(|_| "timeout".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::plan_from_initialize;

    fn answer(account: serde_json::Value) -> String {
        serde_json::json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "canterlot-catalog",
            "response": {"commands": [], "account": account}
        }})
        .to_string()
    }

    #[test]
    fn the_recorded_initialize_response_gives_the_subscription_type_alone() {
        let raw = include_str!("../../machine/catalog_fixtures/claude_initialize.ndjson");
        assert!(raw.contains("user@example.com") && raw.contains("Example Org"));
        assert_eq!(plan_from_initialize(raw).as_deref(), Some("example"));
    }

    #[test]
    fn email_and_organization_are_never_taken_for_the_plan() {
        let account = serde_json::json!({
            "email": "sentinel-mail@example.invalid",
            "organization": "SentinelOrg",
            "subscriptionType": "Claude Max"
        });
        let raw = format!("{{\"type\":\"system\"}}\n{}\n", answer(account));
        assert_eq!(plan_from_initialize(&raw).as_deref(), Some("Claude Max"));
        let without = serde_json::json!({
            "email": "sentinel-mail@example.invalid",
            "organization": "SentinelOrg"
        });
        assert_eq!(plan_from_initialize(&answer(without)), None);
    }

    #[test]
    fn a_missing_or_unusable_subscription_type_gives_no_plan() {
        for account in [
            serde_json::Value::Null,
            serde_json::json!({}),
            serde_json::json!({"subscriptionType": null}),
            serde_json::json!({"subscriptionType": "sentinel-mail@example.invalid"}),
        ] {
            assert_eq!(
                plan_from_initialize(&answer(account.clone())),
                None,
                "{account}"
            );
        }
        assert_eq!(plan_from_initialize("{\"type\":\"result\"}\n"), None);
    }
}
