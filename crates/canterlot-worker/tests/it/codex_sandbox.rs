//! Проба песочницы Codex: двойник `codex sandbox` отвечает так, как настоящий на машине,
//! где песочница работает, не стартует или не запрещает запись.

use std::{path::PathBuf, time::Duration};

use canterlot_worker::{
    adapter::{
        self,
        codex::{
            CodexCatalog, discover,
            sandbox::{self, PROBE_TIMEOUT},
            version::CliVersion,
        },
    },
    config::{CodexConfig, WorkerConfig},
};
use tempfile::TempDir;

use crate::fake_exec;

/// Общее начало двойника: только `sandbox -c sandbox_mode="read-only" -- команда`;
/// после разбора `$@` — команда внутри песочницы.
const ENTRY: &str = r#"#!/bin/sh
[ "$1" = sandbox ] || { echo "unexpected: $*" >&2; exit 64; }
[ "$2" = -c ] && [ "$3" = 'sandbox_mode="read-only"' ] && [ "$4" = -- ] || { echo "bad args: $*" >&2; exit 64; }
printf '%s' "$CODEX_HOME" > "$0.home"
shift 4
"#;

/// Песочница, которая читает всё и отвергает любую запись. `$5` команды записи — цель.
const WORKING: &str = r#"case "$1" in
  /bin/cat) exec "$@" ;;
esac
echo ran
echo "sh: 1: cannot create $5: Read-only file system" >&2
exit 2
"#;

/// Читает, а команду записи заканчивает по-своему: `$5` — цель.
fn writes_as(ending: &str) -> Fake {
    Fake::new(&format!(
        "case \"$1\" in /bin/cat) exec \"$@\" ;; esac\necho ran\n{ending}\n"
    ))
}

/// Свой каталог вне `/dev`: гейт кладёт `TMPDIR` в `/dev/shm`, а такую пробу воркер отвергает.
fn temp() -> TempDir {
    tempfile::tempdir_in("/tmp").unwrap()
}

struct Fake {
    dir: TempDir,
    exe: PathBuf,
}

impl Fake {
    fn new(body: &str) -> Self {
        let dir = temp();
        let exe = dir.path().join("fake-codex");
        fake_exec::write_executable(&exe, format!("{ENTRY}{body}"), 0o700);
        Self { dir, exe }
    }

    fn scratch(&self) -> PathBuf {
        self.dir.path().join("scratch")
    }

    async fn probe(&self) -> &'static str {
        sandbox::probe(&self.exe, &self.scratch(), PROBE_TIMEOUT).await
    }
}

#[tokio::test]
async fn sandbox_probe_ok() {
    let fake = Fake::new(WORKING);
    assert_eq!(fake.probe().await, "");
    // Дом пробы свой, внутри её временного каталога: конфигурация владельца не участвует.
    let home = std::fs::read_to_string(fake.dir.path().join("fake-codex.home")).unwrap();
    assert!(
        PathBuf::from(&home).starts_with(fake.scratch()),
        "CODEX_HOME={home}"
    );
    // Проба убирает за собой.
    assert_eq!(std::fs::read_dir(fake.scratch()).unwrap().count(), 0);
}

#[tokio::test]
async fn sandbox_probe_read_fails_unavailable() {
    let fake = Fake::new("echo 'something broke' >&2\nexit 1\n");
    assert_eq!(fake.probe().await, "sandbox_read_failed");
}

#[tokio::test]
async fn sandbox_probe_namespace_denial_is_named() {
    for line in [
        "bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.",
        "bwrap: Failed to make / slave: Permission denied",
        "bwrap: Can't mount proc on /newroot/proc: Operation not permitted",
        "bwrap: setting up uid map: Permission denied",
    ] {
        let fake = Fake::new(&format!("cat >&2 <<'END'\n{line}\nEND\nexit 1\n"));
        assert_eq!(fake.probe().await, "bwrap_namespace_denied", "{line}");
    }
}

#[tokio::test]
async fn sandbox_probe_write_not_denied_unavailable() {
    // Песочницы нет вовсе: запись проходит.
    let open = Fake::new("exec \"$@\"\n");
    assert_eq!(open.probe().await, "sandbox_write_not_denied");
    // Запись «удалась» внутри, но на диск не дошла: для режима «только чтение» это тоже не запрет.
    let private = Fake::new("case \"$1\" in /bin/cat) exec \"$@\" ;; esac\necho ran\nexit 0\n");
    assert_eq!(private.probe().await, "sandbox_write_not_denied");
}

#[tokio::test]
async fn sandbox_probe_write_that_never_ran_is_not_a_denial() {
    // Чтение прошло, а команда записи внутри песочницы так и не запустилась.
    let fake = Fake::new("case \"$1\" in /bin/cat) exec \"$@\" ;; esac\nexit 1\n");
    assert_eq!(fake.probe().await, "sandbox_read_failed");
}

#[tokio::test]
async fn sandbox_probe_names_each_kind_of_denial() {
    // dash и bash как `sh`; EROFS у bubblewrap, EACCES у Landlock, EPERM у seccomp.
    for line in [
        "sh: 1: cannot create $5: Read-only file system",
        "sh: 1: cannot create $5: Permission denied",
        "sh: 1: cannot create $5: Operation not permitted",
        "sh: line 1: $5: Read-only file system",
    ] {
        let fake = writes_as(&format!("echo \"{line}\" >&2\nexit 1"));
        assert_eq!(fake.probe().await, "", "{line}");
    }
}

/// Запись не прошла, но не из-за запрета: изоляция этим не доказана.
#[tokio::test]
async fn sandbox_probe_unknown_write_outcome_is_unavailable() {
    for ending in [
        // Сигнал.
        "kill -KILL $$",
        // Посторонняя ошибка ввода-вывода и переполненный диск.
        r#"echo "sh: 1: cannot create $5: Input/output error" >&2; exit 2"#,
        r#"echo "sh: 1: cannot create $5: No space left on device" >&2; exit 2"#,
        // Неизвестный исход без слова о цели.
        "exit 1",
        // Запрет, но не про цель записи.
        r#"echo "bwrap: something: Permission denied" >&2; exit 1"#,
    ] {
        let fake = writes_as(ending);
        assert_eq!(fake.probe().await, "sandbox_probe_failed", "{ending}");
    }
}

/// Codex в песочнице подменяет `/dev`, и каталог пробы там читался бы как «чтение не прошло».
#[tokio::test]
async fn sandbox_probe_refuses_a_scratch_dir_the_sandbox_masks() {
    let fake = Fake::new(WORKING);
    let scratch = tempfile::tempdir_in("/dev/shm").unwrap();
    assert_eq!(
        sandbox::probe(&fake.exe, scratch.path(), PROBE_TIMEOUT).await,
        "sandbox_probe_failed"
    );
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
    assert!(!fake.dir.path().join("fake-codex.home").exists());
}

#[tokio::test]
async fn sandbox_probe_without_the_entry_is_unavailable() {
    let dir = temp();
    let missing = dir.path().join("no-such-codex");
    assert_eq!(
        sandbox::probe(&missing, &dir.path().join("scratch"), PROBE_TIMEOUT).await,
        "sandbox_entry_missing"
    );
    let old = Fake::new("");
    fake_exec::write_executable(
        &old.exe,
        "#!/bin/sh\necho \"error: unrecognized subcommand 'sandbox'\" >&2\nexit 2\n",
        0o700,
    );
    assert_eq!(old.probe().await, "sandbox_entry_missing");
}

#[tokio::test]
async fn sandbox_probe_timeout_unavailable() {
    // `tail -f` не кончается сам: ответ даёт только срок пробы.
    let fake = Fake::new("exec tail -f /dev/null\n");
    let reason = sandbox::probe(&fake.exe, &fake.scratch(), Duration::from_millis(300)).await;
    assert_eq!(reason, "sandbox_probe_timeout");
}

fn codex_catalog(sandbox_unavailable: &'static str) -> CodexCatalog {
    CodexCatalog {
        version: CliVersion::Verified("0.172.0".into()),
        models: Vec::new(),
        sandbox_unavailable,
    }
}

#[test]
fn catalog_drops_read_only_when_unavailable() {
    let catalog = codex_catalog("bwrap_namespace_denied");
    let entries = adapter::catalog_with(None, None, Some(&catalog), None, None);
    let entry = entries.iter().find(|e| e.harness == "codex").unwrap();
    assert_eq!(entry.permission_modes, ["owner", "ask", "bypass"]);

    let config: WorkerConfig = toml::from_str(
        r#"
hub_url = "https://localhost:1"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/srv/store"
[codex]
"#,
    )
    .unwrap();
    let report = canterlot_worker::machine::build_report(&config, &entries);
    let codex = report
        .harnesses
        .iter()
        .find(|h| h.harness == "codex")
        .unwrap();
    assert_eq!(codex.sandbox_unavailable, "bwrap_namespace_denied");
    assert_eq!(codex.permission_modes, ["owner", "ask", "bypass"]);

    let working = codex_catalog("");
    let entries = adapter::catalog_with(None, None, Some(&working), None, None);
    let entry = entries.iter().find(|e| e.harness == "codex").unwrap();
    assert_eq!(
        entry.permission_modes,
        ["owner", "ask", "bypass", "read_only"]
    );
}

/// Двойник целиком: версия, `model/list` по JSON-RPC и неработающая песочница.
const NO_SANDBOX_CLI: &str = r#"#!/usr/bin/env python3
import json, sys
if '--version' in sys.argv:
    print('codex-cli 0.172.0'); sys.exit(0)
if sys.argv[1:2] == ['sandbox']:
    sys.stderr.write('bwrap: No permissions to create a new namespace\n'); sys.exit(1)
model = {"id": "gpt-6.1-sol", "model": "gpt-6.1-sol", "displayName": "gpt-6.1-sol",
         "description": "d", "hidden": False, "isDefault": True, "defaultReasoningEffort": "low",
         "supportedReasoningEfforts": [{"reasoningEffort": "low", "description": "l"}],
         "inputModalities": ["text"]}
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get('method') == 'initialize':
        print(json.dumps({'id': msg['id'], 'result': {}}), flush=True)
    elif msg.get('method') == 'model/list':
        print(json.dumps({'id': msg['id'], 'result': {'data': [model], 'nextCursor': None}}), flush=True)
"#;

#[tokio::test]
async fn codex_discovery_probes_the_sandbox() {
    let dir = temp();
    let exe = dir.path().join("fake-codex");
    fake_exec::write_executable(&exe, NO_SANDBOX_CLI, 0o700);
    let config = CodexConfig {
        executable: exe,
        ..Default::default()
    };
    let catalog = discover(&config, dir.path()).await.unwrap();
    assert_eq!(catalog.sandbox_unavailable, "bwrap_namespace_denied");
    assert_eq!(catalog.models().len(), 1);
}
