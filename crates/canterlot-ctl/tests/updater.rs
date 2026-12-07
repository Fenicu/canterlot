//! Обновление compose-установки: запись прогона, проверки, API сокета и helper.
//! Docker всегда поддельный: тесты запускают скрипт-заглушку вместо настоящего CLI.

mod updater_support;

use canterlot_ctl::updater::record::{self, RunRecord, State};

#[test]
fn run_record_round_trips_with_schema_and_steps() {
    let dir = tempfile::tempdir().unwrap();
    let mut rec = RunRecord::new("00000000-0000-7000-8000-0000000000aa", "1.0.0", "1.1.0");
    rec.step("preflight ok");
    rec.state = State::Downloading;
    record::save(dir.path(), &rec).unwrap();

    let text = std::fs::read_to_string(record::run_path(dir.path())).unwrap();
    assert!(text.contains("\"schema\": 1"), "{text}");
    assert!(text.contains("\"from\": \"1.0.0\""), "{text}");
    let loaded = record::load(dir.path()).unwrap().unwrap();
    assert_eq!(loaded, rec);
    // Временных файлов рядом не осталось.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["run.json"]);

    record::save(dir.path(), &rec).unwrap();
    assert_eq!(record::load(dir.path()).unwrap().unwrap(), rec);
}

#[test]
fn absent_record_is_none_and_broken_record_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(record::load(dir.path()).unwrap().is_none());
    std::fs::write(record::run_path(dir.path()), b"{not json").unwrap();
    assert!(record::load(dir.path()).is_err());
}

#[test]
fn unknown_state_survives_a_round_trip() {
    // Запись новее этого бинаря: состояние показывается как есть, а не теряется.
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{
        "schema": 7,
        "id": "run-1",
        "from": "1.0.0",
        "target": "1.1.0",
        "state": "probing_quantum",
        "started_at": "2026-01-02T03:04:05Z"
    }"#;
    std::fs::write(record::run_path(dir.path()), text).unwrap();
    let rec = record::load(dir.path()).unwrap().unwrap();
    assert_eq!(rec.state, State::Other("probing_quantum".into()));
    assert_eq!(rec.schema, 7);
    assert!(rec.steps.is_empty() && rec.helper.is_none() && !rec.sticky_no_restore);
    record::save(dir.path(), &rec).unwrap();
    let again = std::fs::read_to_string(record::run_path(dir.path())).unwrap();
    assert!(again.contains("\"state\": \"probing_quantum\""), "{again}");
}

#[test]
fn record_without_schema_reads_as_version_one() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{
        "id": "run-1",
        "from": "1.0.0",
        "target": "1.1.0",
        "state": "done",
        "started_at": "2026-01-02T03:04:05Z"
    }"#;
    std::fs::write(record::run_path(dir.path()), text).unwrap();
    assert_eq!(record::load(dir.path()).unwrap().unwrap().schema, 1);
}

#[test]
fn run_log_is_capped_and_keeps_the_tail() {
    let dir = tempfile::tempdir().unwrap();
    let id = "run-log";
    let line = "x".repeat(4096);
    for _ in 0..80 {
        record::append_log(dir.path(), id, &line).unwrap();
    }
    let log = record::log_path(dir.path(), id);
    let size = std::fs::metadata(&log).unwrap().len() as usize;
    assert!(size <= record::LOG_CAP, "{size}");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.len() >= record::LOG_CAP / 2, "{}", text.len());
    assert!(text.ends_with('\n'));
    // Журнал начинается с целой строки: обрезка прошла по границе символа.
    assert!(!text.starts_with('x') || text.len() > 4090);
}

use std::time::Duration;

use canterlot_ctl::{error::CtlError, updater::docker::Invocation};
use updater_support::{FakeDocker, FakeOutput};

#[tokio::test]
async fn docker_shim_sees_argv_cwd_and_home() {
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok("{}"));
    let cwd = tempfile::tempdir().unwrap();
    let env = vec![("HOME".to_owned(), "/home/owner".to_owned())];
    let out = fake
        .docker()
        .run(Invocation::args(&["info"]).cwd(cwd.path()).env(&env))
        .await
        .unwrap();
    assert_eq!(out.status, 0);
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].argv, ["info"]);
    assert_eq!(calls[0].cwd, cwd.path().display().to_string());
    assert_eq!(calls[0].home.as_deref(), Some("/home/owner"));
}

#[tokio::test]
async fn docker_timeout_stops_the_shim() {
    let fake = FakeDocker::new();
    fake.on(&["compose"], FakeOutput::ok("").delayed(5.0));
    let err = fake
        .docker()
        .run(Invocation::args(&["compose", "up", "-d"]).timeout(Duration::from_millis(50)))
        .await
        .unwrap_err();
    assert!(matches!(err, CtlError::CommandTimeout { .. }), "{err}");
}

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use canterlot_ctl::{
    cli::Version,
    updater::{
        docker::{Compose, Container},
        preflight::{self, SelfCheck},
    },
};
use serde_json::{Value, json};

fn compose_file(v: &str) -> String {
    format!("# canterlot {v}: test stack\nservices: {{}}\n")
}

fn version_json() -> String {
    json!({
        "Client": {"ApiVersion": "1.47"},
        "Server": {"ApiVersion": "1.47", "MinAPIVersion": "1.24", "Os": "linux", "Arch": "amd64"}
    })
    .to_string()
}

fn info_json(security: &[&str]) -> String {
    json!({
        "DockerRootDir": "/srv/docker",
        "SecurityOptions": security,
        "OperatingSystem": "Debian GNU/Linux 12",
        "OSType": "linux",
        "ServerVersion": "28.0.1",
        "Architecture": "x86_64"
    })
    .to_string()
}

fn self_json(install: &Path, _home: &str) -> Value {
    json!({
        "Id": "self-id",
        "Name": "/canterlot-aio-updater-1",
        "Config": {
            "Image": "registry.example/canterlot-updater@sha256:aaaa",
            "Labels": {
                "com.docker.compose.service": "updater",
                "com.docker.compose.project": "canterlot-aio",
                "com.docker.compose.project.working_dir": install.display().to_string(),
                "com.docker.compose.project.config_files": format!("{}/compose.yaml,{}/compose.updater.yaml", install.display(), install.display()),
                "com.docker.compose.project.environment_file": format!("{}/.env", install.display())
            },
            "Env": ["HOME=/root"]
        },
        "State": {"Status": "running", "Running": true},
        "Mounts": [{"Type": "bind", "Source": install.display().to_string(), "Destination": "/install"}]
    })
}

fn self_check_fixture(install: &Path) -> SelfCheck {
    SelfCheck {
        available: true,
        reason: None,
        installed: Some(Version::parse("1.2.0").unwrap()),
        self_id: "self-id".into(),
        self_image: "registry.example/canterlot-updater@sha256:aaaa".into(),
        project: "canterlot-aio".into(),
        install_host: install.to_path_buf(),
        workdir: install.to_path_buf(),
        config_files: vec![
            install.join("compose.yaml"),
            install.join("compose.updater.yaml"),
        ],
        env_file: Some(install.join(".env")),
        home: Some(PathBuf::from("/home/owner")),
    }
}

#[tokio::test]
async fn self_check_reports_unavailable_on_rootless() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&["name=rootless"])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    fake.on(
        &["inspect"],
        FakeOutput::ok(json!([self_json(install.path(), "/home/owner")]).to_string()),
    );
    let check = preflight::self_check_with(
        &fake.docker(),
        install.path(),
        Some("self-host"),
        Some(Path::new("/home/owner")),
    )
    .await;
    assert!(!check.available);
    assert_eq!(check.reason.as_deref(), Some("rootless_docker"));
}

#[tokio::test]
async fn self_check_reads_installed_version_and_owner_invocation() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.3")).unwrap();
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    fake.on(
        &["inspect"],
        FakeOutput::ok(json!([self_json(install.path(), "/home/owner")]).to_string()),
    );
    let check = preflight::self_check_with(
        &fake.docker(),
        install.path(),
        Some("self-host"),
        Some(Path::new("/home/owner")),
    )
    .await;
    assert!(check.available, "{check:?}");
    assert_eq!(check.installed.as_ref().map(Version::as_str), Some("1.2.3"));
    assert_eq!(check.project, "canterlot-aio");
    assert_eq!(check.install_host, install.path());
    assert_eq!(check.workdir, install.path());
    assert_eq!(check.config_files.len(), 2);
    assert_eq!(check.home.as_deref(), Some(Path::new("/home/owner")));
}

#[test]
fn preflight_refuses_half_updated() {
    let installed = Version::parse("1.1.0").unwrap();
    let hub = Version::parse("1.0.0").unwrap();
    let target = Version::parse("1.2.0").unwrap();
    let refusal = preflight::check_versions(&installed, &hub, &target, None).unwrap_err();
    assert_eq!(refusal.code, "half_updated");
    // Повтор той же цели после прерванного прогона не блокируется.
    let mut retry = RunRecord::new("run-1", "1.0.0", "1.2.0");
    retry.state = canterlot_ctl::updater::record::State::Failed;
    preflight::check_versions(&installed, &hub, &target, Some(&retry)).unwrap();
}

#[test]
fn preflight_refuses_downgrade_and_equal_target() {
    let installed = Version::parse("1.2.0").unwrap();
    let hub = installed.clone();
    for target in ["1.1.9", "1.2.0"] {
        let refusal =
            preflight::check_versions(&installed, &hub, &Version::parse(target).unwrap(), None)
                .unwrap_err();
        assert_eq!(refusal.code, "downgrade_refused", "{target}");
    }
    preflight::check_versions(&installed, &hub, &Version::parse("1.3.0").unwrap(), None).unwrap();
}

#[test]
fn preflight_refuses_a_sticky_target_but_allows_its_retry() {
    let installed = Version::parse("1.2.0").unwrap();
    let hub = installed.clone();
    let mut record = RunRecord::new("run-1", "1.2.0", "1.3.0");
    record.state = canterlot_ctl::updater::record::State::Failed;
    record.sticky_no_restore = true;
    let same = Version::parse("1.3.0").unwrap();
    let other = Version::parse("1.4.0").unwrap();
    preflight::check_versions(&installed, &hub, &same, Some(&record)).unwrap();
    assert_eq!(
        preflight::check_versions(&installed, &hub, &other, Some(&record))
            .unwrap_err()
            .code,
        "no_restore"
    );
}

fn service(_name: &str, image: &str, env: Value, bind: &str) -> Value {
    json!({
        "image": image,
        "environment": env,
        "volumes": [{"type": "bind", "source": bind, "target": "/workspace"}]
    })
}

fn container(name: &str, id: &str, image: &str, env: &[&str], bind: &str) -> Value {
    json!({
        "Id": id,
        "Name": format!("/canterlot-aio-{name}-1"),
        "Config": {
            "Image": image,
            "Labels": {
                "com.docker.compose.service": name,
                "com.docker.compose.project": "canterlot-aio"
            },
            "Env": env
        },
        "State": {"Status": "running", "Running": true},
        "Mounts": [{"Type": "bind", "Source": bind, "Destination": "/workspace"}]
    })
}

#[tokio::test]
async fn preflight_refuses_environment_mismatch() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    std::fs::write(install.path().join("compose.updater.yaml"), "").unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    let check = self_check_fixture(install.path());
    let fake = FakeDocker::new();
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\nworker-id\n"),
    );
    fake.on(
        &["inspect", "--type", "container"],
        FakeOutput::ok(
            json!([
                self_json(install.path(), "/home/owner"),
                container(
                    "hub",
                    "hub-id",
                    "registry.example/hub@sha256:bbbb",
                    &["A=1"],
                    "/home/owner/projects"
                ),
                // Владелец создавал контейнер с другим HOME: `~` раскрылся иначе.
                container(
                    "worker",
                    "worker-id",
                    "registry.example/worker@sha256:cccc",
                    &["A=1"],
                    "/home/owner/projects"
                )
            ])
            .to_string(),
        ),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok(
            json!({"services": {
                "hub": service("hub", "registry.example/hub@sha256:bbbb", json!({"A": "1"}), "/home/owner/projects"),
                "worker": service("worker", "registry.example/worker@sha256:cccc", json!({"A": "1"}), "/root/projects")
            }})
            .to_string(),
        ),
    );
    let refusal = preflight::reproduce(&fake.docker(), &check, Path::new("/state"))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "environment_mismatch");
    let detail = refusal.detail.unwrap_or_default();
    assert!(detail.contains("worker:/workspace"), "{detail}");
    assert!(!detail.contains("/root/projects"), "{detail}");
}

#[tokio::test]
async fn low_disk_is_refused() {
    let check = self_check_fixture(Path::new("/srv/canterlot"));
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(
        &["volume", "inspect"],
        FakeOutput::ok("/srv/docker/volumes/canterlot-aio_backups/_data\n"),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok("Filesystem 1-blocks Used Available Capacity Mounted on\n/dev/sda 100 1 1000000 1% /srv/docker\n"),
    );
    fake.on(
        &["manifest", "inspect"],
        FakeOutput::ok(
            json!({"config": {"size": 1_000_000_000u64}, "layers": [{"size": 2_000_000_000u64}]})
                .to_string(),
        ),
    );
    fake.on(&["exec", "pg-id"], FakeOutput::ok(""));
    let env = preflight::Environment {
        compose: Compose {
            project: "canterlot-aio".into(),
            workdir: PathBuf::from("/srv/canterlot"),
            files: vec![PathBuf::from("/srv/canterlot/compose.yaml")],
            env_file: None,
            home: Some(PathBuf::from("/home/owner")),
        },
        containers: vec![Container::default()],
        services: BTreeMap::new(),
    };
    let refusal = preflight::check_disk(
        &fake.docker(),
        &check,
        &env,
        &["registry.example/hub@sha256:bbbb".into()],
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "low_disk");
}
