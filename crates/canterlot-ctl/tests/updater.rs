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
use std::sync::Arc;

use updater_support::{Call, FakeDocker, FakeOutput, ReleaseServer};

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

fn compose_with_image(v: &str, image: &str) -> String {
    format!("# canterlot {v}: test stack\nservices:\n  hub:\n    image: {image}\n")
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
        "Mounts": [
            {"Type": "bind", "Source": install.display().to_string(), "Destination": "/install"},
            {
                "Type": "volume",
                "Name": "custom-state-vol",
                "Source": "/var/lib/docker/volumes/canterlot-aio_updater-state/_data",
                "Destination": "/state"
            },
            {
                "Type": "volume",
                "Name": "custom-run-vol",
                "Source": "/var/lib/docker/volumes/canterlot-aio_updater-run/_data",
                "Destination": "/run/updater"
            }
        ]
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
        state_volume: "custom-state-vol".into(),
        run_volume: "custom-run-vol".into(),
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

#[tokio::test]
async fn self_check_refuses_config_files_outside_the_install_dir() {
    let install = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    let mut own = self_json(install.path(), "/home/owner");
    own["Config"]["Labels"]["com.docker.compose.project.config_files"] = json!(format!(
        "{}/compose.yaml,{}/compose.grpc.yaml",
        install.path().display(),
        outside.path().display()
    ));
    fake.on(&["inspect"], FakeOutput::ok(json!([own]).to_string()));
    let check = preflight::self_check_with(
        &fake.docker(),
        install.path(),
        Some("self-host"),
        Some(Path::new("/home/owner")),
    )
    .await;
    assert!(!check.available);
    assert_eq!(
        check.reason.as_deref(),
        Some("config_files_outside_install")
    );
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
    retry.files_replaced = true;
    preflight::check_versions(&installed, &hub, &target, Some(&retry)).unwrap();
    // Отказ до замены файлов повторяется целиком, а не как продолжение.
    retry.files_replaced = false;
    assert_eq!(
        preflight::check_versions(&installed, &hub, &target, Some(&retry))
            .unwrap_err()
            .code,
        "half_updated"
    );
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
fn preflight_allows_a_retry_when_files_are_already_new() {
    // Прогон прервался после замены файлов: установка уже 1.1.0, хаб ещё 1.0.0.
    let installed = Version::parse("1.1.0").unwrap();
    let hub = Version::parse("1.0.0").unwrap();
    let target = Version::parse("1.1.0").unwrap();
    let mut record = RunRecord::new("run-1", "1.0.0", "1.1.0");
    record.state = RunState::Failed;
    record.files_replaced = true;
    preflight::check_versions(&installed, &hub, &target, Some(&record)).unwrap();
    assert_eq!(
        preflight::check_versions(&installed, &hub, &target, None)
            .unwrap_err()
            .code,
        "half_updated"
    );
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

#[test]
fn sticky_block_lifts_when_the_failed_target_is_running() {
    // Прогон на 1.3.0 потерял helper и стал липким, но стек поднялся на 1.3.0 сам.
    let installed = Version::parse("1.3.0").unwrap();
    let hub = installed.clone();
    let mut record = RunRecord::new("run-1", "1.2.0", "1.3.0");
    record.state = RunState::Failed;
    record.files_replaced = true;
    record.sticky_no_restore = true;
    let next = Version::parse("1.3.1").unwrap();
    preflight::check_versions(&installed, &hub, &next, Some(&record)).unwrap();

    // Пока на хосте не та версия, что в записи, запрет остаётся.
    let mut other = record.clone();
    other.target = "1.2.0".into();
    assert_eq!(
        preflight::check_versions(&installed, &hub, &next, Some(&other))
            .unwrap_err()
            .code,
        "no_restore"
    );
    // Хаб ещё старой версии: это половинчатое обновление, а не снятый запрет.
    let old_hub = Version::parse("1.2.0").unwrap();
    assert_eq!(
        preflight::check_versions(&installed, &old_hub, &next, Some(&record))
            .unwrap_err()
            .code,
        "half_updated"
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
    let refusal = preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "environment_mismatch");
    let detail = refusal.detail.unwrap_or_default();
    assert!(detail.contains("worker:/workspace"), "{detail}");
    assert!(!detail.contains("/root/projects"), "{detail}");
}

#[tokio::test]
async fn preflight_ignores_a_declared_service_without_a_container() {
    // `docker container prune` убирает завершённые one-shot сервисы (`init`, `secrets`):
    // их отсутствие — не расхождение, иначе обновление после чистки не пройдёт никогда.
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    std::fs::write(install.path().join("compose.updater.yaml"), "").unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    let check = self_check_fixture(install.path());
    let fake = FakeDocker::new();
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\n"),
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
                )
            ])
            .to_string(),
        )
        .times(1),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok(
            json!({"services": {
                "hub": service("hub", "registry.example/hub@sha256:bbbb", json!({"A": "1"}), "/home/owner/projects"),
                "init": service("init", "registry.example/hub@sha256:bbbb", json!({}), "/home/owner/projects"),
                "updater": service("updater", "registry.example/canterlot-updater@sha256:dddd", json!({}), "/home/owner/projects")
            }})
            .to_string(),
        ),
    );
    preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap();

    // Обратная проверка остаётся: работающий сервис, которого нет в файлах, — расхождение.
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
    let refusal = preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "environment_mismatch");
    assert!(
        refusal
            .detail
            .unwrap_or_default()
            .contains("worker:service")
    );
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
    let mut postgres = Container {
        id: "pg-id".into(),
        ..Container::default()
    };
    postgres
        .config
        .labels
        .insert("com.docker.compose.service".into(), "postgres".into());
    let env = preflight::Environment {
        compose: Compose {
            project: "canterlot-aio".into(),
            workdir: PathBuf::from("/srv/canterlot"),
            files: vec![PathBuf::from("/srv/canterlot/compose.yaml")],
            env_file: None,
            home: Some(PathBuf::from("/home/owner")),
        },
        containers: vec![postgres],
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

use canterlot_ctl::release::ReleaseSource;
use canterlot_ctl::updater::{
    Config,
    record::{self as run_record, State as RunState},
    serve::{Serve, api},
};

fn plain_container(service: &str, id: &str, image: &str, env: &[&str]) -> Value {
    json!({
        "Id": id,
        "Name": format!("/canterlot-aio-{service}-1"),
        "Config": {
            "Image": image,
            "Labels": {
                "com.docker.compose.service": service,
                "com.docker.compose.project": "canterlot-aio"
            },
            "Env": env
        },
        "State": {"Status": "running", "Running": true},
        "Mounts": []
    })
}

fn stack_config(updater_image: &str) -> String {
    json!({"services": {
        "hub": {"image": "registry.example/hub@sha256:bbbb", "environment": {"A": "1"}, "volumes": []},
        "worker": {"image": "registry.example/worker@sha256:cccc", "environment": {"A": "1"}, "volumes": []},
        "postgres": {"image": "postgres@sha256:eeee", "environment": {}, "volumes": []},
        "updater": {"image": updater_image, "environment": {}, "volumes": []}
    }})
    .to_string()
}

const NEW_UPDATER: &str = "registry.example/canterlot-updater@sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

fn script_stack(fake: &FakeDocker, install: &Path) {
    script_stack_with(fake, install, &stack_config(NEW_UPDATER));
}

fn script_stack_with(fake: &FakeDocker, install: &Path, config: &str) {
    script_stack_full(fake, install, config, FakeOutput::ok(""));
}

fn script_stack_full(fake: &FakeDocker, install: &Path, config: &str, pull: FakeOutput) {
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    fake.on(
        &["inspect", "--type", "container"],
        FakeOutput::ok(
            json!([
                self_json(install, "/home/owner"),
                plain_container(
                    "hub",
                    "hub-id",
                    "registry.example/hub@sha256:bbbb",
                    &["A=1"]
                ),
                plain_container(
                    "worker",
                    "worker-id",
                    "registry.example/worker@sha256:cccc",
                    &["A=1"]
                ),
                plain_container("postgres", "pg-id", "postgres@sha256:eeee", &[])
            ])
            .to_string(),
        ),
    );
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\nworker-id\npg-id\n"),
    );
    fake.on(
        &["run", "--rm", "--network", "none", "--read-only", "--entrypoint", "df"],
        FakeOutput::ok("Filesystem 1-blocks Used Available Capacity Mounted on\n/dev/sda 100 1 500000000000 1% /srv/docker\n"),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok(config).compose_config_requires_base(),
    );
    fake.on(
        &["manifest", "inspect"],
        FakeOutput::ok(
            json!({"config": {"size": 10_000_000u64}, "layers": [{"size": 20_000_000u64}]})
                .to_string(),
        ),
    );
    fake.on(
        &["volume", "inspect"],
        FakeOutput::ok("/srv/docker/volumes/canterlot-aio_backups/_data\n"),
    );
    fake.on(
        &["exec", "pg-id"],
        FakeOutput::ok("1000000\t/var/lib/postgresql\n"),
    );
    fake.on(&["pull", NEW_UPDATER], pull);
    fake.on(&["run", "-d"], FakeOutput::ok("helper-id\n"));
    fake.on(&["rm", "-f"], FakeOutput::ok(""));
}

fn write_install(install: &Path) {
    std::fs::write(install.join("compose.yaml"), compose_file("1.0.0")).unwrap();
    std::fs::write(install.join("compose.updater.yaml"), compose_file("1.0.0")).unwrap();
    std::fs::write(install.join(".env"), "A=1\n").unwrap();
}

fn serve_config(
    fake: &FakeDocker,
    install: &Path,
    state: &Path,
    release: ReleaseSource,
    run_dir: &Path,
) -> Config {
    Config {
        state: state.to_path_buf(),
        install: install.to_path_buf(),
        run_dir: run_dir.to_path_buf(),
        release,
        docker: fake.docker(),
        host_home: Some(PathBuf::from("/home/owner")),
        hostname: Some("self-host".into()),
        prepare_timeout: Duration::from_secs(100),
    }
}

fn release_files(v: &str) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("compose.yaml", compose_file(v).into_bytes()),
        ("compose.updater.yaml", compose_file(v).into_bytes()),
    ]
}

async fn ready_serve(
    fake: &FakeDocker,
    install: &Path,
    state: &Path,
    release: ReleaseSource,
    run_dir: &Path,
) -> Arc<Serve> {
    let config = serve_config(fake, install, state, release, run_dir);
    Arc::new(Serve::open(config).await.unwrap())
}

#[tokio::test]
async fn apply_downloads_verifies_and_hands_off_to_helper() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;

    let accepted = serve.apply("1.1.0", "1.0.0", "req-apply").await.unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    assert!(!accepted.run_id.is_empty());
    let record = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(record.id, accepted.run_id);
    assert_eq!(record.state, RunState::Applying);
    assert_eq!(record.target, "1.1.0");
    assert_eq!(record.helper.as_deref(), Some("helper-id"));

    // Файлы установки до helper не тронуты, новые лежат в /state.
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
    let release_dir = state.path().join("release-1.1.0");
    assert!(release_dir.join("compose.yaml").is_file());

    // Проверка нового стека видит файлы в томе состояния, а не по пути `/state` хоста,
    // и монтирует каталог установки только на чтение.
    let configs = fake.calls_starting(&["run", "--rm"]);
    let new_stack = configs
        .iter()
        .find(|call| {
            call.argv
                .iter()
                .any(|arg| arg.contains("/state/release-1.1.0/compose.yaml"))
        })
        .unwrap_or_else(|| panic!("no combined new-stack config call: {configs:#?}"));
    let joined = new_stack.argv.join(" ");
    assert!(joined.contains("custom-state-vol:/state:ro"), "{joined}");
    assert!(
        joined.contains(&format!(
            "{}:{}:ro",
            install.path().display(),
            install.path().display()
        )),
        "{joined}"
    );
    assert!(!joined.contains("/state:/state"), "{joined}");
    assert!(joined.contains("--project-directory"), "{joined}");
    assert!(
        joined.contains("/state/release-1.1.0/compose.updater.yaml"),
        "{joined}"
    );

    let run = fake.calls_starting(&["run", "-d"]);
    assert_eq!(run.len(), 1, "{:?}", fake.calls());
    let pulled = fake.calls_starting(&["pull"]);
    assert_eq!(pulled.len(), 1, "{:?}", fake.calls());
    assert_eq!(pulled[0].argv, ["pull", NEW_UPDATER]);
    let argv = &run[0].argv;
    assert!(argv.contains(&"--pull".to_owned()));
    assert!(argv.contains(&"--network".to_owned()));
    assert!(argv.contains(&"none".to_owned()));
    assert!(argv.contains(&"--read-only".to_owned()));
    assert!(
        argv.windows(2).any(|pair| pair == ["--tmpfs", "/tmp"]),
        "{argv:?}"
    );
    assert!(argv.contains(&NEW_UPDATER.to_owned()), "{argv:?}");
    assert!(argv.iter().any(|arg| arg == "--name"));
    assert!(
        argv.iter().any(|arg| arg == "canterlot-aio-update-1.1.0-1"),
        "{argv:?}"
    );
    assert!(argv.iter().any(|arg| arg == "--config-files"));
    assert!(
        argv.iter().any(|arg| arg.contains("compose.yaml:")),
        "{argv:?}"
    );
}

#[tokio::test]
async fn shared_images_are_measured_once() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    // Один образ у нескольких сервисов (в том числе завершённых one-shot): место на
    // диске считаем за него один раз.
    let config = json!({"services": {
        "hub": {"image": "registry.example/hub@sha256:bbbb", "environment": {"A": "1"}, "volumes": []},
        "worker": {"image": "registry.example/worker@sha256:cccc", "environment": {"A": "1"}, "volumes": []},
        "init": {"image": "registry.example/hub@sha256:bbbb", "environment": {}, "volumes": []},
        "secrets": {"image": "registry.example/hub@sha256:bbbb", "environment": {}, "volumes": []},
        "postgres": {"image": "postgres@sha256:eeee", "environment": {}, "volumes": []},
        "updater": {"image": NEW_UPDATER, "environment": {}, "volumes": []}
    }})
    .to_string();
    script_stack_with(&fake, install.path(), &config);
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve.apply("1.1.0", "1.0.0", "req-shared").await.unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    // Четыре разных образа (hub, worker, postgres, updater), хотя hub назван трижды.
    assert_eq!(
        fake.calls_starting(&["manifest", "inspect"]).len(),
        4,
        "{:?}",
        fake.calls()
    );
}

#[tokio::test]
async fn download_failure_leaves_install_dir_untouched() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    server.fail_on("compose.yaml");
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;

    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-download")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "verify_failed", "{refusal:?}");
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
    // Отказ до замены файлов не создаёт запись прогона.
    assert!(run_record::load(state.path()).unwrap().is_none());
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
}

#[tokio::test]
async fn header_mismatch_is_verify_failed() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let files = vec![
        ("compose.yaml", compose_file("9.9.9").into_bytes()),
        ("compose.updater.yaml", compose_file("1.1.0").into_bytes()),
    ];
    let server = ReleaseServer::start("1.1.0", &files).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-header")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "verify_failed", "{refusal:?}");
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
}

#[tokio::test]
async fn dropped_file_is_refused() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    // Установка ведёт compose.sandbox.yaml, а в новом выпуске его нет.
    let files = vec![
        ("compose.yaml", compose_file("1.1.0").into_bytes()),
        ("compose.updater.yaml", compose_file("1.1.0").into_bytes()),
    ];
    std::fs::write(
        install.path().join("compose.sandbox.yaml"),
        compose_file("1.0.0"),
    )
    .unwrap();
    let server = ReleaseServer::start("1.1.0", &files).await;
    let fake = FakeDocker::new();
    // Установка перечисляет три файла выпуска в COMPOSE_FILE; ответ на inspect идёт
    // раньше общего ответа самопроверки.
    let mut own = self_json(install.path(), "/home/owner");
    own["Config"]["Labels"]["com.docker.compose.project.config_files"] = json!(format!(
        "{}/compose.yaml,{}/compose.updater.yaml,{}/compose.sandbox.yaml",
        install.path().display(),
        install.path().display(),
        install.path().display()
    ));
    fake.on(
        &["inspect", "--type", "container"],
        FakeOutput::ok(json!([own]).to_string()),
    );
    script_stack(&fake, install.path());
    let config = serve_config(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    );
    let serve = Arc::new(Serve::open(config).await.unwrap());

    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-dropped")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "file_dropped", "{refusal:?}");
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
}

#[tokio::test]
async fn unknown_release_is_refused() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start_without_sums("1.1.0", &[]).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-unknown")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "unknown_release", "{refusal:?}");
}

#[tokio::test]
async fn prepare_over_its_deadline_is_its_own_refusal() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    // Сервер принимает соединение и молчит: скачивание SHA256SUMS висит до срока.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stalled = tokio::spawn(async move {
        let _stream = listener.accept().await;
        std::future::pending::<()>().await;
    });
    let source = updater_support::release_source(&format!("http://{addr}"));
    let mut config = serve_config(&fake, install.path(), state.path(), source, run_dir.path());
    // Хаб ждёт ответа 120 с: обновлялка обязана ответить раньше своим кодом.
    config.prepare_timeout = Duration::from_millis(50);
    let serve = Arc::new(Serve::open(config).await.unwrap());

    let refusal = serve.apply("1.1.0", "1.0.0", "req-slow").await.unwrap_err();
    assert_eq!(refusal.code, "prepare_timeout", "{refusal:?}");
    assert!(run_record::load(state.path()).unwrap().is_none());
    stalled.abort();
}

#[tokio::test]
async fn unavailable_updater_refuses_apply() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&["name=rootless"])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    fake.on(
        &["inspect"],
        FakeOutput::ok(json!([self_json(install.path(), "/home/owner")]).to_string()),
    );
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-unavailable")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "unavailable");
}

#[tokio::test]
async fn concurrent_apply_is_refused() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let first = serve.apply("1.1.0", "1.0.0", "req-one").await.unwrap();
    serve.wait_prepared(&first.run_id).await;
    let refusal = serve.apply("1.1.0", "1.0.0", "req-two").await.unwrap_err();
    assert_eq!(refusal.code, "running");
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
}

#[tokio::test]
async fn serve_restart_reads_record_and_reports_status() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let mut record = RunRecord::new("old-run", "1.0.0", "1.1.0");
    record.state = RunState::Done;
    record.outcome = Some("done".into());
    record.helper = Some("old-helper".into());
    run_record::save(state.path(), &record).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    // Уборка идёт по меткам: свои завершённые helper-ы удаляются, чужие и запущенные — нет.
    fake.on(
        &[
            "ps",
            "-a",
            "--filter",
            "label=io.github.fenicu.canterlot.update-project=canterlot-aio",
        ],
        FakeOutput::ok("old-helper\nforeign-id\nrunning-id\n"),
    );
    for (id, project, running) in [
        ("old-helper", "canterlot-aio", false),
        ("foreign-id", "someone-else", false),
        ("running-id", "canterlot-aio", true),
    ] {
        fake.on(
            &["inspect", "--type", "container", id],
            FakeOutput::ok(
                json!([{
                    "Id": id,
                    "Name": format!("/{id}"),
                    "Config": {
                        "Image": "registry.example/canterlot-updater@sha256:aaaa",
                        "Env": [],
                        "Labels": {
                            "io.github.fenicu.canterlot.update-project": project,
                            "io.github.fenicu.canterlot.update-run": "run-x"
                        }
                    },
                    "State": {"Status": if running { "running" } else { "exited" }, "Running": running, "ExitCode": 0},
                    "Mounts": []
                }])
                .to_string(),
            ),
        );
    }
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    // Завершённый helper убирается после чтения итога; чужие и запущенные остаются.
    let removed = fake.calls_starting(&["rm", "-f"]);
    assert!(
        removed
            .iter()
            .any(|call| call.argv.iter().any(|arg| arg == "old-helper")),
        "{:?}",
        fake.calls()
    );
    assert!(
        !removed
            .iter()
            .any(|call| call.argv.iter().any(|arg| arg == "foreign-id"))
    );
    assert!(
        !removed
            .iter()
            .any(|call| call.argv.iter().any(|arg| arg == "running-id"))
    );
    let status = serve.status();
    assert!(status.available);
    assert_eq!(status.installed_version, "1.0.0");
    assert_eq!(status.run.unwrap().state, RunState::Done);
}

#[tokio::test]
async fn helper_lost_marks_failed() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let mut record = RunRecord::new("run-lost", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.helper = Some("gone-id".into());
    run_record::save(state.path(), &record).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    // Более конкретный ответ идёт раньше общего inspect самопроверки.
    fake.on(
        &["inspect", "--type", "container", "gone-id"],
        FakeOutput::fail(1, "no such container"),
    );
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Failed);
    assert_eq!(loaded.error_code.as_deref(), Some("helper_lost"));
    assert_eq!(serve.status().run.unwrap().id, "run-lost");
}

#[tokio::test]
async fn status_api_and_apply_over_the_unix_socket() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    // Короткий путь: SUN_LEN не вмещает длинный TMPDIR рабочей машины.
    let socket_dir = tempfile::Builder::new()
        .prefix("u4sock")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = socket_dir.path().join("updater.sock");
    let listener = api::bind_socket(&socket).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o660);
    let http = serve.clone();
    let task = tokio::spawn(async move { api::serve(listener, http).await });

    let (status, body) = updater_support::unix_request(&socket, "GET", None).await;
    assert_eq!(status, 200, "{body}");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["available"], json!(true));
    assert_eq!(view["installed_version"], json!("1.0.0"));

    let request =
        json!({"version": "1.1.0", "hub_version": "1.0.0", "request_id": "click-1"}).to_string();
    let hostile = json!({"version": "1.1.0", "hub_version": "1.0.0", "request_id": "click-2", "image": "evil"}).to_string();
    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&hostile)).await;
    assert_eq!(status, 400, "{body}");
    let bad_id =
        json!({"version": "1.1.0", "hub_version": "1.0.0", "request_id": "bad id!"}).to_string();
    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&bad_id)).await;
    assert_eq!(status, 400, "{body}");

    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&request)).await;
    assert_eq!(status, 202, "{body}");
    let view: Value = serde_json::from_str(&body).unwrap();
    let run_id = view["run_id"].as_str().unwrap().to_owned();

    // Повторная доставка того же запроса идемпотентна даже во время прогона.
    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&request)).await;
    assert_eq!(status, 202, "{body}");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["run_id"], json!(run_id));

    let other =
        json!({"version": "1.1.0", "hub_version": "1.0.0", "request_id": "click-3"}).to_string();
    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&other)).await;
    assert_eq!(status, 409, "{body}");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["code"], json!("running"));
    serve.wait_prepared(&run_id).await;
    task.abort();
}

#[tokio::test]
async fn refusal_detail_goes_over_the_socket() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start_without_sums("1.1.0", &[]).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let socket_dir = tempfile::Builder::new()
        .prefix("u4sock")
        .tempdir_in("/tmp")
        .unwrap();
    let socket = socket_dir.path().join("updater.sock");
    let listener = api::bind_socket(&socket).unwrap();
    let http = serve.clone();
    let task = tokio::spawn(async move { api::serve(listener, http).await });

    let request = json!({"version": "1.1.0", "hub_version": "1.0.0", "request_id": "click-detail"})
        .to_string();
    let (status, body) = updater_support::unix_request(&socket, "POST", Some(&request)).await;
    assert_eq!(status, 409, "{body}");
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["code"], json!("unknown_release"));
    // Хаб передаёт подробность владельцу: здесь это версия, без путей и значений.
    assert_eq!(view["detail"], json!("1.1.0"));
    task.abort();
}

use canterlot_ctl::updater::helper::{self, HelperConfig};

fn helper_install() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("compose.yaml"), compose_file("1.0.0")).unwrap();
    std::fs::write(
        dir.path().join("compose.updater.yaml"),
        compose_file("1.0.0"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        dir.path().join("compose.yaml"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    dir
}

fn write_release(state: &Path, version: &str) {
    let dir = state.join(format!("release-{version}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("compose.yaml"), compose_file(version)).unwrap();
    std::fs::write(dir.join("compose.updater.yaml"), compose_file(version)).unwrap();
}

fn write_release_with_image(state: &Path, version: &str, image: &str) {
    let dir = state.join(format!("release-{version}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("compose.yaml"), compose_with_image(version, image)).unwrap();
    std::fs::write(
        dir.join("compose.updater.yaml"),
        compose_with_image(version, image),
    )
    .unwrap();
}

fn helper_run_record(state: &Path) -> RunRecord {
    let mut record = RunRecord::new("run-helper", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    record.helper = Some("helper-id".into());
    record.repositories = vec!["ghcr.io/fenicu/canterlot-hub".into()];
    run_record::save(state, &record).unwrap();
    record
}

fn ps_json(services: &[(&str, &str, i64, &str)]) -> String {
    let list: Vec<Value> = services
        .iter()
        .map(|(service, state, exit, health)| {
            json!({
                "ID": format!("{service}-id"),
                "Service": service,
                "State": state,
                "ExitCode": exit,
                "Health": health
            })
        })
        .collect();
    Value::Array(list).to_string()
}

fn helper_config(
    fake: &FakeDocker,
    install: &Path,
    state: &Path,
    up_timeout: Duration,
) -> HelperConfig {
    HelperConfig {
        run: "run-helper".into(),
        state: state.to_path_buf(),
        project: "canterlot-aio".into(),
        workdir: install.to_path_buf(),
        config_files: vec![
            install.join("compose.yaml"),
            install.join("compose.updater.yaml"),
        ],
        env_file: Some(install.join(".env")),
        docker: fake.docker(),
        home: Some(PathBuf::from("/home/owner")),
        up_timeout,
        health_timeout: Duration::from_millis(50),
        pull_timeout: Duration::from_secs(5),
    }
}

fn script_pull(fake: &FakeDocker, output: FakeOutput) {
    fake.on_containing(&["pull"], output);
    // За успешным pull идёт остановка стека перед `up -d`: без ответа заглушка отказала бы.
    fake.on_containing(&["stop", "hub", "worker"], FakeOutput::ok(""));
}

/// Хвост argv вызова compose: без общих `-p`, `-f` и `--env-file`.
fn compose_tail(call: &Call) -> Vec<String> {
    let mut index = 1;
    while index < call.argv.len() {
        match call.argv[index].as_str() {
            "-p" | "-f" | "--env-file" => index += 2,
            _ => break,
        }
    }
    call.argv[index..].to_vec()
}

fn script_ps(fake: &FakeDocker, output: FakeOutput) {
    // Снимок до `up -d` может не прочитаться: helper это переживает, а состояние
    // после `up -d` проверяется отдельным ответом.
    fake.on_containing(
        &["ps", "--format"],
        FakeOutput::fail(1, "ps before up failed").times(1),
    );
    fake.on_containing(&["ps", "--format"], output);
}

fn script_init_inspect(fake: &FakeDocker, status: &str, exit: i64, started_at: &str) {
    fake.on(
        &["inspect", "--type", "container", "init-id"],
        FakeOutput::ok(
            json!([{
                "Id": "init-id",
                "Name": "/canterlot-aio-init-1",
                "Config": {"Image": "registry.example/hub@sha256:bbbb", "Env": [], "Labels": {}},
                "State": {
                    "Status": status,
                    "Running": status == "running",
                    "ExitCode": exit,
                    "StartedAt": started_at
                },
                "Mounts": []
            }])
            .to_string(),
        ),
    );
}

#[tokio::test]
async fn helper_ignores_a_record_that_is_not_prepared() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    // serve записал отказ или уже другую фазу: этот helper опоздал.
    let mut record = helper_run_record(state.path());
    record.phase = Some("backup".into());
    run_record::save(state.path(), &record).unwrap();
    let fake = FakeDocker::new();
    let error = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap_err();
    assert!(error.to_string().contains("run_not_prepared"), "{error}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );

    // Завершённый прогон тоже не повод запускать helper заново.
    let mut done = helper_run_record(state.path());
    done.state = RunState::Done;
    done.phase = Some("prepared".into());
    run_record::save(state.path(), &done).unwrap();
    let error = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap_err();
    assert!(error.to_string().contains("run_not_prepared"), "{error}");
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[tokio::test]
async fn helper_done_replaces_files_and_prunes_unreferenced_images() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    let old = "ghcr.io/fenicu/canterlot-hub@sha256:2222222222222222222222222222222222222222222222222222222222222222";
    let new = "ghcr.io/fenicu/canterlot-hub@sha256:1111111111111111111111111111111111111111111111111111111111111111";
    std::fs::write(
        install.path().join("compose.yaml"),
        compose_with_image("1.0.0", old),
    )
    .unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml"),
        compose_with_image("1.0.0", old),
    )
    .unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release_with_image(state.path(), "1.1.0", new);
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 0, "2030-01-01T00:00:00Z");
    // Образы закреплены по digest: их тег `<none>`, а прежняя проверка версии по тегу
    // такие образы не узнавала и оставляла навсегда. Держим ровно те, что названы в
    // новых файлах установки и в `.prev` рядом с ними.
    fake.on(
        &["images", "--digests"],
        FakeOutput::ok(format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            json!({"Repository": "ghcr.io/fenicu/canterlot-hub", "Tag": "<none>", "Digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111", "ID": "id-new"}),
            json!({"Repository": "ghcr.io/fenicu/canterlot-hub", "Tag": "<none>", "Digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222", "ID": "id-old"}),
            json!({"Repository": "ghcr.io/fenicu/canterlot-hub", "Tag": "<none>", "Digest": "sha256:3333333333333333333333333333333333333333333333333333333333333333", "ID": "id-gone"}),
            json!({"Repository": "ghcr.io/fenicu/canterlot-hub", "Tag": "0.9.0", "ID": "id-09"}),
            json!({"Repository": "registry.example/my-canterlot-tools", "Tag": "0.9.0", "ID": "id-tools"}),
            json!({"Repository": "postgres", "Tag": "18", "ID": "id-pg"}),
        )),
    );
    fake.on(&["image", "rm"], FakeOutput::ok("removed"));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Done, "{record:#?}");
    assert_eq!(record.outcome.as_deref(), Some("done"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_with_image("1.1.0", new)
    );
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml.1.0.0.prev")).unwrap(),
        compose_with_image("1.0.0", old)
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(install.path().join("compose.yaml"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o640);
    use std::os::unix::fs::MetadataExt;
    let replaced = std::fs::metadata(install.path().join("compose.yaml")).unwrap();
    let before = replaced.uid();
    assert_eq!(
        before,
        std::fs::metadata(install.path().join("compose.yaml.1.0.0.prev"))
            .unwrap()
            .uid()
    );
    assert_eq!(
        replaced.gid(),
        std::fs::metadata(install.path().join("compose.yaml.1.0.0.prev"))
            .unwrap()
            .gid()
    );
    let mut removed: Vec<String> = fake
        .calls_starting(&["image", "rm"])
        .iter()
        .map(|call| call.argv[2].clone())
        .collect();
    removed.sort();
    assert_eq!(removed, ["id-09", "id-gone"], "{:?}", fake.calls());
    assert!(!state.path().join("release-1.1.0").exists());
}

#[tokio::test]
async fn backup_with_a_foreign_version_header_is_refused() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    // Копия названа `1.0.0.prev`, но внутри другой выпуск: откат вернул бы не то.
    std::fs::write(
        install.path().join("compose.yaml.1.0.0.prev"),
        compose_file("0.9.0"),
    )
    .unwrap();
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("backup_failed"));
    assert!(fake.calls_starting(&["compose"]).is_empty());
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn pull_failure_restores_files_only() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::fail(1, "pull failed"));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.outcome.as_deref(), Some("restored"));
    assert_eq!(record.error_code.as_deref(), Some("pull_failed"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
    assert!(
        fake.calls_starting(&["compose"])
            .iter()
            .all(|call| !call.argv.iter().any(|arg| arg == "up"))
    );
}

#[tokio::test]
async fn init_exit_3_restores_and_starts_the_old_stack() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    // Первый `up -d` — новая версия: init упал до миграций. Второй — откат.
    fake.on_containing(
        &["up", "-d"],
        FakeOutput::fail(1, "dependency failed").times(1),
    );
    fake.on_containing(&["up", "-d"], FakeOutput::ok("").times(1));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 3, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 3, "2030-01-01T00:00:00Z");
    fake.on(
        &["logs"],
        FakeOutput::ok("db_unreachable: postgres is not reachable\n"),
    );

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("db_unreachable"));
    assert!(!record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
    let ups = fake
        .calls_starting(&["compose"])
        .into_iter()
        .filter(|call| call.argv.iter().any(|arg| arg == "up"))
        .count();
    assert_eq!(ups, 2, "{:?}", fake.calls());
}

#[tokio::test]
async fn the_stack_is_stopped_before_up() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 0, "2030-01-01T00:00:00Z");
    fake.on(&["images", "--digests"], FakeOutput::ok(""));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Done, "{record:#?}");
    // Новый init снимает дамп и мигрирует базу: старый хаб обязан быть уже остановлен.
    let compose: Vec<Vec<String>> = fake
        .calls_starting(&["compose"])
        .iter()
        .map(compose_tail)
        .collect();
    let stop = compose
        .iter()
        .position(|tail| *tail == ["stop", "hub", "worker"])
        .unwrap_or_else(|| panic!("no `stop hub worker` before `up -d`: {compose:?}"));
    let up = compose
        .iter()
        .position(|tail| *tail == ["up", "-d"])
        .unwrap_or_else(|| panic!("no `up -d`: {compose:?}"));
    assert!(stop < up, "{compose:?}");
}

#[tokio::test]
async fn stop_failure_returns_the_files_and_starts_the_old_stack() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    // Демон занят: остановить старый стек не удалось, значит и новой установке хода нет.
    fake.on_containing(&["pull"], FakeOutput::ok(""));
    fake.on_containing(
        &["stop", "hub", "worker"],
        FakeOutput::fail(1, "daemon busy"),
    );
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    // Остановка не дошла до снимка `ps` перед `up -d`: первый и единственный запрос
    // состояния — проверка здоровья уже поднятого старого выпуска. Отдаём её сразу,
    // не тратя единственный ответ `script_ps` на снимок, которого здесь не бывает.
    fake.on_containing(
        &["ps", "--format"],
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    fake.on(&["images", "--digests"], FakeOutput::ok(""));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.outcome.as_deref(), Some("restored"));
    assert_eq!(record.error_code.as_deref(), Some("stop_failed"));
    assert!(!record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
    // Ни одного нового init: единственный `up -d` поднял старый выпуск.
    assert_eq!(
        fake.calls_starting(&["compose"])
            .iter()
            .filter(|call| compose_tail(call) == ["up", "-d"])
            .count(),
        1,
        "{:?}",
        fake.calls()
    );
    // Остановка не дошла до снимка `ps` перед `up -d`: первый и единственный запрос
    // состояния — проверка здоровья уже поднятого старого выпуска, после `up -d`.
    let calls = fake.calls();
    let compose: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.argv.first().map(String::as_str) == Some("compose"))
        .map(|(index, _)| index)
        .collect();
    let ups: Vec<usize> = compose
        .iter()
        .copied()
        .filter(|index| compose_tail(&calls[*index]) == ["up", "-d"])
        .collect();
    assert_eq!(ups.len(), 1, "{calls:#?}");
    let ps: Vec<usize> = compose
        .iter()
        .copied()
        .filter(|index| compose_tail(&calls[*index]) == ["ps", "-a", "--format", "json"])
        .collect();
    assert_eq!(ps.len(), 1, "one health probe only: {calls:#?}");
    assert!(ps[0] > ups[0], "the probe follows the up -d: {calls:#?}");
}

#[tokio::test]
async fn init_refusal_of_a_live_client_restores_with_its_code() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    // Новый init отказал до миграций: к базе подключён старый хаб.
    fake.on_containing(
        &["up", "-d"],
        FakeOutput::fail(1, "dependency failed").times(1),
    );
    fake.on_containing(&["up", "-d"], FakeOutput::ok("").times(1));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 3, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 3, "2030-01-01T00:00:00Z");
    fake.on(
        &["logs"],
        FakeOutput::ok("hub_still_running: canterlot-hub pid=42\n"),
    );

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("hub_still_running"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn init_other_exit_is_sticky_and_keeps_new_files() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::fail(1, "dependency failed"));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 1, ""),
            ("hub", "running", 0, "starting"),
        ])),
    );
    script_init_inspect(&fake, "exited", 1, "2030-01-01T00:00:00Z");

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert!(record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
}

#[tokio::test]
async fn init_never_started_restores() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(
        &["up", "-d"],
        FakeOutput::fail(1, "postgres unhealthy").times(1),
    );
    fake.on_containing(&["up", "-d"], FakeOutput::ok("").times(1));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[("hub", "running", 0, "healthy")])),
    );

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("init_not_started"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn up_timeout_is_sticky_and_changes_nothing() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok("").delayed(5.0));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_millis(50),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert!(record.sticky_no_restore);
    assert_eq!(record.error_code.as_deref(), Some("timeout"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
}

#[tokio::test]
async fn restore_failure_is_reported() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(
        &["up", "-d"],
        FakeOutput::fail(1, "dependency failed").times(1),
    );
    fake.on_containing(
        &["up", "-d"],
        FakeOutput::fail(1, "old stack failed").times(1),
    );
    script_ps(&fake, FakeOutput::ok(ps_json(&[("init", "exited", 3, "")])));
    script_init_inspect(&fake, "exited", 3, "2030-01-01T00:00:00Z");
    fake.on(&["logs"], FakeOutput::ok("restore_pending: fix the host\n"));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("restore_failed"));
}

#[tokio::test]
async fn prev_backup_once_per_run_and_rotation_keeps_two() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    std::fs::write(
        install.path().join("compose.yaml.0.8.0.prev"),
        compose_file("0.8.0"),
    )
    .unwrap();
    std::fs::write(
        install.path().join("compose.yaml.0.9.0.prev"),
        compose_file("0.9.0"),
    )
    .unwrap();
    std::fs::write(
        install.path().join("compose.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    // Чужое имя не трогается ротацией.
    std::fs::write(install.path().join("compose.override.yaml"), "mine").unwrap();
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 0, "2030-01-01T00:00:00Z");
    fake.on(&["images"], FakeOutput::ok(""));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Done, "{record:#?}");
    assert!(!install.path().join("compose.yaml.0.8.0.prev").exists());
    assert!(install.path().join("compose.yaml.0.9.0.prev").exists());
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml.1.0.0.prev")).unwrap(),
        compose_file("1.0.0")
    );
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.override.yaml")).unwrap(),
        "mine"
    );
}

#[tokio::test]
async fn lock_handoff_waits_for_helper() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    // helper запускается, пока serve ещё держит flock: иначе ответ 9 и отказ.
    fake.on(
        &["run", "-d"],
        FakeOutput::ok("helper-id\n").lock_busy(state.path().join(".lock")),
    );
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve.apply("1.1.0", "1.0.0", "req-lock").await.unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    let record = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(record.state, RunState::Applying);
    assert_eq!(record.helper.as_deref(), Some("helper-id"));
}

#[tokio::test]
async fn old_schema_reader_tolerates_new_state() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let text = r#"{
        "schema": 9,
        "id": "future-run",
        "from": "1.0.0",
        "target": "1.1.0",
        "state": "probing_quantum",
        "sticky_no_restore": true,
        "started_at": "2026-01-02T03:04:05Z"
    }"#;
    std::fs::write(run_record::run_path(state.path()), text).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let run = serve.status().run.unwrap();
    assert_eq!(run.schema, 9);
    assert_eq!(run.state, RunState::Other("probing_quantum".into()));
    assert!(run.sticky_no_restore);
}

#[tokio::test]
async fn retry_of_same_target_keeps_original_previous_version() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.1.0")).unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml"),
        compose_file("1.1.0"),
    )
    .unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    std::fs::write(
        install.path().join("compose.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    let mut previous = RunRecord::new("old-run", "1.0.0", "1.1.0");
    previous.state = RunState::Failed;
    previous.files_replaced = true;
    previous.sticky_no_restore = true;
    run_record::save(state.path(), &previous).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve.apply("1.1.0", "1.0.0", "req-retry").await.unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    assert_ne!(accepted.run_id, "old-run");
    let record = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(record.from, "1.0.0");
    assert_eq!(record.target, "1.1.0");
    assert!(record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml.1.0.0.prev")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn sticky_failed_up_without_init_reports_init_failed() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    let mut record = helper_run_record(state.path());
    record.sticky_no_restore = true;
    run_record::save(state.path(), &record).unwrap();
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::fail(1, "create failed"));
    // init не создан вовсе: код `init_exit_3` здесь был бы выдумкой.
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[("hub", "running", 0, "starting")])),
    );
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("init_failed"));
    assert!(record.sticky_no_restore);
}

#[tokio::test]
async fn up_ok_without_init_entry_is_failed_and_sticky() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    // `up -d` вернул успех, но ps не показывает init: откатывать уже нечего.
    script_ps(&fake, FakeOutput::ok("[]"));

    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert!(record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
}

#[tokio::test]
async fn missing_verified_file_fails_without_touching_install() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    // Каталога release-1.1.0 нет: helper не должен заменять половину файлов.
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("file_missing"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn helper_records_its_own_container_when_serve_did_not() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    let mut record = RunRecord::new("run-helper", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    record.helper = None;
    run_record::save(state.path(), &record).unwrap();
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 0, "2030-01-01T00:00:00Z");
    fake.on(&["images"], FakeOutput::ok(""));
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    let hostname = std::env::var("HOSTNAME")
        .ok()
        .filter(|name| !name.is_empty());
    assert_eq!(record.helper, hostname);
}

#[test]
fn run_record_keeps_request_identity_and_mutation_phase() {
    let dir = tempfile::tempdir().unwrap();
    let mut rec = RunRecord::new("run-id", "1.0.0", "1.1.0");
    rec.request_id = Some("click-1".into());
    rec.phase = Some("replacing".into());
    rec.files_replaced = true;
    rec.repositories = vec!["registry.example/canterlot-hub".into()];
    record::save(dir.path(), &rec).unwrap();
    let loaded = record::load(dir.path()).unwrap().unwrap();
    assert_eq!(loaded.request_id.as_deref(), Some("click-1"));
    assert_eq!(loaded.phase.as_deref(), Some("replacing"));
    assert!(loaded.files_replaced);
    assert_eq!(loaded.repositories, ["registry.example/canterlot-hub"]);
}

#[test]
fn request_id_map_remembers_the_newest_and_is_capped() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        record::request_run(dir.path(), "missing")
            .unwrap()
            .is_none()
    );
    record::remember_request(dir.path(), "a", "run-a").unwrap();
    assert_eq!(
        record::request_run(dir.path(), "a").unwrap().as_deref(),
        Some("run-a")
    );
    for n in 0..(record::REQUESTS_CAP + 5) {
        record::remember_request(dir.path(), &format!("r{n}"), &format!("run-{n}")).unwrap();
    }
    // Старые записи вытесняются, новые остаются.
    assert!(record::request_run(dir.path(), "a").unwrap().is_none());
    let newest = record::REQUESTS_CAP - 1 + 5;
    assert_eq!(
        record::request_run(dir.path(), &format!("r{newest}"))
            .unwrap()
            .as_deref(),
        Some(format!("run-{newest}").as_str())
    );
}

#[tokio::test]
async fn self_check_requires_state_and_run_volumes() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(&["version"], FakeOutput::ok(version_json()));
    let mut own = self_json(install.path(), "/home/owner");
    own["Mounts"] = json!([{
        "Type": "bind",
        "Source": install.path().display().to_string(),
        "Destination": "/install"
    }]);
    fake.on(&["inspect"], FakeOutput::ok(json!([own]).to_string()));
    let check = preflight::self_check_with(
        &fake.docker(),
        install.path(),
        Some("self-host"),
        Some(Path::new("/home/owner")),
    )
    .await;
    assert!(!check.available);
    assert_eq!(check.reason.as_deref(), Some("state_volume_missing"));
}

#[tokio::test]
async fn socket_permissions_are_verified() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::Builder::new()
        .prefix("u4perm")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("updater.sock");
    let _listener = api::bind_socket(&path).unwrap();
    let gid = std::fs::metadata(&path).unwrap().gid();
    api::verify_socket(&path, gid).unwrap();
    assert!(api::verify_socket(&path, gid ^ 1).is_err());
}

#[tokio::test]
async fn ps_failure_after_failed_up_is_sticky_unknown() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::fail(1, "dependency failed"));
    fake.on_containing(&["ps", "--format"], FakeOutput::fail(1, "ps broken"));
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("init_unknown"));
    assert!(record.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
    assert_eq!(
        fake.calls_starting(&["compose"])
            .iter()
            .filter(|c| c.argv.iter().any(|a| a == "up"))
            .count(),
        1
    );
}

#[tokio::test]
async fn created_init_is_not_started_and_restores() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::fail(1, "create failed").times(1));
    fake.on_containing(&["up", "-d"], FakeOutput::ok("").times(1));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "created", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "created", 0, "0001-01-01T00:00:00Z");
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("init_not_started"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn running_init_after_failed_up_is_sticky() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::fail(1, "timed out"));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[("init", "running", 0, "")])),
    );
    script_init_inspect(&fake, "running", 0, "2030-01-01T00:00:00Z");
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("init_unknown"));
    assert!(record.sticky_no_restore);
    assert_eq!(
        fake.calls_starting(&["compose"])
            .iter()
            .filter(|c| c.argv.iter().any(|a| a == "up"))
            .count(),
        1
    );
}

#[tokio::test]
async fn pull_timeout_is_recorded_as_pull_failure() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok("").delayed(5.0));
    let mut config = helper_config(&fake, install.path(), state.path(), Duration::from_secs(5));
    config.pull_timeout = Duration::from_millis(50);
    let record = helper::run(config).await.unwrap();
    assert_eq!(record.state, RunState::Restored, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("pull_failed"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn pull_failure_on_sticky_retry_keeps_target_files() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    // Файлы уже целевого выпуска: прошлая попытка дошла до замены и упала после миграций.
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.1.0")).unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml"),
        compose_file("1.1.0"),
    )
    .unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    std::fs::write(
        install.path().join("compose.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    write_release(state.path(), "1.1.0");
    let mut record = RunRecord::new("run-helper", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    record.helper = Some("helper-id".into());
    record.sticky_no_restore = true;
    run_record::save(state.path(), &record).unwrap();
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::fail(1, "pull failed"));
    let result = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(result.state, RunState::Failed, "{result:#?}");
    assert_eq!(result.error_code.as_deref(), Some("pull_failed"));
    assert!(result.sticky_no_restore);
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
}

#[tokio::test]
async fn successful_retry_clears_the_restore_block() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.1.0")).unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml"),
        compose_file("1.1.0"),
    )
    .unwrap();
    // Копия прежнего выпуска осталась от первой попытки: откат возможен только по ней.
    std::fs::write(
        install.path().join("compose.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    std::fs::write(
        install.path().join("compose.updater.yaml.1.0.0.prev"),
        compose_file("1.0.0"),
    )
    .unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    let mut record = RunRecord::new("run-helper", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    record.helper = Some("helper-id".into());
    record.sticky_no_restore = true;
    run_record::save(state.path(), &record).unwrap();
    let fake = FakeDocker::new();
    script_pull(&fake, FakeOutput::ok(""));
    fake.on_containing(&["up", "-d"], FakeOutput::ok(""));
    script_ps(
        &fake,
        FakeOutput::ok(ps_json(&[
            ("init", "exited", 0, ""),
            ("hub", "running", 0, "healthy"),
        ])),
    );
    script_init_inspect(&fake, "exited", 0, "2030-01-01T00:00:00Z");
    fake.on(&["images"], FakeOutput::ok(""));
    let result = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(result.state, RunState::Done, "{result:#?}");
    assert!(!result.sticky_no_restore);
}

#[tokio::test]
async fn helper_lost_after_up_started_is_sticky() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let mut record = RunRecord::new("run-lost", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("starting".into());
    record.files_replaced = true;
    record.helper = Some("gone-id".into());
    run_record::save(state.path(), &record).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    fake.on(
        &["inspect", "--type", "container", "gone-id"],
        FakeOutput::fail(1, "Error: No such object: gone-id"),
    );
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Failed);
    assert_eq!(loaded.error_code.as_deref(), Some("helper_lost"));
    assert!(loaded.sticky_no_restore, "{loaded:#?}");
    assert_eq!(serve.status().run.unwrap().id, "run-lost");
}

#[tokio::test]
async fn inspect_error_does_not_mark_helper_lost() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let mut record = RunRecord::new("run-live", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("starting".into());
    record.helper = Some("helper-id".into());
    run_record::save(state.path(), &record).unwrap();
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    fake.on(
        &["inspect", "--type", "container", "helper-id"],
        FakeOutput::fail(1, "Cannot connect to the Docker daemon"),
    );
    script_stack(&fake, install.path());
    let _serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Applying, "{loaded:#?}");
}

#[tokio::test]
async fn reconcile_repeats_the_self_check_after_a_transient_failure() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    // Демон был недоступен ровно в момент старта: это не повод остаться без кнопки
    // и без сверки до перезапуска контейнера.
    fake.on(&["info"], FakeOutput::fail(1, "daemon starting").times(1));
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    assert!(!serve.status().available);
    serve.reconcile().await;
    let status = serve.status();
    assert!(status.available, "{:?}", status.reason);
}

#[tokio::test]
async fn reconcile_marks_a_dead_helper_failed() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    fake.on(
        &["inspect", "--type", "container", "dead-id"],
        FakeOutput::fail(1, "Error: No such object: dead-id"),
    );
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let mut record = RunRecord::new("run-dead", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("starting".into());
    record.helper = Some("dead-id".into());
    run_record::save(state.path(), &record).unwrap();
    serve.reconcile().await;
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Failed, "{loaded:#?}");
    assert_eq!(loaded.error_code.as_deref(), Some("helper_lost"));
    assert!(loaded.sticky_no_restore);
}

#[tokio::test]
async fn reconcile_marks_a_dead_preparation_failed() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    // Подготовку никто не держит: блокировка свободна, helper так и не появился.
    let mut record = RunRecord::new("run-prep", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    run_record::save(state.path(), &record).unwrap();
    serve.reconcile().await;
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Failed, "{loaded:#?}");
    assert_eq!(loaded.error_code.as_deref(), Some("helper_lost"));
    assert!(!loaded.sticky_no_restore);
}

#[tokio::test]
async fn reconcile_cleans_finished_helpers_of_a_settled_run() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    // Стартовая уборка: своих завершённых helper-ов ещё нет.
    fake.on(
        &[
            "ps",
            "-a",
            "--filter",
            "label=io.github.fenicu.canterlot.update-project=canterlot-aio",
        ],
        FakeOutput::ok("").times(1),
    );
    fake.on(
        &[
            "ps",
            "-a",
            "--filter",
            "label=io.github.fenicu.canterlot.update-project=canterlot-aio",
        ],
        FakeOutput::ok("old-helper\n"),
    );
    fake.on(
        &["inspect", "--type", "container", "old-helper"],
        FakeOutput::ok(
            json!([{
                "Id": "old-helper",
                "Name": "/canterlot-aio-update-1.1.0-1",
                "Config": {
                    "Image": "registry.example/canterlot-updater@sha256:aaaa",
                    "Env": [],
                    "Labels": {
                        "io.github.fenicu.canterlot.update-project": "canterlot-aio",
                        "io.github.fenicu.canterlot.update-run": "run-old"
                    }
                },
                "State": {"Status": "exited", "Running": false, "ExitCode": 0},
                "Mounts": []
            }])
            .to_string(),
        ),
    );
    fake.on(&["rm", "-f"], FakeOutput::ok(""));
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let mut record = RunRecord::new("run-done", "1.0.0", "1.1.0");
    record.state = RunState::Done;
    record.outcome = Some("done".into());
    run_record::save(state.path(), &record).unwrap();
    serve.reconcile().await;
    assert!(
        fake.calls_starting(&["rm", "-f"])
            .iter()
            .any(|call| call.argv.iter().any(|arg| arg == "old-helper")),
        "{:?}",
        fake.calls()
    );
}

#[tokio::test]
async fn reconcile_skips_when_the_state_lock_is_held() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let mut record = RunRecord::new("run-active", "1.0.0", "1.1.0");
    record.state = RunState::Applying;
    record.helper = Some("helper-id".into());
    run_record::save(state.path(), &record).unwrap();
    let lock = canterlot_ctl::updater::serve::lock_state(state.path()).expect("lock");
    serve.reconcile().await;
    drop(lock);
    let loaded = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(loaded.state, RunState::Applying, "{loaded:#?}");
}

#[test]
fn completed_target_is_never_a_retry() {
    let installed = Version::parse("1.1.0").unwrap();
    let target = Version::parse("1.1.0").unwrap();
    let mut record = RunRecord::new("run-done", "1.0.0", "1.1.0");
    record.state = RunState::Done;
    record.files_replaced = true;
    assert_eq!(
        preflight::check_versions(&installed, &installed, &target, Some(&record))
            .unwrap_err()
            .code,
        "downgrade_refused"
    );
    // Хаб ещё старый, файлы уже новые: завершённый прогон не даёт обойти half_updated.
    let hub = Version::parse("1.0.0").unwrap();
    assert_eq!(
        preflight::check_versions(&installed, &hub, &target, Some(&record))
            .unwrap_err()
            .code,
        "half_updated"
    );
}

#[tokio::test]
async fn preflight_refuses_port_bind_and_unset_environment_changes() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    std::fs::write(install.path().join("compose.updater.yaml"), "").unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    let check = self_check_fixture(install.path());
    let hub = json!({
        "Id": "hub-id",
        "Name": "/canterlot-aio-hub-1",
        "Config": {
            "Image": "registry.example/hub@sha256:bbbb",
            "Labels": {"com.docker.compose.service": "hub", "com.docker.compose.project": "canterlot-aio"},
            "Env": ["A=1"]
        },
        "State": {"Status": "running", "Running": true},
        "Mounts": [
            {"Type": "bind", "Source": "/home/owner/projects", "Destination": "/workspace"},
            {"Type": "bind", "Source": "/var/run/docker.sock", "Destination": "/var/run/docker.sock"}
        ],
        "HostConfig": {"PortBindings": {"80/tcp": [{"HostIp": "127.0.0.1", "HostPort": "9999"}]}}
    });
    let fake = FakeDocker::new();
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\n"),
    );
    fake.on(
        &["inspect", "--type", "container"],
        FakeOutput::ok(json!([self_json(install.path(), "/home/owner"), hub]).to_string()),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok(
            json!({"services": {
                "hub": {
                    "image": "registry.example/hub@sha256:bbbb",
                    "environment": {"A": null},
                    "volumes": [{"type": "bind", "source": "/home/owner/projects", "target": "/workspace"}],
                    "ports": [{"mode": "ingress", "target": 80, "published": "8480", "protocol": "tcp"}]
                },
                "updater": {"image": "registry.example/canterlot-updater@sha256:dddd", "environment": {}, "volumes": []}
            }})
            .to_string(),
        ),
    );
    let refusal = preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "environment_mismatch");
    let detail = refusal.detail.unwrap_or_default();
    assert!(detail.contains("hub:port/80/tcp"), "{detail}");
    assert!(detail.contains("hub:/var/run/docker.sock"), "{detail}");
    assert!(detail.contains("hub:A"), "{detail}");
}

#[tokio::test]
async fn preflight_ignores_one_off_containers() {
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    std::fs::write(install.path().join("compose.updater.yaml"), "").unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    let check = self_check_fixture(install.path());
    let oneoff = json!({
        "Id": "pg-run-id",
        "Name": "/canterlot-aio-postgres-run-abc",
        "Config": {
            "Image": "postgres@sha256:ffff",
            "Labels": {
                "com.docker.compose.service": "postgres",
                "com.docker.compose.project": "canterlot-aio",
                "com.docker.compose.oneoff": "True"
            },
            "Env": []
        },
        "State": {"Status": "exited", "Running": false, "ExitCode": 0},
        "Mounts": [{"Type": "bind", "Source": "/tmp/elsewhere", "Destination": "/workspace"}]
    });
    let fake = FakeDocker::new();
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\npg-id\npg-run-id\n"),
    );
    fake.on(
        &["inspect", "--type", "container"],
        FakeOutput::ok(
            json!([
                self_json(install.path(), "/home/owner"),
                // Оставшийся `docker compose run postgres`: тот же сервис, чужое окружение.
                oneoff,
                container(
                    "hub",
                    "hub-id",
                    "registry.example/hub@sha256:bbbb",
                    &["A=1"],
                    "/home/owner/projects"
                ),
                plain_container("postgres", "pg-id", "postgres@sha256:eeee", &[])
            ])
            .to_string(),
        ),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok(
            json!({"services": {
                "hub": service("hub", "registry.example/hub@sha256:bbbb", json!({"A": "1"}), "/home/owner/projects"),
                "postgres": {"image": "postgres@sha256:eeee", "environment": {}, "volumes": []},
                "updater": service("updater", "registry.example/canterlot-updater@sha256:dddd", json!({}), "/home/owner/projects")
            }})
            .to_string(),
        ),
    );
    let environment = preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap();
    assert_eq!(
        environment
            .postgres()
            .map(|container| container.id.as_str()),
        Some("pg-id"),
        "a one-off run container shadowed the real postgres"
    );
}

#[tokio::test]
async fn doubled_dollars_from_compose_config_are_not_a_mismatch() {
    // Владелец написал литеральный `$` как `$$`; `docker compose config` печатает его
    // снова как `$$`, а в окружении контейнера значение уже с одним `$`.
    let install = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join("compose.yaml"), compose_file("1.2.0")).unwrap();
    std::fs::write(install.path().join("compose.updater.yaml"), "").unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    let check = self_check_fixture(install.path());
    let fake = FakeDocker::new();
    fake.on(
        &["ps", "-a", "--filter"],
        FakeOutput::ok("self-id\nhub-id\n"),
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
                    &["TOKEN=$1", "A=1"],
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
                "hub": {
                    "image": "registry.example/hub@sha256:bbbb",
                    "environment": {"A": "1", "TOKEN": "$$1"},
                    "volumes": [{"type": "bind", "source": "/home/owner/projects", "target": "/workspace"}]
                },
                "updater": {"image": "registry.example/canterlot-updater@sha256:dddd", "environment": {}, "volumes": []}
            }})
            .to_string(),
        ),
    );
    preflight::reproduce(&fake.docker(), &check, Path::new("/state"), true)
        .await
        .unwrap();
}

#[tokio::test]
async fn updater_image_must_be_our_digest_pin() {
    for image in [
        "registry.example/canterlot-updater:1.1.0",
        "registry.example/evil@sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        "registry.example/canterlot-updater@sha256:short",
    ] {
        let install = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let run_dir = tempfile::tempdir().unwrap();
        write_install(install.path());
        let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
        let fake = FakeDocker::new();
        script_stack_with(&fake, install.path(), &stack_config(image));
        let serve = ready_serve(
            &fake,
            install.path(),
            state.path(),
            server.source.clone(),
            run_dir.path(),
        )
        .await;
        let refusal = serve
            .apply("1.1.0", "1.0.0", "req-image")
            .await
            .unwrap_err();
        assert_eq!(refusal.code, "verify_failed", "{image}: {refusal:?}");
        assert!(
            fake.calls_starting(&["pull"]).is_empty(),
            "{image}: {:?}",
            fake.calls()
        );
    }
}

#[tokio::test]
async fn symlink_backup_is_refused() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let target = install.path().join("outside-file");
    std::fs::write(&target, "outside").unwrap();
    std::os::unix::fs::symlink(&target, install.path().join("compose.yaml.1.0.0.prev")).unwrap();
    let fake = FakeDocker::new();
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("backup_failed"));
    assert!(fake.calls_starting(&["compose"]).is_empty());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside");
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

#[tokio::test]
async fn manual_edit_during_pull_is_not_overwritten() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(
        &fake,
        FakeOutput::fail(1, "pull failed")
            .writing(install.path().join("compose.yaml"), "manual edit"),
    );
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("restore_conflict"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        "manual edit"
    );
}

#[tokio::test]
async fn changed_backup_is_not_used_for_restore() {
    let install = helper_install();
    let state = tempfile::tempdir().unwrap();
    std::fs::write(install.path().join(".env"), "A=1\n").unwrap();
    write_release(state.path(), "1.1.0");
    helper_run_record(state.path());
    let fake = FakeDocker::new();
    script_pull(
        &fake,
        FakeOutput::fail(1, "pull failed")
            .writing(install.path().join("compose.yaml.1.0.0.prev"), "tampered"),
    );
    let record = helper::run(helper_config(
        &fake,
        install.path(),
        state.path(),
        Duration::from_secs(5),
    ))
    .await
    .unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("restore_conflict"));
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.1.0")
    );
}

#[tokio::test]
async fn response_comes_before_the_image_pull_and_handoff() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let marker = run_dir.path().join("allow-pull");
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack_full(
        &fake,
        install.path(),
        &stack_config(NEW_UPDATER),
        FakeOutput::ok("").wait_for(&marker),
    );
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve.apply("1.1.0", "1.0.0", "req-async").await.unwrap();
    // Ответ уже получен, а handoff ждёт фонового pull.
    assert!(
        fake.calls_starting(&["run", "-d"]).is_empty(),
        "{:?}",
        fake.calls()
    );
    std::fs::write(&marker, b"go").unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
}

#[tokio::test]
async fn background_pull_failure_finishes_the_run_as_failed() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack_full(
        &fake,
        install.path(),
        &stack_config(NEW_UPDATER),
        FakeOutput::fail(1, "pull failed"),
    );
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve.apply("1.1.0", "1.0.0", "req-pullfail").await.unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    let record = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(record.state, RunState::Failed, "{record:#?}");
    assert_eq!(record.error_code.as_deref(), Some("pull_failed"));
    assert!(!record.sticky_no_restore);
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert_eq!(
        std::fs::read_to_string(install.path().join("compose.yaml")).unwrap(),
        compose_file("1.0.0")
    );
}

fn disk_environment() -> preflight::Environment {
    let mut postgres = Container {
        id: "pg-id".into(),
        ..Container::default()
    };
    postgres
        .config
        .labels
        .insert("com.docker.compose.service".into(), "postgres".into());
    preflight::Environment {
        compose: Compose {
            project: "canterlot-aio".into(),
            workdir: PathBuf::from("/srv/canterlot"),
            files: vec![PathBuf::from("/srv/canterlot/compose.yaml")],
            env_file: None,
            home: Some(PathBuf::from("/home/owner")),
        },
        containers: vec![postgres],
        services: BTreeMap::new(),
    }
}

fn disk_scripts(fake: &FakeDocker) {
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(
        &["volume", "inspect"],
        FakeOutput::ok("/srv/docker/volumes/canterlot-aio_backups/_data\n"),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok("Filesystem 1-blocks Used Available Capacity Mounted on\n/dev/sda 100 1 500000000000 1% /srv/docker\n"),
    );
    fake.on(
        &["exec", "pg-id"],
        FakeOutput::ok("1000000\t/var/lib/postgresql\n"),
    );
}

#[tokio::test]
async fn manifest_index_is_resolved_to_the_target_platform() {
    let check = self_check_fixture(Path::new("/srv/canterlot"));
    let fake = FakeDocker::new();
    disk_scripts(&fake);
    fake.on(
        &["manifest", "inspect", "registry.example/hub@sha256:bbbb"],
        FakeOutput::ok(
            json!({"manifests": [
                {"platform": {"os": "linux", "architecture": "arm64"}, "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222"},
                {"platform": {"os": "linux", "architecture": "amd64"}, "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"}
            ]})
            .to_string(),
        ),
    );
    fake.on(
        &["manifest", "inspect", "registry.example/hub@sha256:1111111111111111111111111111111111111111111111111111111111111111"],
        FakeOutput::ok(json!({"config": {"size": 1_000u64}, "layers": [{"size": 1_000u64}]}).to_string()),
    );
    preflight::check_disk(
        &fake.docker(),
        &check,
        &disk_environment(),
        &["registry.example/hub@sha256:bbbb".into()],
    )
    .await
    .unwrap();
    assert_eq!(
        fake.calls_starting(&[
            "manifest",
            "inspect",
            "registry.example/hub@sha256:1111111111111111111111111111111111111111111111111111111111111111"
        ])
        .len(),
        1,
        "{:?}",
        fake.calls()
    );
}

#[tokio::test]
async fn unknown_image_size_is_refused() {
    let check = self_check_fixture(Path::new("/srv/canterlot"));
    let fake = FakeDocker::new();
    disk_scripts(&fake);
    fake.on(
        &["manifest", "inspect"],
        FakeOutput::fail(1, "registry unavailable"),
    );
    fake.on(&["image", "inspect"], FakeOutput::fail(1, "no such image"));
    let refusal = preflight::check_disk(
        &fake.docker(),
        &check,
        &disk_environment(),
        &["registry.example/hub@sha256:bbbb".into()],
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "low_disk");
    let detail = refusal.detail.clone().unwrap_or_default();
    assert!(detail.contains("image_size_unknown"), "{detail}");
}

#[tokio::test]
async fn db_size_probe_failure_is_refused() {
    let check = self_check_fixture(Path::new("/srv/canterlot"));
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(info_json(&[])));
    fake.on(
        &["volume", "inspect"],
        FakeOutput::ok("/srv/docker/volumes/canterlot-aio_backups/_data\n"),
    );
    fake.on(
        &["run", "--rm"],
        FakeOutput::ok("Filesystem 1-blocks Used Available Capacity Mounted on\n/dev/sda 100 1 500000000000 1% /srv/docker\n"),
    );
    fake.on(&["exec", "pg-id"], FakeOutput::fail(1, "du failed"));
    fake.on(
        &["manifest", "inspect"],
        FakeOutput::ok(
            json!({"config": {"size": 1_000u64}, "layers": [{"size": 1_000u64}]}).to_string(),
        ),
    );
    let refusal = preflight::check_disk(
        &fake.docker(),
        &check,
        &disk_environment(),
        &["registry.example/hub@sha256:bbbb".into()],
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.code, "low_disk");
    let detail = refusal.detail.clone().unwrap_or_default();
    assert!(detail.contains("db_size_unknown"), "{detail}");
}

#[test]
fn request_binding_rejects_a_different_target_for_the_same_run() {
    let dir = tempfile::tempdir().unwrap();
    record::remember_request_with_intent(dir.path(), "req", "run-1", "1.1.0", "1.0.0").unwrap();
    let refused =
        record::remember_request_with_intent(dir.path(), "req", "run-1", "1.2.0", "1.0.0");
    assert!(refused.is_err(), "same request accepted a different target");
    let binding = record::request_binding(dir.path(), "req")
        .unwrap()
        .expect("binding survives conflict");
    assert_eq!(binding.run, "run-1");
    assert_eq!(binding.target.as_deref(), Some("1.1.0"));
}

#[tokio::test]
async fn reserved_run_id_is_used_and_replayed_without_a_new_handoff() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve
        .apply_reserved("1.1.0", "1.0.0", "req-reserved", Some("reserved-run-id"))
        .await
        .unwrap();
    assert_eq!(accepted.run_id, "reserved-run-id");
    serve.wait_prepared(&accepted.run_id).await;
    let record = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(record.id, "reserved-run-id");
    let binding = record::request_binding(state.path(), "req-reserved")
        .unwrap()
        .unwrap();
    assert_eq!(binding.run, "reserved-run-id");
    assert_eq!(binding.target.as_deref(), Some("1.1.0"));
    let pulls = fake.calls_starting(&["pull"]).len();
    let helpers = fake.calls_starting(&["run", "-d"]).len();

    let mismatch = serve
        .apply_reserved("1.1.0", "1.0.0", "req-reserved", Some("another-run-id"))
        .await
        .unwrap_err();
    assert_eq!(mismatch.code, "unknown_release");
    assert_eq!(mismatch.detail.as_deref(), Some("run_id_conflict"));
    let replay = serve
        .apply_reserved("1.1.0", "1.0.0", "req-reserved", Some("reserved-run-id"))
        .await
        .unwrap();
    assert_eq!(replay.run_id, "reserved-run-id");
    let replay_without_id = serve.apply("1.1.0", "1.0.0", "req-reserved").await.unwrap();
    assert_eq!(replay_without_id.run_id, "reserved-run-id");
    let conflict = serve
        .apply_reserved("1.2.0", "1.0.0", "req-reserved", Some("reserved-run-id"))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, "unknown_release");
    assert_eq!(conflict.detail.as_deref(), Some("request_intent_conflict"));
    assert_eq!(fake.calls_starting(&["pull"]).len(), pulls);
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), helpers);
    assert_eq!(
        run_record::load(state.path()).unwrap().unwrap().id,
        "reserved-run-id"
    );
}

#[tokio::test]
async fn failed_binding_storage_does_not_hand_off_to_the_helper() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    // Каталог вместо файла связи делает чтение и запись связи невозможными до эффекта.
    std::fs::create_dir(state.path().join("requests.json")).unwrap();
    let refusal = serve
        .apply("1.1.0", "1.0.0", "req-binding-fault")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "unavailable", "{refusal:?}");
    assert!(run_record::load(state.path()).unwrap().is_none());
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert!(fake.calls_starting(&["pull"]).is_empty());
}

#[tokio::test]
async fn status_exposes_revision_current_and_previous_operations() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let mut first = RunRecord::new("run-first", "1.0.0", "1.1.0");
    first.state = RunState::Done;
    first.outcome = Some("done".into());
    first.finished_at = Some(first.started_at);
    run_record::save(state.path(), &first).unwrap();
    let fake = FakeDocker::new();
    let config = serve_config(
        &fake,
        install.path(),
        state.path(),
        updater_support::release_source("http://127.0.0.1:0"),
        run_dir.path(),
    );
    let serve = Arc::new(Serve::open(config).await.unwrap());
    let settled = serve.status();
    assert!(settled.revision >= 1);
    assert!(settled.available || settled.reason.is_some());
    assert!(settled.current.is_none());
    assert_eq!(settled.last.as_ref().unwrap().id, "run-first");
    assert!(chrono::DateTime::parse_from_rfc3339(&settled.observed_at).is_ok());

    let mut second = RunRecord::new("run-second", "1.1.0", "1.2.0");
    second.state = RunState::Applying;
    second.phase = Some("prepared".into());
    second.previous = Some(Box::new(first.clone()));
    run_record::save(state.path(), &second).unwrap();
    let active = serve.status();
    assert!(active.revision > settled.revision);
    assert_eq!(active.current.as_ref().unwrap().id, "run-second");
    assert_eq!(active.last.as_ref().unwrap().id, "run-first");
    assert_eq!(active.run.as_ref().unwrap().id, "run-second");
    assert!(active.run_reservation);
}

fn write_legacy_reservation(state: &Path, request: &str, run: &str, target: &str) {
    let entries = json!([{
        "id": request,
        "run": run,
        "target": target,
        "hub_version": "1.0.0",
    }]);
    std::fs::write(
        state.join("requests.json"),
        serde_json::to_vec(&entries).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn review_reservation_without_run_record_is_not_reported_as_launched() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    write_legacy_reservation(state.path(), "req-reserved", "run-reserved", "1.1.0");
    let accepted = serve.apply("1.1.0", "1.0.0", "req-reserved").await.unwrap();
    assert_eq!(accepted.run_id, "run-reserved");
    let record = run_record::load(state.path()).unwrap();
    assert!(
        record.is_some(),
        "reservation returned 202 without any run record"
    );
    serve.wait_prepared(&accepted.run_id).await;
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
    assert_eq!(fake.calls_starting(&["pull"]).len(), 1);
}

#[tokio::test]
async fn review_failed_binding_write_stops_before_preparation() {
    use std::os::unix::fs::PermissionsExt;
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    std::fs::write(state.path().join(".lock"), b"").unwrap();
    std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
    let result = serve.apply("1.1.0", "1.0.0", "req-write-fault").await;
    let _ = std::fs::set_permissions(state.path(), std::fs::Permissions::from_mode(0o700));
    let refusal = result.unwrap_err();
    assert_eq!(refusal.code, "unavailable", "{refusal:?}");
    assert_eq!(refusal.detail.as_deref(), Some("request_binding_write"));
    assert!(!state.path().join("release-1.1.0").exists());
    assert!(run_record::load(state.path()).unwrap().is_none());
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert!(fake.calls_starting(&["pull"]).is_empty());
}

#[tokio::test]
async fn review_concurrent_replay_of_reservation_launches_once() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    write_legacy_reservation(state.path(), "req-concurrent", "run-concurrent", "1.1.0");
    let (a, b) = tokio::join!(
        serve.apply("1.1.0", "1.0.0", "req-concurrent"),
        serve.apply("1.1.0", "1.0.0", "req-concurrent")
    );
    let record = run_record::load(state.path()).unwrap();
    assert!(
        record.is_some(),
        "concurrent replay accepted reservation without run: {a:?} / {b:?}"
    );
    let run_id = record.unwrap().id;
    serve.wait_prepared(&run_id).await;
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
    assert_eq!(fake.calls_starting(&["pull"]).len(), 1);
    assert!(
        matches!(a, Ok(ref accepted) if accepted.run_id == run_id)
            || matches!(b, Ok(ref accepted) if accepted.run_id == run_id)
    );
}

#[test]
fn review_record_rejects_reusing_reserved_run_id_for_other_request() {
    let dir = tempfile::tempdir().unwrap();
    record::remember_request_with_intent(dir.path(), "A", "run-X", "1.1.0", "1.0.0").unwrap();
    let b = record::remember_request_with_intent(dir.path(), "B", "run-X", "1.1.0", "1.0.0");
    let c = record::remember_request_with_intent(dir.path(), "C", "run-X", "1.1.0", "1.0.0");
    assert!(b.is_err(), "run id reused by B");
    assert!(c.is_err(), "run id reused by C");
    assert_eq!(
        record::request_binding(dir.path(), "A")
            .unwrap()
            .unwrap()
            .run
            .as_str(),
        "run-X"
    );
    assert!(record::request_binding(dir.path(), "B").unwrap().is_none());
    assert!(record::request_binding(dir.path(), "C").unwrap().is_none());
}

#[tokio::test]
async fn review_evicted_request_cannot_restart_after_64_runs() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve
        .apply_reserved("1.1.0", "1.0.0", "req-evicted", Some("run-evicted"))
        .await
        .unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    let mut other = RunRecord::new("run-other", "1.1.0", "1.2.0");
    other.state = RunState::Done;
    other.outcome = Some("done".into());
    other.finished_at = Some(other.started_at);
    run_record::save(state.path(), &other).unwrap();
    for n in 0..=record::REQUESTS_CAP {
        record::remember_request(
            state.path(),
            &format!("later-{n}"),
            &format!("run-later-{n}"),
        )
        .unwrap();
    }
    assert!(
        record::request_run(state.path(), "req-evicted")
            .unwrap()
            .is_none()
    );
    let replay = serve
        .apply_reserved("1.1.0", "1.0.0", "req-evicted", Some("run-evicted"))
        .await
        .unwrap();
    assert_eq!(replay.run_id, "run-evicted");
    assert_eq!(
        run_record::load(state.path()).unwrap().unwrap().id,
        "run-other",
        "evicted request restarted work over the current record"
    );
}

#[tokio::test]
async fn review_post_rename_sync_uncertainty_resumes_once() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    record::remember_request_with_intent(
        state.path(),
        "req-sync-uncertain",
        "run-sync-uncertain",
        "1.1.0",
        "1.0.0",
    )
    .unwrap();
    canterlot_ctl::fsx::fail_next_atomic_parent_sync_for("requests_ledger.json");
    let failed = serve
        .apply_reserved(
            "1.1.0",
            "1.0.0",
            "req-sync-uncertain",
            Some("run-sync-uncertain"),
        )
        .await
        .unwrap_err();
    assert_eq!(failed.code, "unavailable", "{failed:?}");
    assert_eq!(failed.detail.as_deref(), Some("request_binding_write"));
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.id, "run-sync-uncertain");
    assert!(saved.helper.is_none());
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert!(fake.calls_starting(&["pull"]).is_empty());

    let replay = serve
        .apply_reserved(
            "1.1.0",
            "1.0.0",
            "req-sync-uncertain",
            Some("run-sync-uncertain"),
        )
        .await
        .unwrap();
    assert_eq!(replay.run_id, "run-sync-uncertain");
    serve.wait_prepared(&replay.run_id).await;
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
    assert_eq!(fake.calls_starting(&["pull"]).len(), 1);
    let after = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(after.id, "run-sync-uncertain");
    assert!(after.helper.is_some());
}
#[test]
fn review_round3_old_lookup_ignores_uncommitted_reservation_until_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    record::remember_request_with_intent(dir.path(), "req", "run", "1.1.0", "1.0.0").unwrap();
    assert_eq!(
        record::request_run(dir.path(), "req").unwrap(),
        None,
        "old-format lookup accepted an uncommitted reservation"
    );
    let binding = record::ledger_binding(dir.path(), "req").unwrap().unwrap();
    assert!(!binding.committed);
    let mut run = RunRecord::new("run", "1.0.0", "1.1.0");
    run.request_id = Some("req".into());
    record::save(dir.path(), &run).unwrap();
    record::remember_request_with_intent(dir.path(), "req", "run", "1.1.0", "1.0.0").unwrap();
    assert_eq!(
        record::request_run(dir.path(), "req").unwrap().as_deref(),
        Some("run")
    );
    assert!(
        record::ledger_binding(dir.path(), "req")
            .unwrap()
            .unwrap()
            .committed
    );
}

#[tokio::test]
async fn review_round3_failed_prepare_old_lookup_then_confirmed_compatible() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let broken = ReleaseServer::start_without_sums("1.1.0", &[]).await;
    let fake1 = FakeDocker::new();
    script_stack(&fake1, install.path());
    let serve1 = ready_serve(
        &fake1,
        install.path(),
        state.path(),
        broken.source.clone(),
        run_dir.path(),
    )
    .await;
    let refusal = serve1
        .apply("1.1.0", "1.0.0", "req-boundary")
        .await
        .unwrap_err();
    assert_eq!(refusal.code, "unknown_release", "{refusal:?}");
    assert!(run_record::load(state.path()).unwrap().is_none());
    assert_eq!(
        record::request_run(state.path(), "req-boundary").unwrap(),
        None,
        "failed prepare left an old-visible acceptance"
    );
    let reserved = record::ledger_binding(state.path(), "req-boundary")
        .unwrap()
        .unwrap();
    assert!(!reserved.committed);

    let valid = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake2 = FakeDocker::new();
    script_stack(&fake2, install.path());
    let serve2 = ready_serve(
        &fake2,
        install.path(),
        state.path(),
        valid.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve2
        .apply("1.1.0", "1.0.0", "req-boundary")
        .await
        .unwrap();
    assert_eq!(accepted.run_id, reserved.run);
    serve2.wait_prepared(&accepted.run_id).await;
    assert_eq!(
        record::request_run(state.path(), "req-boundary")
            .unwrap()
            .as_deref(),
        Some(reserved.run.as_str())
    );
    assert!(
        record::ledger_binding(state.path(), "req-boundary")
            .unwrap()
            .unwrap()
            .committed
    );
    assert_eq!(fake2.calls_starting(&["run", "-d"]).len(), 1);
}

#[tokio::test]
async fn review_round3_explicit_run_id_conflict_fast_and_locked() {
    // Быстрый подтверждённый путь.
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let accepted = serve
        .apply_reserved("1.1.0", "1.0.0", "req-stable", Some("run-stable"))
        .await
        .unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    let pulls = fake.calls_starting(&["pull"]).len();
    let helpers = fake.calls_starting(&["run", "-d"]).len();
    let conflict = serve
        .apply_reserved("1.1.0", "1.0.0", "req-stable", Some("run-other"))
        .await
        .unwrap_err();
    assert_eq!(conflict.code, "unknown_release", "{conflict:?}");
    assert_eq!(conflict.detail.as_deref(), Some("run_id_conflict"));
    assert_eq!(fake.calls_starting(&["pull"]).len(), pulls);
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), helpers);
    assert_eq!(
        serve
            .apply_reserved("1.1.0", "1.0.0", "req-stable", Some("run-stable"))
            .await
            .unwrap()
            .run_id,
        "run-stable"
    );
    assert_eq!(
        serve
            .apply("1.1.0", "1.0.0", "req-stable")
            .await
            .unwrap()
            .run_id,
        "run-stable"
    );
    assert_eq!(fake.calls_starting(&["pull"]).len(), pulls);
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), helpers);

    // Ранний возврат под сериализацией: запись прогона есть, устойчивой связи ещё нет.
    let install2 = tempfile::tempdir().unwrap();
    let state2 = tempfile::tempdir().unwrap();
    let run_dir2 = tempfile::tempdir().unwrap();
    write_install(install2.path());
    let mut record = RunRecord::new("run-current", "1.0.0", "1.1.0");
    record.request_id = Some("req-current".into());
    record.state = RunState::Done;
    record.outcome = Some("done".into());
    record.finished_at = Some(record.started_at);
    run_record::save(state2.path(), &record).unwrap();
    let server2 = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake2 = FakeDocker::new();
    script_stack(&fake2, install2.path());
    let serve2 = ready_serve(
        &fake2,
        install2.path(),
        state2.path(),
        server2.source.clone(),
        run_dir2.path(),
    )
    .await;
    let conflict2 = serve2
        .apply_reserved("1.1.0", "1.0.0", "req-current", Some("run-different"))
        .await
        .unwrap_err();
    assert_eq!(conflict2.code, "unknown_release", "{conflict2:?}");
    assert_eq!(conflict2.detail.as_deref(), Some("run_id_conflict"));
    assert!(fake2.calls_starting(&["pull"]).is_empty());
    assert!(fake2.calls_starting(&["run", "-d"]).is_empty());
    let exact2 = serve2
        .apply_reserved("1.1.0", "1.0.0", "req-current", None)
        .await
        .unwrap();
    assert_eq!(exact2.run_id, "run-current");
    assert!(fake2.calls_starting(&["pull"]).is_empty());
    assert!(fake2.calls_starting(&["run", "-d"]).is_empty());
}

#[tokio::test]
async fn review_round3_helper_save_loss_does_not_relaunch_helper() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    let marker = run_dir.path().join("helper-started");
    fake.on(
        &["run", "-d"],
        FakeOutput::ok("helper-id\n").writing(marker.clone(), "go"),
    );
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    canterlot_ctl::fsx::fail_next_atomic_before_rename_when_file_exists("run.json", marker.clone());
    let accepted = serve
        .apply_reserved("1.1.0", "1.0.0", "req-handoff", Some("run-handoff"))
        .await
        .unwrap();
    serve.wait_prepared(&accepted.run_id).await;
    assert_eq!(fake.calls_starting(&["run", "-d"]).len(), 1);
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.state, RunState::Applying);
    assert!(saved.helper.is_none());

    let stack_calls_before = fake.calls_starting(&["run", "--rm"]).len();
    let replay = serve
        .apply_reserved("1.1.0", "1.0.0", "req-handoff", Some("run-handoff"))
        .await
        .unwrap();
    assert_eq!(replay.run_id, "run-handoff");
    assert_eq!(
        fake.calls_starting(&["run", "-d"]).len(),
        1,
        "replay launched a second helper"
    );
    assert_eq!(
        fake.calls_starting(&["run", "--rm"]).len(),
        stack_calls_before,
        "replay prepared again instead of reconciling uncertain handoff"
    );
}

fn seed_handoff_record(state: &Path, request: &str, run: &str, target: &str) {
    let mut record = RunRecord::new(run, "1.0.0", target);
    record.request_id = Some(request.into());
    record.state = RunState::Applying;
    record.phase = Some("prepared".into());
    record.handoff_started = true;
    run_record::save(state, &record).unwrap();
    record::remember_request_with_intent(state, request, run, target, "1.0.0").unwrap();
}

fn live_helper_json(id: &str, project: &str, run: &str) -> String {
    json!({
        "Id": id,
        "Name": format!("/{id}"),
        "Config": {
            "Image": "registry.example/canterlot-updater@sha256:dddd",
            "Labels": {
                "io.github.fenicu.canterlot.update-project": project,
                "io.github.fenicu.canterlot.update-run": run
            },
            "Env": []
        },
        "State": {"Status": "running", "Running": true, "ExitCode": 0},
        "Mounts": []
    })
    .to_string()
}

async fn assert_unavailable_handoff_evidence_preserved(ps_failure: bool) {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    seed_handoff_record(state.path(), "req-handoff", "run-handoff", "1.1.0");
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    if ps_failure {
        fake.on(
            &["ps", "-a", "--filter"],
            FakeOutput::fail(1, "docker ps unavailable"),
        );
    } else {
        fake.on(&["ps", "-a", "--filter"], FakeOutput::ok("helper-live\n"));
        fake.on(
            &["inspect", "--type", "container", "helper-live"],
            FakeOutput::fail(1, "docker inspect unavailable"),
        );
    }
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(
        saved.state,
        RunState::Applying,
        "startup marked uncertain helper lost"
    );
    assert!(saved.helper.is_none());

    serve.reconcile().await;
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(
        saved.state,
        RunState::Applying,
        "periodic reconcile marked uncertain helper lost"
    );
    assert!(saved.helper.is_none());

    let stack_calls = fake.calls_starting(&["run", "--rm"]).len();
    let replay = serve
        .apply_reserved("1.1.0", "1.0.0", "req-handoff", Some("run-handoff"))
        .await
        .unwrap();
    assert_eq!(replay.run_id, "run-handoff");
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.state, RunState::Applying);
    assert!(saved.helper.is_none());
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert_eq!(fake.calls_starting(&["run", "--rm"]).len(), stack_calls);
}

#[tokio::test]
async fn review_round4_failed_ps_handoff_evidence_preserves_uncertainty() {
    assert_unavailable_handoff_evidence_preserved(true).await;
}

#[tokio::test]
async fn review_round4_failed_inspect_handoff_evidence_preserves_uncertainty() {
    assert_unavailable_handoff_evidence_preserved(false).await;
}

#[tokio::test]
async fn review_round4_live_helper_labels_reconciled_by_startup_periodic_and_replay() {
    let install = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let run_dir = tempfile::tempdir().unwrap();
    write_install(install.path());
    seed_handoff_record(state.path(), "req-handoff", "run-handoff", "1.1.0");
    let server = ReleaseServer::start("1.1.0", &release_files("1.1.0")).await;
    let fake = FakeDocker::new();
    fake.on(&["ps", "-a", "--filter"], FakeOutput::ok("helper-live\n"));
    fake.on(
        &["inspect", "--type", "container", "helper-live"],
        FakeOutput::ok(format!(
            "[{}]",
            live_helper_json("helper-live", "canterlot-aio", "run-handoff")
        )),
    );
    script_stack(&fake, install.path());
    let serve = ready_serve(
        &fake,
        install.path(),
        state.path(),
        server.source.clone(),
        run_dir.path(),
    )
    .await;
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.state, RunState::Applying);
    assert_eq!(saved.helper.as_deref(), Some("helper-live"));

    let mut reset = saved.clone();
    reset.helper = None;
    run_record::save(state.path(), &reset).unwrap();
    serve.reconcile().await;
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.state, RunState::Applying);
    assert_eq!(saved.helper.as_deref(), Some("helper-live"));

    let mut reset = saved.clone();
    reset.helper = None;
    run_record::save(state.path(), &reset).unwrap();
    let stack_calls = fake.calls_starting(&["run", "--rm"]).len();
    let replay = serve
        .apply_reserved("1.1.0", "1.0.0", "req-handoff", Some("run-handoff"))
        .await
        .unwrap();
    assert_eq!(replay.run_id, "run-handoff");
    let saved = run_record::load(state.path()).unwrap().unwrap();
    assert_eq!(saved.state, RunState::Applying);
    assert_eq!(saved.helper.as_deref(), Some("helper-live"));
    assert!(fake.calls_starting(&["run", "-d"]).is_empty());
    assert_eq!(fake.calls_starting(&["run", "--rm"]).len(), stack_calls);
}
