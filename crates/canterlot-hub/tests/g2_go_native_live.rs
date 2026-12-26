//! Живой снимок нативного каталога Go в реестре хаба и разрешение кандидата.

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    go_declarations::{self, NativeCatalogCandidate},
    grpc::{Ingest as _, PROTOCOL_VERSION},
    ingest::Ingest,
    machines::{self, NewMachine},
    testkit::{self, TestHub},
};
use canterlot_proto::{
    go_declarations::{
        CAPABILITY_GO_DECLARATIONS_V1 as V1, SCHEMA_VERSION as V1_SCHEMA, valid_declarations,
    },
    go_native_catalog::{
        CAPABILITY_GO_NATIVE_CATALOG_V1 as NATIVE, SCHEMA_VERSION, empty_native_catalog,
        valid_native_catalog,
    },
    worker::v1::{self as pb, control_up::Msg as Up},
};
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

const PILOT: &str = "pilot_v1";
const WAIT: Duration = Duration::from_secs(20);
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";
const MODEL_SECOND: &str = "opencode-go/subq-savant-1.4-free";

fn source_pins() -> Vec<(String, Uuid, Uuid)> {
    ["usage-main", "usage-pi", "usage-unready", "usage-changed"]
        .into_iter()
        .enumerate()
        .map(|(i, account)| {
            (
                account.into(),
                Uuid::from_u128(10 + i as u128),
                Uuid::from_u128(20 + i as u128),
            )
        })
        .collect()
}

fn declaration_sources(states: &[pb::GoSourceState]) -> Vec<pb::GoSourceDeclaration> {
    source_pins()
        .into_iter()
        .zip(states)
        .map(
            |((account, profile_id, binding_revision), state)| pb::GoSourceDeclaration {
                account,
                profile_id: profile_id.to_string(),
                binding_revision: binding_revision.to_string(),
                source_state: *state as i32,
            },
        )
        .collect()
}

fn model(name: &str, efforts: &[&str], default_effort: &str) -> pb::GoLaunchModel {
    pb::GoLaunchModel {
        model: name.into(),
        efforts: efforts.iter().map(|effort| (*effort).into()).collect(),
        default_effort: default_effort.into(),
    }
}

fn entry(
    name: &str,
    harness: &str,
    index: u128,
    usage_source: &str,
    state: pb::GoCatalogState,
    models: Vec<pb::GoLaunchModel>,
) -> pb::GoNativeCatalogEntry {
    pb::GoNativeCatalogEntry {
        profile_name: name.into(),
        harness: harness.into(),
        native_profile_id: Uuid::from_u128(30 + index).to_string(),
        native_revision: Uuid::from_u128(40 + index).to_string(),
        usage_source: usage_source.into(),
        catalog_state: state as i32,
        models,
    }
}

fn catalog() -> pb::GoNativeCatalog {
    pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![
            entry(
                "native-main",
                "opencode",
                0,
                "usage-main",
                pb::GoCatalogState::Ready,
                vec![model(MODEL, &["medium", "high"], "medium")],
            ),
            entry(
                "native-pi",
                "pi",
                1,
                "usage-pi",
                pb::GoCatalogState::Ready,
                vec![model(MODEL_SECOND, &["low", "high"], "high")],
            ),
        ],
    }
}

fn replacement() -> pb::GoNativeCatalog {
    pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![entry(
            "native-main",
            "pi",
            5,
            "usage-main",
            pb::GoCatalogState::Ready,
            vec![model(MODEL_SECOND, &["low"], "low")],
        )],
    }
}

fn declaration_states() -> Vec<pb::GoSourceState> {
    vec![
        pb::GoSourceState::Ready,
        pb::GoSourceState::Ready,
        pb::GoSourceState::Ready,
        pb::GoSourceState::Changed,
    ]
}

fn declarations() -> pb::GoDeclarations {
    pb::GoDeclarations {
        schema_version: V1_SCHEMA,
        sources: declaration_sources(&declaration_states()),
        launches: Vec::new(),
    }
}

fn resolution_catalog() -> pb::GoNativeCatalog {
    pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![
            entry(
                "native-main",
                "opencode",
                0,
                "usage-main",
                pb::GoCatalogState::Ready,
                vec![model(MODEL, &["medium", "high"], "medium")],
            ),
            entry(
                "native-pi",
                "pi",
                1,
                "usage-pi",
                pb::GoCatalogState::Ready,
                vec![model(MODEL_SECOND, &["low", "high"], "high")],
            ),
            entry(
                "native-unready",
                "pi",
                2,
                "usage-unready",
                pb::GoCatalogState::Uncertain,
                Vec::new(),
            ),
            entry(
                "native-changed",
                "opencode",
                3,
                "usage-changed",
                pb::GoCatalogState::Ready,
                vec![model(MODEL, &["high"], "high")],
            ),
            entry(
                "native-missing",
                "pi",
                4,
                "usage-missing",
                pb::GoCatalogState::Ready,
                vec![model(MODEL, &["medium"], "medium")],
            ),
        ],
    }
}

fn report(
    marker: &str,
    declarations: Option<pb::GoDeclarations>,
    native: Option<pb::GoNativeCatalog>,
) -> pb::MachineReport {
    if let Some(native) = &native {
        assert!(
            valid_native_catalog(native),
            "{marker}: invalid native fixture"
        );
    }
    if let Some(declarations) = &declarations {
        assert!(
            valid_declarations(declarations),
            "{marker}: invalid declarations fixture"
        );
    }
    pb::MachineReport {
        worker_version: marker.into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: vec![pb::HarnessInfo {
            harness: "claude".into(),
            provider: "claude".into(),
            title: "Synthetic Claude".into(),
            account: "ordinary".into(),
            ..Default::default()
        }],
        go_declarations: declarations,
        go_native_catalog: native,
        ..Default::default()
    }
}

struct Peer {
    connection: Uuid,
    journal: String,
    accepted: Vec<String>,
    tx: mpsc::Sender<pb::ControlUp>,
    down: Streaming<pb::ControlDown>,
}

impl Peer {
    async fn connect(hub: &TestHub, machine: &NewMachine, offers: &[&str]) -> Self {
        Self::open(hub, machine, offers, Uuid::now_v7().to_string()).await
    }

    async fn open(hub: &TestHub, machine: &NewMachine, offers: &[&str], journal: String) -> Self {
        timeout(WAIT, async {
            let channel = Endpoint::from_shared(format!("https://{}", hub.addr))
                .unwrap()
                .tls_config(
                    ClientTlsConfig::new()
                        .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                        .domain_name("localhost"),
                )
                .unwrap()
                .connect()
                .await
                .unwrap();
            let connection = Uuid::now_v7();
            let (tx, rx) = mpsc::channel(8);
            tx.send(pb::ControlUp {
                msg: Some(Up::Hello(pb::Hello {
                    installation_id: hub.installation.installation_id.to_string(),
                    restore_generation: hub.installation.restore_generation.to_string(),
                    machine_id: machine.machine_id.to_string(),
                    connection_id: connection.to_string(),
                    cj_journal_id: journal.clone(),
                    boot_id: Uuid::now_v7().to_string(),
                    protocol_version: PROTOCOL_VERSION,
                    stream_kind: pb::StreamKind::Control as i32,
                    optional_capabilities: offers.iter().map(|cap| (*cap).into()).collect(),
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
            let mut request = Request::new(ReceiverStream::new(rx));
            let mut token: tonic::metadata::MetadataValue<_> =
                format!("Bearer {}", machine.token).parse().unwrap();
            token.set_sensitive(true);
            request.metadata_mut().insert("authorization", token);
            let mut down = pb::worker_control_client::WorkerControlClient::new(channel)
                .control(request)
                .await
                .unwrap()
                .into_inner();
            let Some(pb::control_down::Msg::HelloReply(reply)) =
                down.message().await.unwrap().unwrap().msg
            else {
                panic!("fixture Control hello reply missing");
            };
            let hello = match reply.result {
                Some(pb::hello_reply::Result::Accepted(hello)) => hello,
                Some(pb::hello_reply::Result::Rejected(rejection)) => {
                    panic!("fixture Control hello rejected: {:?}", rejection.reason())
                }
                None => panic!("fixture Control hello reply empty"),
            };
            Self {
                connection,
                journal,
                accepted: hello.capabilities,
                tx,
                down,
            }
        })
        .await
        .expect("Control hello receipt")
    }

    async fn reconnect(mut self, hub: &TestHub, machine: &NewMachine, offers: &[&str]) -> Self {
        drop(self.tx);
        timeout(WAIT, async {
            while self.down.message().await.unwrap().is_some() {}
        })
        .await
        .expect("retired Control stream ended");
        assert_eq!(hub.registry.connection_id(machine.machine_id), None);
        Self::open(hub, machine, offers, self.journal).await
    }

    async fn commit(&mut self, report: pb::MachineReport) {
        let marker = report.worker_version.clone();
        for msg in [
            Up::MachineReport(report),
            Up::CjRecords(pb::JournalRecords {
                journal_id: self.journal.clone(),
                records: Vec::new(),
            }),
        ] {
            self.tx
                .send(pb::ControlUp { msg: Some(msg) })
                .await
                .unwrap();
        }
        timeout(WAIT, async {
            loop {
                match self
                    .down
                    .message()
                    .await
                    .unwrap()
                    .expect("Control still open")
                    .msg
                    .unwrap()
                {
                    pb::control_down::Msg::CjAck(ack)
                        if ack.journal_id == self.journal && ack.up_to_seq == 0 =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{marker}: no CJ receipt"));
    }
}

async fn start(pool: &PgPool) -> (TestHub, NewMachine) {
    let hub = testkit::spawn_test_hub(pool.clone(), HubTimers::default()).await;
    let machine = machines::add(pool, hub.installation.owner_id, "synthetic")
        .await
        .unwrap();
    (hub, machine)
}

async fn wait_synced(hub: &TestHub, machine: Uuid, connection: Uuid) {
    timeout(WAIT, async {
        loop {
            if hub
                .registry
                .testkit_report_sync_state(machine, connection)
                .is_some_and(|(_, pending)| !pending)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("report sync completed");
}

async fn load(
    pool: &PgPool,
    hub: &TestHub,
    owner: Uuid,
    machine: Uuid,
    control: Uuid,
    restore: Uuid,
) -> Option<pb::GoNativeCatalog> {
    let mut conn = pool.acquire().await.unwrap();
    go_declarations::load_current_native_catalog_in_tx(
        &mut conn,
        &hub.registry,
        owner,
        machine,
        control,
        restore,
    )
    .await
    .unwrap()
}

async fn resolve(
    pool: &PgPool,
    hub: &TestHub,
    owner: Uuid,
    machine: Uuid,
    control: Uuid,
    restore: Uuid,
    profile: &str,
) -> Option<NativeCatalogCandidate> {
    let mut conn = pool.acquire().await.unwrap();
    go_declarations::resolve_native_candidate_in_tx(
        &mut conn,
        &hub.registry,
        owner,
        machine,
        control,
        restore,
        profile,
    )
    .await
    .unwrap()
}

async fn visible_sources(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
) -> Vec<(String, Uuid, Uuid)> {
    let mut conn = pool.acquire().await.unwrap();
    go_declarations::load_poll_sources_in_tx(&mut conn, owner, machine, connection, restore)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.account, row.profile_id, row.binding_revision))
        .collect()
}

fn ready_source_pins() -> Vec<(String, Uuid, Uuid)> {
    source_pins().into_iter().take(3).collect()
}

#[tokio::test]
async fn native_reader_tracks_committed_snapshot_and_reconnect() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    assert_eq!(peer.accepted, [PILOT, V1, NATIVE]);

    let full = catalog();
    peer.commit(report("full", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(full.clone())
    );
    for (other_owner, other_machine, other_control, other_restore) in [
        (Uuid::now_v7(), id, peer.connection, restore),
        (owner, Uuid::now_v7(), peer.connection, restore),
        (owner, id, Uuid::now_v7(), restore),
        (owner, id, peer.connection, Uuid::now_v7()),
    ] {
        assert!(
            load(
                &pool,
                &hub,
                other_owner,
                other_machine,
                other_control,
                other_restore
            )
            .await
            .is_none(),
            "typed reader crossed its live scope"
        );
    }

    let changed = replacement();
    peer.commit(report(
        "replacement",
        Some(declarations()),
        Some(changed.clone()),
    ))
    .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(changed)
    );

    let empty = empty_native_catalog();
    peer.commit(report("empty", Some(declarations()), Some(empty.clone())))
        .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(empty),
        "an explicit empty snapshot must not read as missing evidence"
    );

    peer.commit(report("refilled", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(full.clone())
    );

    peer.commit(report("omitted", Some(declarations()), None))
        .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        None
    );

    peer.commit(report(
        "refilled-invalid",
        Some(declarations()),
        Some(full.clone()),
    ))
    .await;
    wait_synced(&hub, id, peer.connection).await;
    let mut invalid = full.clone();
    invalid.entries.push(invalid.entries[0].clone());
    assert!(!valid_native_catalog(&invalid));
    let raw = pb::MachineReport {
        worker_version: "invalid".into(),
        allowed_roots: vec!["/tmp".into()],
        harnesses: report("invalid-shape", Some(declarations()), None).harnesses,
        go_declarations: Some(declarations()),
        go_native_catalog: Some(invalid),
        ..Default::default()
    };
    peer.commit(raw).await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        None,
        "an invalid optional native snapshot must not keep old evidence"
    );
    let marker: String = sqlx::query_scalar("select worker_version from machines where id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(marker, "invalid");
    assert_eq!(
        visible_sources(&pool, owner, id, peer.connection, restore).await,
        ready_source_pins()
    );

    peer.commit(report(
        "refilled-reconnect",
        Some(declarations()),
        Some(full.clone()),
    ))
    .await;
    wait_synced(&hub, id, peer.connection).await;
    let retired = peer.connection;
    let mut peer = peer.reconnect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    assert_eq!(load(&pool, &hub, owner, id, retired, restore).await, None);
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        None,
        "reconnect must not inherit the previous native snapshot"
    );
    peer.commit(report(
        "after-reconnect",
        Some(declarations()),
        Some(full.clone()),
    ))
    .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(full)
    );
}

#[tokio::test]
async fn native_reader_requires_both_capabilities_and_current_owner_restore() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let full = catalog();

    let mut v1 = Peer::connect(&hub, &machine, &[PILOT, V1]).await;
    assert_eq!(v1.accepted, [PILOT, V1]);
    v1.commit(report("v1-only", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, v1.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, v1.connection, restore).await,
        None
    );
    assert_eq!(
        visible_sources(&pool, owner, id, v1.connection, restore).await,
        ready_source_pins()
    );

    let mut native_only = v1.reconnect(&hub, &machine, &[PILOT, NATIVE]).await;
    assert_eq!(native_only.accepted, [PILOT]);
    native_only
        .commit(report(
            "native-only",
            Some(declarations()),
            Some(full.clone()),
        ))
        .await;
    wait_synced(&hub, id, native_only.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, native_only.connection, restore).await,
        None
    );

    let mut peer = native_only
        .reconnect(&hub, &machine, &[PILOT, V1, NATIVE])
        .await;
    assert_eq!(peer.accepted, [PILOT, V1, NATIVE]);
    peer.commit(report("all", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, peer.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(full)
    );

    let other_owner = Uuid::now_v7();
    sqlx::query("insert into owners(id) values($1)")
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update machines set owner_id=$2 where id=$1")
        .bind(id)
        .bind(other_owner)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        None
    );
    assert_eq!(
        load(&pool, &hub, other_owner, id, peer.connection, restore).await,
        None
    );

    let restore_next = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(restore_next)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        None
    );
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore_next).await,
        None
    );
}

#[tokio::test]
async fn native_resolution_returns_both_pin_sets_and_rejects_unresolved_profiles() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let native = resolution_catalog();
    assert!(valid_native_catalog(&native));
    let declarations = pb::GoDeclarations {
        schema_version: V1_SCHEMA,
        sources: declaration_sources(&[
            pb::GoSourceState::Ready,
            pb::GoSourceState::Ready,
            pb::GoSourceState::Ready,
            pb::GoSourceState::Changed,
        ]),
        launches: Vec::new(),
    };
    assert!(valid_declarations(&declarations));
    peer.commit(report("resolve", Some(declarations), Some(native.clone())))
        .await;
    wait_synced(&hub, id, peer.connection).await;

    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(native),
        "raw reader must keep unresolved entries visible"
    );
    let main = resolve(
        &pool,
        &hub,
        owner,
        id,
        peer.connection,
        restore,
        "native-main",
    )
    .await
    .expect("ready native entry with ready source");
    assert_eq!(
        main,
        NativeCatalogCandidate {
            profile_name: "native-main".into(),
            harness: "opencode".into(),
            native_profile_id: Uuid::from_u128(30),
            native_revision: Uuid::from_u128(40),
            usage_source: "usage-main".into(),
            source_profile_id: Uuid::from_u128(10),
            source_binding_revision: Uuid::from_u128(20),
            account_revision: main.account_revision,
            models: vec![go_declarations::GoLaunchModel {
                model: MODEL.into(),
                efforts: vec!["medium".into(), "high".into()],
                default_effort: "medium".into(),
            }],
        }
    );
    assert!(main.account_revision > 0);
    let pi = resolve(
        &pool,
        &hub,
        owner,
        id,
        peer.connection,
        restore,
        "native-pi",
    )
    .await
    .expect("second independent pair");
    assert_eq!(pi.harness, "pi");
    assert_eq!(pi.native_profile_id, Uuid::from_u128(31));
    assert_eq!(pi.native_revision, Uuid::from_u128(41));
    assert_eq!(pi.source_profile_id, Uuid::from_u128(11));
    assert_eq!(pi.source_binding_revision, Uuid::from_u128(21));
    assert_eq!(pi.models[0].model, MODEL_SECOND);
    assert_eq!(pi.models[0].efforts, ["low", "high"]);
    assert_eq!(pi.models[0].default_effort, "high");
    assert_ne!(pi.native_profile_id, pi.source_profile_id);
    assert_ne!(pi.native_revision, pi.source_binding_revision);

    for profile in [
        "native-unready",
        "native-changed",
        "native-missing",
        "unknown-profile",
    ] {
        assert_eq!(
            resolve(&pool, &hub, owner, id, peer.connection, restore, profile).await,
            None,
            "{profile} must not become a usable candidate"
        );
    }
    for (other_owner, other_machine, other_control, other_restore) in [
        (Uuid::now_v7(), id, peer.connection, restore),
        (owner, Uuid::now_v7(), peer.connection, restore),
        (owner, id, Uuid::now_v7(), restore),
        (owner, id, peer.connection, Uuid::now_v7()),
    ] {
        assert_eq!(
            resolve(
                &pool,
                &hub,
                other_owner,
                other_machine,
                other_control,
                other_restore,
                "native-main"
            )
            .await,
            None
        );
    }
    let mut conn = pool.acquire().await.unwrap();
    assert!(
        go_declarations::load_launch_sets_in_tx(&mut conn, owner, id, peer.connection, restore)
            .await
            .unwrap()
            .is_empty(),
        "native snapshot must not create managed launches"
    );
}

#[tokio::test]
async fn retired_control_report_does_not_publish_native_snapshot() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let full = catalog();
    let mut old = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    old.commit(report("old", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, old.connection).await;
    let retired = old.connection;
    let retired_link = hub.registry.report_link(id, old.connection).unwrap();
    let mut current = old.reconnect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    current
        .commit(report("current", Some(declarations()), Some(full.clone())))
        .await;
    wait_synced(&hub, id, current.connection).await;
    assert_eq!(
        load(&pool, &hub, owner, id, current.connection, restore).await,
        Some(full.clone())
    );
    let replacement = replacement();
    Ingest::new(pool.clone())
        .with_registry(hub.registry.clone())
        .machine_report_commit(
            id,
            retired_link,
            report("retired-late", Some(declarations()), Some(replacement)),
        )
        .await
        .unwrap();
    assert_eq!(
        load(&pool, &hub, owner, id, current.connection, restore).await,
        Some(full)
    );
    assert_eq!(load(&pool, &hub, owner, id, retired, restore).await, None);
}

#[path = "g2_go_native_live/repeatable_read.rs"]
mod repeatable_read;

#[path = "g2_go_native_live/owner_binding.rs"]
mod owner_binding;
