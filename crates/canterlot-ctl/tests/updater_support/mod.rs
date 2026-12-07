//! Поддельный `docker` и общие заготовки для тестов обновления.
//!
//! Настоящий Docker в тестах не вызывается ни разу: `Docker` направляется на скрипт,
//! который записывает argv, cwd и HOME каждого вызова и отдаёт заранее заданный ответ.

#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use canterlot_ctl::{
    release::ReleaseSource,
    updater::docker::{CommandOutput, Docker},
};
use serde_json::json;
use sha2::Digest;

/// Ответ поддельного CLI на один вызов.
#[derive(Clone, Debug, Default)]
pub struct FakeOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    /// Сколько секунд «работает» команда: нужно для проверки таймаута.
    pub delay: f64,
    /// Файлы, которые команда создаёт до ответа: ими helper сообщает о готовности.
    pub writes: Vec<(PathBuf, String)>,
}

impl FakeOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            ..Self::default()
        }
    }

    pub fn fail(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stderr: stderr.into(),
            ..Self::default()
        }
    }

    pub fn delayed(mut self, seconds: f64) -> Self {
        self.delay = seconds;
        self
    }

    pub fn writing(mut self, path: impl Into<PathBuf>, content: impl Into<String>) -> Self {
        self.writes.push((path.into(), content.into()));
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub argv: Vec<String>,
    pub cwd: String,
    pub home: Option<String>,
    pub compose_project: Option<String>,
}

struct Script {
    argv_prefix: Vec<String>,
    output: FakeOutput,
}

struct Shared {
    script: Vec<Script>,
    calls: Vec<Call>,
}

/// Заглушка CLI: каждый ответ выбирается по префиксу argv, первый подходящий.
pub struct FakeDocker {
    dir: tempfile::TempDir,
    program: PathBuf,
    shared: Arc<Mutex<Shared>>,
}

impl FakeDocker {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("docker");
        std::fs::write(&program, SHIM).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shared = Arc::new(Mutex::new(Shared {
            script: Vec::new(),
            calls: Vec::new(),
        }));
        let fake = Self {
            dir,
            program,
            shared,
        };
        fake.write_script();
        fake
    }

    pub fn docker(&self) -> Docker {
        Docker::new(&self.program)
    }

    pub fn on(&self, argv_prefix: &[&str], output: FakeOutput) {
        {
            let mut shared = self.shared.lock().unwrap();
            shared.script.push(Script {
                argv_prefix: argv_prefix.iter().map(|s| (*s).into()).collect(),
                output,
            });
        }
        self.write_script();
    }

    /// Ответ по умолчанию для любого не заскриптованного вызова.
    pub fn any(&self, output: FakeOutput) {
        self.on(&[], output);
    }

    fn write_script(&self) {
        let entries: Vec<_> = {
            let shared = self.shared.lock().unwrap();
            shared
                .script
                .iter()
                .map(|script| {
                    json!({
                        "argv": script.argv_prefix,
                        "status": script.output.status,
                        "stdout": script.output.stdout,
                        "stderr": script.output.stderr,
                        "delay": script.output.delay,
                        "writes": script.output.writes.iter().map(|(path, content)| json!({
                            "path": path.display().to_string(),
                            "content": content,
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect()
        };
        std::fs::write(
            self.dir.path().join("script.json"),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();
    }

    pub fn calls(&self) -> Vec<Call> {
        let path = self.dir.path().join("calls.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|value| Call {
                argv: value["argv"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| v.as_str().unwrap_or_default().to_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
                cwd: value["cwd"].as_str().unwrap_or_default().to_owned(),
                home: value["home"].as_str().map(str::to_owned),
                compose_project: value["compose_project"].as_str().map(str::to_owned),
            })
            .collect()
    }

    pub fn calls_starting(&self, prefix: &[&str]) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| {
                call.argv
                    .starts_with(&prefix.iter().map(|s| (*s).into()).collect::<Vec<String>>())
            })
            .collect()
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }
}

impl Default for FakeDocker {
    fn default() -> Self {
        Self::new()
    }
}

/// Скрипт читает `script.json` (список ответов) и `calls.jsonl` (журнал) рядом с собой.
const SHIM: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
root = os.path.dirname(os.path.abspath(__file__))
argv = sys.argv[1:]
call = {
    "argv": argv,
    "cwd": os.getcwd(),
    "home": os.environ.get("HOME"),
    "compose_project": os.environ.get("COMPOSE_PROJECT_NAME"),
}
with open(os.path.join(root, "calls.jsonl"), "a") as f:
    f.write(json.dumps(call) + "\n")
try:
    with open(os.path.join(root, "script.json")) as f:
        script = json.load(f)
except FileNotFoundError:
    script = []
entry = None
for candidate in script:
    prefix = candidate.get("argv", [])
    if argv[:len(prefix)] == prefix:
        entry = candidate
        break
if entry is None:
    sys.stderr.write("fake docker: no scripted response for %s\n" % " ".join(argv))
    sys.exit(127)
if entry.get("delay"):
    time.sleep(entry["delay"])
for write in entry.get("writes", []):
    path = write["path"]
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(write["content"])
if entry.get("stdout"):
    sys.stdout.write(entry["stdout"])
if entry.get("stderr"):
    sys.stderr.write(entry["stderr"])
sys.exit(entry.get("status", 0))
"#;

pub fn release_source(base: &str) -> ReleaseSource {
    ReleaseSource {
        api_base: format!("{base}/").parse().unwrap(),
        download_base: format!("{base}/").parse().unwrap(),
        repo: "Fenicu/canterlot".into(),
    }
}

/// Записи `SHA256SUMS` для набора файлов.
pub fn sums(files: &[(&str, &[u8])]) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for (name, bytes) in files {
        let digest = sha2::Sha256::digest(bytes);
        let mut hex = String::new();
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        let _ = writeln!(text, "{hex}  {name}");
    }
    text
}

pub fn btreemap(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

pub fn command_output(output: FakeOutput) -> CommandOutput {
    CommandOutput {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    }
}
