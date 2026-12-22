//! Объявления именованных профилей Go: локальный реестр, доверенный каталог
//! конкретного профиля, согласованная передача и запись на настоящем хабе.

use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

use canterlot_hub::{
    config::HubTimers,
    go_declarations, machines,
    testkit::{self, TestHub, spawn_test_hub},
};
use canterlot_proto::go_declarations::{
    CAPABILITY_GO_DECLARATIONS_V1, MAX_DECLARED_SOURCES, SCHEMA_VERSION, valid_declarations,
};
use canterlot_proto::worker::v1::{GoCatalogState, GoSourceState, MachineReport};
use canterlot_worker::{
    config::{WorkerConfig, WorkerTimers},
    go_profiles::{GoProfiles, PublicProfile, PublicStatus},
    machine::go_discovery::{
        CatalogEvidence, GoCatalogDiscovery, GoDiscoveryError, GoProfileDescriptor,
        HarnessCatalogEvidence, UnsupportedCatalogDiscovery, declarations_from_status,
    },
    session::{Worker, advertised_capabilities},
    store::WorkerStore,
};
use sqlx::PgPool;
use tempfile::TempDir;
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;

const MODEL_PAID: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_FREE: &str = "opencode-go/subq-savant-1.4-free";
const SECRET_SENTINEL: &str = "go-discovery-secret-sentinel";

fn ready(models: Vec<String>) -> CatalogEvidence {
    CatalogEvidence::Ready(
        models
            .into_iter()
            .map(|model| canterlot_proto::worker::v1::GoLaunchModel {
                model,
                efforts: vec!["medium".into(), "high".into()],
                default_effort: "medium".into(),
            })
            .collect(),
    )
}
struct SyntheticCatalog {
    by_account: BTreeMap<String, Vec<HarnessCatalogEvidence>>,
}

impl GoCatalogDiscovery for SyntheticCatalog {
    fn evidence(&self, profile: &GoProfileDescriptor) -> Vec<HarnessCatalogEvidence> {
        self.by_account
            .get(&profile.account)
            .cloned()
            .unwrap_or_default()
    }
}

fn evidence(harness: &str, catalog: CatalogEvidence) -> HarnessCatalogEvidence {
    HarnessCatalogEvidence {
        harness: harness.into(),
        evidence: catalog,
    }
}

fn profile_rig() -> (TempDir, GoProfiles) {
    let root = tempfile::tempdir().expect("fixture root");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("private root");
    let data = root.path().join("store");
    fs::create_dir_all(&data).expect("data dir");
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("private data");
    let profiles = GoProfiles::new(data);
    (root, profiles)
}

fn create_profiles(profiles: &GoProfiles) {
    profiles
        .create(
            "go-primary",
            &["pi".into(), "opencode".into()],
            true,
            true,
            format!("{SECRET_SENTINEL}-a").as_bytes(),
        )
        .expect("profile A");
    profiles
        .create(
            "go-pi",
            &["pi".into()],
            true,
            true,
            format!("{SECRET_SENTINEL}-b").as_bytes(),
        )
        .expect("profile B");
}

fn shared_source() -> SyntheticCatalog {
    let mut by_account = BTreeMap::new();
    by_account.insert(
        "go-primary".into(),
        vec![
            evidence("pi", ready(vec![MODEL_PAID.into(), MODEL_FREE.into()])),
            evidence("opencode", ready(vec![MODEL_PAID.into()])),
        ],
    );
    // B разрешён только Pi; лишнее свидетельство OpenCode не должно создать B/opencode.
    by_account.insert(
        "go-pi".into(),
        vec![
            evidence("pi", ready(vec![MODEL_FREE.into()])),
            evidence("opencode", ready(vec![MODEL_PAID.into()])),
        ],
    );
    SyntheticCatalog { by_account }
}

#[test]
fn shared_a_and_pi_only_b_declare_exact_sets_without_cross_profile_synthesis() {
    let (_root, profiles) = profile_rig();
    create_profiles(&profiles);
    let status = profiles.status().expect("registry status");
    let source = shared_source();
    let declarations = declarations_from_status(&status, &source).expect("declarations");
    assert!(valid_declarations(&declarations));
    assert_eq!(declarations.schema_version, SCHEMA_VERSION);
    assert_eq!(declarations.sources.len(), 2);
    assert!(
        declarations
            .sources
            .iter()
            .all(|s| s.source_state == GoSourceState::Ready as i32)
    );
    assert_eq!(declarations.launches.len(), 3);
    let launch = |harness: &str, account: &str| {
        declarations
            .launches
            .iter()
            .find(|l| l.harness == harness && l.account == account)
            .unwrap_or_else(|| panic!("missing launch {harness}/{account}"))
    };
    let a_pi = launch("pi", "go-primary");
    assert_eq!(a_pi.models, vec![MODEL_PAID, MODEL_FREE]);
    assert_eq!(a_pi.catalog_state, GoCatalogState::Ready as i32);
    let a_oc = launch("opencode", "go-primary");
    assert_eq!(a_oc.models, vec![MODEL_PAID]);
    let b_pi = launch("pi", "go-pi");
    assert_eq!(b_pi.models, vec![MODEL_FREE]);
    assert!(
        !declarations
            .launches
            .iter()
            .any(|l| l.account == "go-pi" && l.harness == "opencode"),
        "Pi-only B must not get a synthetic OpenCode launch"
    );

    // Штатный источник без готового интерфейса адаптеров честно не разрешает запуск.
    let unsupported = declarations_from_status(&status, &UnsupportedCatalogDiscovery)
        .expect("unsupported declarations");
    assert!(valid_declarations(&unsupported));
    assert_eq!(unsupported.sources.len(), 2);
    assert_eq!(unsupported.launches.len(), 3);
    assert!(
        unsupported.launches.iter().all(|l| {
            l.catalog_state == GoCatalogState::Unsupported as i32 && l.models.is_empty()
        })
    );
    // Источник опроса не зависит от каталога моделей.
    let poll_b = unsupported
        .sources
        .iter()
        .find(|s| s.account == "go-pi")
        .expect("Pi-only source");
    assert_eq!(poll_b.source_state, GoSourceState::Ready as i32);

    // На проводе и в объявлениях нет синтетического ключа и путей фикстуры.
    let report = MachineReport {
        go_declarations: Some(declarations.clone()),
        ..Default::default()
    };
    use prost::Message as _;
    let bytes = report.encode_to_vec();
    for forbidden in [
        SECRET_SENTINEL.as_bytes(),
        _root.path().as_os_str().as_encoded_bytes(),
    ] {
        assert!(
            !bytes
                .windows(forbidden.len())
                .any(|window| window == forbidden)
        );
    }
}

#[test]
fn missing_stale_uncertain_and_empty_catalogs_never_become_ready() {
    let (_root, profiles) = profile_rig();
    create_profiles(&profiles);
    let status = profiles.status().expect("registry status");
    let mut by_account: BTreeMap<String, Vec<HarnessCatalogEvidence>> = BTreeMap::new();
    by_account.insert(
        "go-primary".into(),
        vec![
            evidence("pi", CatalogEvidence::Missing),
            evidence("opencode", ready(vec![])),
        ],
    );
    by_account.insert(
        "go-pi".into(),
        vec![
            evidence("pi", CatalogEvidence::Stale),
            evidence("opencode", CatalogEvidence::Uncertain),
        ],
    );
    let declarations =
        declarations_from_status(&status, &SyntheticCatalog { by_account }).expect("declarations");
    assert!(valid_declarations(&declarations));
    assert_eq!(declarations.launches.len(), 3);
    for launch in &declarations.launches {
        assert_ne!(launch.catalog_state, GoCatalogState::Ready as i32);
        assert!(
            launch.models.is_empty(),
            "uncertain catalog cannot carry models"
        );
    }
    let state = |harness: &str, account: &str| {
        declarations
            .launches
            .iter()
            .find(|l| l.harness == harness && l.account == account)
            .map(|l| l.catalog_state)
            .unwrap()
    };
    assert_eq!(state("pi", "go-primary"), GoCatalogState::Missing as i32);
    assert_eq!(
        state("opencode", "go-primary"),
        GoCatalogState::Uncertain as i32
    );
    assert_eq!(state("pi", "go-pi"), GoCatalogState::Stale as i32);
    assert!(
        !declarations
            .launches
            .iter()
            .any(|l| l.harness == "opencode" && l.account == "go-pi")
    );
}

#[test]
fn gated_report_hides_declarations_without_negotiated_capability() {
    let (_root, profiles) = profile_rig();
    create_profiles(&profiles);
    let status = profiles.status().expect("registry status");
    let declarations = declarations_from_status(&status, &shared_source()).expect("declarations");
    let report = MachineReport {
        go_declarations: Some(declarations.clone()),
        ..Default::default()
    };
    let old_peer = canterlot_worker::machine::gated_report(report.clone(), &["pilot_v1".into()]);
    assert!(old_peer.go_declarations.is_none());
    let new_peer = canterlot_worker::machine::gated_report(
        report,
        &["pilot_v1".into(), CAPABILITY_GO_DECLARATIONS_V1.into()],
    );
    assert_eq!(new_peer.go_declarations, Some(declarations));
    let root = tempfile::tempdir().unwrap();
    let config: WorkerConfig = toml::from_str(&format!(
        r#"
hub_url = "https://localhost:1"
ca_cert = "{0}/ca.pem"
token_file = "{0}/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{0}/store"
[pi]
executable = "/opt/pi"
"#,
        root.path().display()
    ))
    .unwrap();
    assert!(
        !advertised_capabilities(&config, false)
            .contains(&CAPABILITY_GO_DECLARATIONS_V1.to_string()),
        "base legacy advertisement stays free of release-gated capabilities"
    );
    assert!(canterlot_proto::release::ReleaseGates::RELEASE.go_declarations());
    assert!(!canterlot_proto::release::ReleaseGates::tests_with_go_off().go_declarations());
}

struct RawEvidence {
    by_account: BTreeMap<String, Vec<HarnessCatalogEvidence>>,
}

impl GoCatalogDiscovery for RawEvidence {
    fn evidence(&self, profile: &GoProfileDescriptor) -> Vec<HarnessCatalogEvidence> {
        self.by_account
            .get(&profile.account)
            .cloned()
            .unwrap_or_default()
    }
}

#[test]
fn contradictory_or_malformed_evidence_fails_closed_only_for_affected_launches() {
    let (_root, profiles) = profile_rig();
    create_profiles(&profiles);
    let status = profiles.status().expect("registry status");

    let mut by_account = BTreeMap::new();
    by_account.insert(
        "go-primary".into(),
        vec![
            evidence(
                "pi",
                ready(vec![MODEL_PAID.into(), "not-a-go-model".into()]),
            ),
            evidence("opencode", ready(vec![MODEL_PAID.into()])),
            evidence("opencode", ready(vec![MODEL_FREE.into()])),
        ],
    );
    by_account.insert(
        "go-pi".into(),
        vec![evidence("pi", ready(vec![MODEL_FREE.into()]))],
    );
    let declarations = declarations_from_status(&status, &RawEvidence { by_account })
        .expect("declarations with healthy sibling");
    assert!(valid_declarations(&declarations));
    let state = |harness: &str, account: &str| {
        declarations
            .launches
            .iter()
            .find(|launch| launch.harness == harness && launch.account == account)
            .map(|launch| (launch.catalog_state, launch.models.clone()))
            .expect("launch present")
    };
    assert_eq!(
        state("pi", "go-primary"),
        (GoCatalogState::Uncertain as i32, Vec::new())
    );
    assert_eq!(
        state("opencode", "go-primary"),
        (GoCatalogState::Uncertain as i32, Vec::new())
    );
    assert_eq!(
        state("pi", "go-pi"),
        (GoCatalogState::Ready as i32, vec![MODEL_FREE.to_owned()])
    );

    // Дубликат модели в Ready — тоже противоречивое доказательство, а не чистый список.
    let mut by_account = BTreeMap::new();
    by_account.insert(
        "go-primary".into(),
        vec![
            evidence("pi", ready(vec![MODEL_PAID.into(), MODEL_PAID.into()])),
            evidence("opencode", ready(vec![MODEL_PAID.into()])),
        ],
    );
    by_account.insert(
        "go-pi".into(),
        vec![evidence("pi", ready(vec![MODEL_FREE.into()]))],
    );
    let declarations = declarations_from_status(&status, &RawEvidence { by_account })
        .expect("declarations with healthy sibling");
    let state = |harness: &str, account: &str| {
        declarations
            .launches
            .iter()
            .find(|launch| launch.harness == harness && launch.account == account)
            .map(|launch| (launch.catalog_state, launch.models.clone()))
            .expect("launch present")
    };
    assert_eq!(
        state("pi", "go-primary"),
        (GoCatalogState::Uncertain as i32, Vec::new())
    );
    assert_eq!(
        state("opencode", "go-primary"),
        (GoCatalogState::Ready as i32, vec![MODEL_PAID.to_owned()])
    );
    assert_eq!(
        state("pi", "go-pi"),
        (GoCatalogState::Ready as i32, vec![MODEL_FREE.to_owned()])
    );
}

#[test]
fn overcapacity_is_an_error_not_a_truncated_full_snapshot() {
    let profiles_ = (0..=MAX_DECLARED_SOURCES)
        .map(|index| PublicProfile {
            account: format!("go-{index}"),
            profile_id: format!("00000000-0000-4000-8000-{index:012}"),
            binding_revision: format!("00000000-0000-4001-8000-{index:012}"),
            harnesses: vec!["pi".into()],
            extra_usage_off_confirmed: true,
            distinct_quota_confirmed: true,
            source_state: "ok".into(),
            provider_access: "unverified".into(),
            activation: "disabled".into(),
        })
        .collect();
    let status = PublicStatus {
        profiles: profiles_,
    };
    assert_eq!(
        declarations_from_status(&status, &UnsupportedCatalogDiscovery),
        Err(GoDiscoveryError::OverCapacity)
    );
}

fn hub_timers() -> HubTimers {
    HubTimers {
        dispatch_sweep: Duration::from_millis(25),
        ..Default::default()
    }
}

async fn wait_for_report(pool: &PgPool, machine: Uuid) {
    timeout(Duration::from_secs(15), async {
        loop {
            let done: bool =
                sqlx::query_scalar("select reported_at is not null from machines where id=$1")
                    .bind(machine)
                    .fetch_one(pool)
                    .await
                    .expect("machine report query");
            if done {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("machine report arrives");
}

async fn stop_worker(
    stop: watch::Sender<bool>,
    join: tokio::task::JoinHandle<Result<(), canterlot_worker::session::WorkerError>>,
) {
    stop.send(true).unwrap();
    timeout(Duration::from_secs(5), join)
        .await
        .expect("worker stops in time")
        .expect("worker task")
        .expect("worker result");
}

#[tokio::test]
async fn worker_registry_declarations_travel_negotiated_path_to_hub_postgres() {
    let pool = testkit::db().await;
    let hub: TestHub = spawn_test_hub(pool.clone(), hub_timers()).await;
    let directory = TempDir::new().unwrap();
    let machine = machines::add(&pool, hub.installation.owner_id, "go-declarations-test")
        .await
        .expect("machine");
    let token_file = directory.path().join("token");
    fs::write(&token_file, machine.token).unwrap();
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
    let ca_cert = directory.path().join("ca.pem");
    fs::write(&ca_cert, &hub.pki.ca_pem).unwrap();
    let data_dir = directory.path().join("store");
    let store = WorkerStore::open(&data_dir).expect("worker store");
    let profiles = GoProfiles::new(&data_dir);
    create_profiles(&profiles);
    let secrets_guard = crate::support::TempSecrets::new();
    let config = WorkerConfig {
        secrets: secrets_guard.config(),
        memory: Default::default(),
        jobs: Default::default(),
        machine: Default::default(),
        attachments: Default::default(),
        claude_code: None,
        codex: None,
        hub_url: format!("https://localhost:{}", hub.addr.port()),
        ca_cert,
        token_file,
        machine_id: machine.machine_id,
        installation_id: hub.installation.installation_id,
        restore_generation: hub.installation.restore_generation,
        data_dir: data_dir.clone(),
        timers: WorkerTimers {
            handshake: Duration::from_secs(2),
            heartbeat: Duration::from_millis(40),
            heartbeat_ack: Duration::from_millis(200),
            range_ack: Duration::from_millis(300),
            backoff_min: Duration::from_millis(200),
            backoff_max: Duration::from_millis(400),
            backoff_reset_after: Duration::from_millis(500),
            ..Default::default()
        },
        execution: Default::default(),
        opencode: None,
        pi: None,
        legacy_ignored: None,
        hub_dial: None,
        runners: Default::default(),
        shutdown_inhibit: false,
        container: Default::default(),
        go_profiles: Default::default(),
    };
    let worker = Worker::new(config, store)
        .with_runtime_dir(data_dir.join("runtime"))
        .with_release_gates(canterlot_proto::release::ReleaseGates::tests_with_go_declarations())
        .with_go_catalog_source(Arc::new(shared_source()));
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_for_report(&pool, machine.machine_id).await;
    let connection = hub
        .registry
        .connection_id(machine.machine_id)
        .expect("worker connection");
    let mut conn = pool.acquire().await.expect("db connection");
    let sets = go_declarations::load_launch_sets_in_tx(
        &mut conn,
        hub.installation.owner_id,
        machine.machine_id,
        connection,
        hub.installation.restore_generation,
    )
    .await
    .expect("load declarations");
    assert_eq!(sets.len(), 3, "shared A Pi+OpenCode and Pi-only B");
    let b_poll = go_declarations::load_poll_source_in_tx(
        &mut conn,
        hub.installation.owner_id,
        machine.machine_id,
        connection,
        hub.installation.restore_generation,
        "go-pi",
    )
    .await
    .expect("poll query")
    .expect("B poll source");
    let b_source = go_declarations::load_source_in_tx(
        &mut conn,
        hub.installation.owner_id,
        machine.machine_id,
        connection,
        hub.installation.restore_generation,
        "go-pi",
    )
    .await
    .expect("source query")
    .expect("B source");
    assert_eq!(b_poll.profile_id, b_source.profile_id);
    assert_eq!(b_poll.binding_revision, b_source.binding_revision);
    assert!(
        sets.iter()
            .any(|s| s.harness == "pi" && s.account == "go-pi")
    );
    assert!(
        go_declarations::load_launch_set_in_tx(
            &mut conn,
            hub.installation.owner_id,
            machine.machine_id,
            connection,
            hub.installation.restore_generation,
            "opencode",
            "go-pi",
        )
        .await
        .expect("negative query")
        .is_none()
    );
    drop(conn);
    stop_worker(stop, join).await;
    hub.shutdown.send(()).unwrap();
    timeout(Duration::from_secs(5), hub.join)
        .await
        .expect("hub stops in time")
        .expect("hub task")
        .expect("hub result");
    drop(secrets_guard);
}
