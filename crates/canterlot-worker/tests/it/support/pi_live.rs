//! Стенд L2 для Pi: временный HOME, свой каталог агента, заглушка провайдера и
//! загрузчик canterlot. Общий для живых тестов и записи кадров этапа 0.

#![allow(dead_code)]

use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::mpsc,
};

use canterlot_worker::adapter::pi::{PiAssets, PiInstall, launch_command, resolve, write_assets};
use canterlot_worker::config::PiConfig;

use crate::opencode_stub::{Reply, Stub};

const WAIT: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_secs(30);

/// Управляемая установка Pi на машине разработчика; путь можно переопределить.
pub fn pi_executable() -> PathBuf {
    std::env::var_os("CANTERLOT_PI_EXECUTABLE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("pi"))
}

pub fn env_of<'a>(pairs: &'a [(&'static str, OsString)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
    }
}

/// Модели стенда: две с одинаковым названием у разных провайдеров, чтобы проверить
/// подписи и фильтр; у `mock/m` есть рассуждения и картинки.
pub fn models_json(port: u16) -> Value {
    let base = format!("http://127.0.0.1:{port}/v1");
    json!({
        "providers": {
            "mock": {
                "name": "Mock",
                "baseUrl": base,
                "api": "openai-completions",
                "apiKey": "stub-key",
                "models": [{
                    "id": "m",
                    "name": "Shared",
                    "reasoning": true,
                    "input": ["text", "image"],
                    "contextWindow": 32000,
                    "maxTokens": 100,
                }],
            },
            "other": {
                "name": "Other",
                "baseUrl": base,
                "api": "openai-completions",
                "apiKey": "stub-key",
                "models": [{
                    "id": "x",
                    "name": "Shared",
                    "reasoning": false,
                    "input": ["text"],
                    "contextWindow": 16000,
                    "maxTokens": 100,
                }],
            },
        },
    })
}

pub fn settings_json() -> Value {
    json!({
        "defaultProvider": "mock",
        "defaultModel": "m",
        "defaultThinkingLevel": "low",
    })
}

/// Временный стенд: каталоги, установка Pi и заглушка провайдера.
pub struct Lab {
    pub root: TempDir,
    pub home: PathBuf,
    pub agent: PathBuf,
    pub sessions: PathBuf,
    pub exec: PathBuf,
    pub tmp: PathBuf,
    pub install: PiInstall,
    pub assets: PiAssets,
    pub stub: Stub,
    /// `[execution].delegate_mcp_servers` стенда.
    pub delegate: Vec<String>,
}

impl Lab {
    pub async fn start(replies: Vec<Reply>) -> Self {
        Self::with_models(replies, None).await
    }

    /// `models: None` — модели стенда; `Some` — точный JSON (например, пустой каталог).
    pub async fn with_models(replies: Vec<Reply>, models: Option<Value>) -> Self {
        let stub = Stub::start(replies).await;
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
            models.unwrap_or_else(|| models_json(stub.port)).to_string(),
        )
        .unwrap();
        fs::write(agent.join("settings.json"), settings_json().to_string()).unwrap();

        let home_env = home.clone().into_os_string();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let pairs = [
            ("XDG_DATA_HOME", home.join(".local/share").into_os_string()),
            ("PATH", path),
            ("HOME", home_env),
        ];
        let env = env_of(&pairs);
        let install = resolve(
            &PiConfig {
                executable: pi_executable(),
                ..PiConfig::default()
            },
            &home,
            &env,
        )
        .expect("pi install");
        let assets = write_assets(&exec).unwrap();
        // Фикстуры должны быть воспроизводимыми: nonce гейта фиксирован.
        fs::write(
            &assets.control,
            json!({
                "version": 1,
                "generation": 1,
                "nonce": "0123456789abcdef0123456789abcdef",
                "mode": "owner",
                "isolated": false,
                "mcp_allowed": [],
                "free_tools": [],
                "protected_paths": [],
            })
            .to_string(),
        )
        .unwrap();

        Self {
            root,
            home,
            agent,
            sessions,
            exec,
            tmp,
            install,
            assets,
            stub,
            delegate: Vec::new(),
        }
    }

    /// Дополнительная конфигурация агента, например расширение с confirm.
    pub fn write_agent_file(&self, name: &str, contents: &str) {
        let path = self.agent.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    pub fn spawn(&self, extra: &[OsString]) -> Session {
        let mut args = vec![
            OsString::from("--agent-dir"),
            self.agent.clone().into_os_string(),
            OsString::from("--session-dir"),
            self.sessions.clone().into_os_string(),
            OsString::from("--no-approve"),
            OsString::from("--no-mcp"),
            OsString::from("-e"),
            self.assets.first_gate.clone().into_os_string(),
        ];
        args.extend(extra.iter().cloned());
        self.spawn_with_args(args)
    }

    /// Точные аргументы загрузчика: проба сама задаёт каталог агента и режим без сессии.
    pub fn spawn_with_args(&self, args: Vec<OsString>) -> Session {
        let command = self.command(&args);
        Session::start(command, self, ConfirmMode::Deny)
    }

    /// Запуск без автоматического ответа на confirm: тест сам решает, когда ответить.
    pub fn spawn_forwarding_confirms(&self, extra: &[OsString]) -> Session {
        let mut session = self.spawn(extra);
        session.confirm = ConfirmMode::Hold;
        session
    }

    pub fn command(&self, args: &[OsString]) -> Command {
        let mut command = launch_command(&self.install, &self.assets, args);
        command
            .env("HOME", &self.home)
            .env("PI_CODING_AGENT_DIR", &self.agent)
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("TMPDIR", &self.tmp)
            .current_dir(self.root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Все пути стенда и установки для замены на `/srv/pi-test/...`.
    pub fn replacements(&self) -> Vec<(String, String)> {
        let root = self.root.path().to_string_lossy().into_owned();
        let home = self.home.to_string_lossy().into_owned();
        let agent = self.agent.to_string_lossy().into_owned();
        let sessions = self.sessions.to_string_lossy().into_owned();
        let exec = self.exec.to_string_lossy().into_owned();
        let tmp = self.tmp.to_string_lossy().into_owned();
        let package = self.install.package_dir.to_string_lossy().into_owned();
        let mut pairs = vec![
            (package, "/srv/pi-test/pi-coding-agent".to_owned()),
            (agent, "/srv/pi-test/agent".to_owned()),
            (sessions, "/srv/pi-test/sessions".to_owned()),
            (exec, "/srv/pi-test/exec".to_owned()),
            (tmp, "/srv/pi-test/tmp".to_owned()),
            (home, "/srv/pi-test/home".to_owned()),
            (root, "/srv/pi-test".to_owned()),
        ];
        if let Some(real_home) = std::env::var_os("HOME") {
            pairs.push((
                real_home.to_string_lossy().into_owned(),
                "/srv/pi-test".to_owned(),
            ));
        }
        pairs
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConfirmMode {
    /// Отвечать `cancelled:true` на каждый confirm.
    Deny,
    /// Не отвечать: тест сам присылает `extension_ui_response`.
    Hold,
}

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::UnboundedReceiver<String>,
    stderr: tokio::task::JoinHandle<String>,
    confirm: ConfirmMode,
    pub events: Vec<String>,
    pub last_confirm: Option<String>,
}

impl Session {
    fn start(mut command: Command, _lab: &Lab, confirm: ConfirmMode) -> Self {
        let mut child = command.spawn().expect("spawn pi");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = tokio::spawn(async move {
            let mut text = String::new();
            let mut stream = stderr;
            let _ = stream.read_to_string(&mut text).await;
            text
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
            stderr,
            confirm,
            events: Vec::new(),
            last_confirm: None,
        }
    }

    pub async fn write(&mut self, frame: &Value) {
        let line = frame.to_string();
        self.events.push(format!("> {line}"));
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.write_all(b"\n").await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// Кадр от Pi; `None` — процесс закрыл stdout.
    pub async fn next(&mut self, wait: Duration) -> Option<Value> {
        let line = tokio::time::timeout(wait, self.rx.recv()).await.ok()??;
        self.events.push(line.clone());
        let frame = serde_json::from_str::<Value>(&line).ok()?;
        if frame["type"] == "extension_ui_request" && frame["method"] == "confirm" {
            if let Some(id) = frame["id"].as_str() {
                self.last_confirm = Some(id.to_owned());
            }
            if self.confirm == ConfirmMode::Deny {
                let id = frame["id"].as_str().unwrap_or_default();
                self.write(&json!({
                    "type": "extension_ui_response",
                    "id": id,
                    "cancelled": true,
                }))
                .await;
            }
        }
        Some(frame)
    }

    pub async fn next_short(&mut self) -> Option<Value> {
        self.next(SHORT).await
    }

    /// Ответ на команду с тем же `id`; промежуточные кадры остаются в `events`.
    pub async fn request(&mut self, mut frame: Value) -> Value {
        let id = frame["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("c{}", self.events.len()));
        frame["id"] = id.clone().into();
        self.write(&frame).await;
        self.wait_for(
            |frame| frame["type"] == "response" && frame["id"] == id.as_str(),
            WAIT,
        )
        .await
        .expect("no response")
    }

    /// Ждать подходящий кадр; срок — на каждый кадр, а не на весь поиск.
    pub async fn wait_for(
        &mut self,
        predicate: impl Fn(&Value) -> bool,
        wait: Duration,
    ) -> Option<Value> {
        loop {
            let frame = self.next(wait).await?;
            if predicate(&frame) {
                return Some(frame);
            }
        }
    }

    pub async fn wait_settled(&mut self) -> Option<Value> {
        self.wait_for(|frame| frame["type"] == "agent_settled", WAIT)
            .await
    }

    pub async fn answer_cancelled(&mut self, id: &str) {
        self.write(&json!({
            "type": "extension_ui_response",
            "id": id,
            "cancelled": true,
        }))
        .await;
    }

    /// EOF, затем срок на штатный выход и SIGKILL.
    pub async fn finish(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        if tokio::time::timeout(Duration::from_secs(15), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        let _ = self.stderr.await;
        self.child.wait().await.unwrap()
    }

    /// Записать кадры фикстуры с заменой путей стенда. Каталог можно увести
    /// переменной `CANTERLOT_PI_FIXTURE_DIR`, чтобы не трогать закоммиченные файлы.
    pub fn write_fixture(&self, name: &str, replacements: &[(String, String)]) {
        let mut out = String::new();
        for line in &self.events {
            let mut line = line.clone();
            for (from, to) in replacements {
                line = line.replace(from, to);
            }
            // Инструмент bash Pi кладёт полный вывод в системный /tmp, не в TMPDIR.
            line = line.replace("/tmp/", "/srv/pi-test/tmproot/");
            for forbidden in ["/home/", "/tmp/", "192.168."] {
                assert!(
                    !line.contains(forbidden),
                    "fixture {name} still contains {forbidden}"
                );
            }
            out.push_str(&line);
            out.push('\n');
        }
        let dir = std::env::var_os("CANTERLOT_PI_FIXTURE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/stage0/evidence/pi")
            });
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.jsonl")), out).unwrap();
    }
}

/// Найти единственный файл сессии (`<ts>_<id>.jsonl`).
pub fn only_session(dir: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "expected one session file in {dir:?}");
    files.pop().unwrap()
}
