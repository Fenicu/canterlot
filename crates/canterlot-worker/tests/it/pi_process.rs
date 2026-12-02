#![forbid(unsafe_code)]

//! L2: настоящий `pi` через загрузчик canterlot, процесс и RPC-канал. Каталог агента,
//! сессии и рабочий каталог — во временном HOME, провайдер — заглушка OpenAI на loopback;
//! каталог владельца `~/.pi/agent` не читается и не пишется. Тест не входит в check.sh,
//! запуск:
//!
//! ```text
//! cargo test -p canterlot-worker --features pi-live --test it pi_process -- --ignored --test-threads=1
//! ```

use canterlot_worker::{
    adapter::{
        CloseMode,
        pi::{
            agentdir::{AgentDirPlan, assemble},
            install::resolve,
            process::{ExecLayout, PiProcess},
            sessions::session_root,
            write_assets,
        },
    },
    config::PiConfig,
};
use serde_json::json;
use std::{env, ffi::OsString, fs, path::PathBuf, time::Duration};
use tempfile::TempDir;

use crate::opencode_stub::Stub;

const WAIT: Duration = Duration::from_secs(60);

fn owner_instructions() -> canterlot_worker::adapter::InstructionSpec {
    canterlot_worker::adapter::InstructionSpec {
        mode: canterlot_worker::adapter::InstructionMode::Owner,
        text: String::new(),
        preset_id: None,
        revision: 0,
        title: String::new(),
    }
}

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn spawn_get_state_and_close_gracefully() {
    let stub = Stub::start(vec![]).await;
    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let owner = home.join(".pi/agent");
    let work = root.path().join("work");
    let data = root.path().join("data");
    for dir in [&owner, &work, &data] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        owner.join("models.json"),
        json!({
            "providers": {
                "stub": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1", stub.port),
                    "api": "openai-completions",
                    "apiKey": "stub",
                    "models": [{"id": "stub-1", "name": "Stub One"}],
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    // Модель по умолчанию сюда не попадает: сборка каталога её намеренно отбрасывает.
    fs::write(
        owner.join("settings.json"),
        json!({"defaultProvider": "stub", "defaultModel": "stub-1"}).to_string(),
    )
    .unwrap();

    let executable = env::var_os("CANTERLOT_PI_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pi"));
    let xdg = home.join(".local/share");
    let env_of = |name: &str| match name {
        "XDG_DATA_HOME" => Some(xdg.clone().into_os_string()),
        other => env::var_os(other),
    };
    let install = resolve(
        &PiConfig {
            executable,
            ..PiConfig::default()
        },
        &home,
        &env_of,
    )
    .expect("pi install");

    let exec_dir = root.path().join("executions/one");
    let layout = ExecLayout::new(exec_dir.clone(), work.clone());
    fs::create_dir_all(&exec_dir).unwrap();
    let assets = write_assets(&exec_dir).unwrap();
    assemble(&owner, &layout, &AgentDirPlan::owner(owner_instructions())).unwrap();

    let sessions = session_root(&data, "conversation-one");
    fs::create_dir_all(&sessions).unwrap();
    let args = vec![
        OsString::from("--agent-dir"),
        layout.agent_dir.clone().into_os_string(),
        OsString::from("--session-dir"),
        sessions.clone().into_os_string(),
        OsString::from("--no-approve"),
        OsString::from("--no-mcp"),
    ];
    let mut process = PiProcess::spawn(&install, &assets, args, &layout)
        .await
        .expect("spawn pi");

    let state = process
        .channel()
        .request("get_state", json!({}), WAIT)
        .await
        .unwrap_or_else(|error| {
            panic!(
                "get_state failed: {error}; stderr: {}",
                String::from_utf8_lossy(&process.stderr_tail())
            )
        });
    let file = state["sessionFile"]
        .as_str()
        .unwrap_or_else(|| panic!("no sessionFile in {state}"));
    let file = PathBuf::from(file);
    // Файл появляется с первым ходом; сейчас важно, что путь лежит в нашем корне.
    assert!(
        file.starts_with(&sessions),
        "session file {} is outside {}",
        file.display(),
        sessions.display()
    );
    assert_eq!(file.extension().and_then(|ext| ext.to_str()), Some("jsonl"));

    let status = process
        .close(CloseMode::Graceful, Duration::from_secs(10))
        .await;
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}
