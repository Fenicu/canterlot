#![forbid(unsafe_code)]

//! L2: настоящий `pi` через загрузчик canterlot. Каталог агента и сессии — во временном
//! HOME, провайдер — заглушка OpenAI на loopback; каталог владельца не читается и не
//! пишется. Тест не входит в check.sh, запуск:
//!
//! ```text
//! cargo test -p canterlot-worker --features pi-live --test it pi_launcher -- --ignored --test-threads=1
//! ```

use canterlot_worker::{
    adapter::pi::{launch_command, resolve, write_assets},
    config::PiConfig,
};
use serde_json::{Value, json};
use std::{env, ffi::OsString, fs, path::PathBuf, process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Child,
    time::timeout,
};

use crate::opencode_stub::Stub;

const WAIT: Duration = Duration::from_secs(60);

#[tokio::test]
#[ignore = "L2: настоящий pi, см. заголовок файла"]
async fn launcher_starts_rpc_and_gate_reports_ready() {
    let stub = Stub::start(vec![]).await;
    let root = TempDir::new().unwrap();
    let home = root.path().join("home");
    let agent = home.join(".pi/agent");
    let sessions = root.path().join("sessions");
    let exec = root.path().join("exec");
    let tmp = exec.join("tmp");
    for dir in [&agent, &sessions, &exec, &tmp] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        agent.join("models.json"),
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
    fs::write(
        agent.join("settings.json"),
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
    let assets = write_assets(&exec).unwrap();
    let control: Value = serde_json::from_slice(&fs::read(&assets.control).unwrap()).unwrap();
    let nonce = control["nonce"].as_str().unwrap().to_owned();

    let args = vec![
        OsString::from("--agent-dir"),
        agent.clone().into_os_string(),
        OsString::from("--session-dir"),
        sessions.clone().into_os_string(),
        OsString::from("--no-approve"),
        OsString::from("--no-mcp"),
    ];
    let mut command = launch_command(&install, &assets, &args);
    command
        .env("HOME", &home)
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("XDG_DATA_HOME", &xdg)
        .env("TMPDIR", &tmp)
        .current_dir(root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().expect("spawn pi");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_task = tokio::spawn(async move {
        let mut text = String::new();
        let mut stream = stderr;
        let _ = stream.read_to_string(&mut text).await;
        text
    });

    stdin
        .write_all(b"{\"id\":\"s\",\"type\":\"get_state\"}\n")
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    let mut response = None;
    let mut status = None;
    let mut lines = BufReader::new(stdout).lines();
    let read = timeout(WAIT, async {
        while response.is_none() || status.is_none() {
            let Some(line) = lines.next_line().await.unwrap() else {
                break;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] == "response" && frame["id"] == "s" {
                response = Some(frame);
            } else if frame["type"] == "extension_ui_request"
                && frame["method"] == "setStatus"
                && frame["statusKey"] == "canterlot"
            {
                status = Some(frame);
            }
        }
    })
    .await;

    drop(stdin);
    let _ = close(&mut child).await;
    let stderr = stderr_task.await.unwrap();
    assert!(
        read.is_ok(),
        "pi did not answer in time; response={} status={} stderr: {stderr}",
        response.is_some(),
        status.is_some()
    );
    let response = response.expect("get_state response");
    assert_eq!(response["command"], "get_state");
    assert_eq!(response["success"], true);
    let status = status.expect("gate status");
    assert_eq!(status["statusText"], format!("gate-ready:{nonce}"));
}

async fn close(child: &mut Child) {
    if timeout(Duration::from_secs(10), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}
