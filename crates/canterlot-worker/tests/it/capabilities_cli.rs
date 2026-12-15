use canterlot_hub::grpc::{KNOWN_CAPABILITIES, KNOWN_OPTIONAL_CAPABILITIES};
use canterlot_worker::config::WorkerConfig;
use canterlot_worker::session::{OPTIONAL_CAPABILITIES, advertised_capabilities};

/// Вход OpenCode объявляется только когда версия CLI проверена T0: на другой версии API
/// входа не обещан, и хаб не должен предлагать кнопку.
#[test]
fn the_open_code_login_capability_is_advertised_only_when_verified() {
    let config: WorkerConfig = toml::from_str(
        r#"
hub_url = "https://localhost:1"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/srv/store"
[opencode]
executable = "/opt/opencode"
"#,
    )
    .unwrap();
    let has = |login: bool| {
        advertised_capabilities(&config, login)
            .iter()
            .any(|cap| cap == "opencode_login_v1")
    };
    assert!(!has(false));
    assert!(has(true));
    assert!(OPTIONAL_CAPABILITIES.contains(&"opencode_login_v1"));
}

/// Множественный выбор Codex объявляется только при таблице `[codex]` в worker.toml.
#[test]
fn the_codex_multiple_choice_capability_is_advertised_only_with_the_codex_table() {
    use canterlot_worker::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1;
    let base = r#"
hub_url = "https://localhost:1"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "/srv/store"
"#;
    let without: WorkerConfig = toml::from_str(base).unwrap();
    assert!(
        !advertised_capabilities(&without, false)
            .iter()
            .any(|cap| cap == CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
    );
    let with: WorkerConfig = toml::from_str(&format!(
        "{base}\n[codex]\nexecutable = \"/usr/bin/codex\"\n"
    ))
    .unwrap();
    assert!(
        advertised_capabilities(&with, false)
            .iter()
            .any(|cap| cap == CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
    );
}

/// Хаб сохраняет у машины только знакомые ему возможности: предложенная воркером, но не
/// внесённая в список хаба молча пропадает из `machines.capabilities`, и функция не
/// включается (так 27.11 на проде не включилась проба слияния `git_merge_probe_v1`).
#[test]
fn every_offered_capability_is_known_to_the_hub() {
    let unknown: Vec<&str> = OPTIONAL_CAPABILITIES
        .iter()
        .copied()
        .filter(|c| !KNOWN_OPTIONAL_CAPABILITIES.contains(c) && !KNOWN_CAPABILITIES.contains(c))
        .collect();
    assert!(
        unknown.is_empty(),
        "the hub drops these capabilities: {unknown:?}"
    );
}

#[test]
fn capabilities_prints_optional_capabilities_and_production_harnesses() {
    let empty = tempfile::TempDir::new().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .arg("capabilities")
        .current_dir(empty.path())
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.ends_with('\n'));

    let mut capabilities = Vec::new();
    let mut harnesses = Vec::new();
    for line in stdout.lines() {
        match line.split_once(' ') {
            Some(("capability", name)) if !name.is_empty() && !name.contains(' ') => {
                assert!(harnesses.is_empty(), "capability после harness: {line}");
                capabilities.push(name);
            }
            Some(("harness", name)) if !name.is_empty() && !name.contains(' ') => {
                harnesses.push(name);
            }
            _ => panic!("неожиданная строка: {line:?}"),
        }
    }
    assert_eq!(capabilities, OPTIONAL_CAPABILITIES);
    assert!(capabilities.contains(&"claude_histories_v1"));
    assert!(capabilities.contains(&"path_probe_v1"));
    assert!(capabilities.contains(&"resource_lease_v1"));
    assert!(capabilities.contains(&"watchdog_v1"));
    assert!(capabilities.contains(&"inline_next_v1"));
    // Этот вывод идёт в EXPECT выпуска: отложенные каталоги навыков выпуск не
    // объявляет и на рукопожатии, поэтому требовать их от машины нельзя.
    assert!(
        !capabilities.contains(&"session_catalog_codex_v1"),
        "выпуск не должен требовать session_catalog_codex_v1: {capabilities:?}"
    );
    assert!(
        !capabilities.contains(&"session_catalog_pi_v1"),
        "выпуск не должен требовать session_catalog_pi_v1: {capabilities:?}"
    );
    assert!(
        !capabilities.contains(&"session_catalog_opencode_v1"),
        "выпуск не должен требовать session_catalog_opencode_v1: {capabilities:?}"
    );
    assert!(!OPTIONAL_CAPABILITIES.contains(&"session_catalog_codex_v1"));
    assert!(!OPTIONAL_CAPABILITIES.contains(&"session_catalog_pi_v1"));
    assert!(!OPTIONAL_CAPABILITIES.contains(&"session_catalog_opencode_v1"));
    assert_eq!(harnesses, ["claude_code", "codex", "opencode", "pi"]);
    assert!(std::fs::read_dir(empty.path()).unwrap().next().is_none());
}

#[test]
fn capabilities_is_listed_in_help() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout
            .lines()
            .any(|line| line.trim_start().starts_with("capabilities")),
        "{stdout}"
    );
}
