//! Согласование наблюдаемого каталога Go и совместимость обычных отчётов.
use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    go_declarations,
    grpc::{Ingest as _, PROTOCOL_VERSION},
    ingest::Ingest,
    machines::{self, NewMachine},
    testkit::{self, TestHub},
};
use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1 as V1, SCHEMA_VERSION as V1_SCHEMA},
    go_native_catalog::{
        CAPABILITY_GO_NATIVE_CATALOG_V1 as NATIVE, SCHEMA_VERSION, empty_native_catalog,
        valid_native_catalog,
    },
    worker::v1::{self as pb, control_down::Msg as Down, control_up::Msg as Up},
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
const ACCOUNTS: [&str; 2] = ["usage-main", "usage-secondary"];
const NAMES: [&str; 2] = ["native-main", "native-secondary"];
type Pins = (String, Uuid, Uuid);

fn source_pins() -> Vec<Pins> {
    ACCOUNTS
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

fn catalog() -> pb::GoNativeCatalog {
    let entries = NAMES
        .into_iter()
        .zip(["opencode", "pi"])
        .zip(ACCOUNTS)
        .enumerate()
        .map(
            |(i, ((name, harness), usage_source))| pb::GoNativeCatalogEntry {
                profile_name: name.into(),
                harness: harness.into(),
                native_profile_id: Uuid::from_u128(30 + i as u128).to_string(),
                native_revision: Uuid::from_u128(40 + i as u128).to_string(),
                usage_source: usage_source.into(),
                catalog_state: pb::GoCatalogState::Ready as i32,
                models: vec![pb::GoLaunchModel {
                    model: MODEL.into(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                }],
            },
        )
        .collect();
    pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries,
    }
}

fn report(marker: &str, native: Option<pb::GoNativeCatalog>) -> pb::MachineReport {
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
        go_declarations: Some(pb::GoDeclarations {
            schema_version: V1_SCHEMA,
            sources: source_pins()
                .into_iter()
                .map(|(account, profile, revision)| pb::GoSourceDeclaration {
                    account,
                    profile_id: profile.to_string(),
                    binding_revision: revision.to_string(),
                    source_state: pb::GoSourceState::Ready as i32,
                })
                .collect(),
            launches: Vec::new(),
        }),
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
            let Some(Down::HelloReply(reply)) = down.message().await.unwrap().unwrap().msg else {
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
        // CJ проходит ту же очередь применения, что и MachineReport.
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
                    Down::CjAck(ack) if ack.journal_id == self.journal && ack.up_to_seq == 0 => {
                        break;
                    }
                    Down::Command(_)
                    | Down::GoUsagePoll(_)
                    | Down::PollLimits(_)
                    | Down::GoLegacySuppression(_) => {
                        panic!(
                            "{marker}: unexpected command, poll or suppression before CJ receipt"
                        );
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

async fn visible_sources(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    restore: Uuid,
) -> Vec<Pins> {
    let mut conn = pool.acquire().await.unwrap();
    let launches =
        go_declarations::load_launch_sets_in_tx(&mut conn, owner, machine, connection, restore)
            .await
            .unwrap();
    assert!(
        launches.is_empty(),
        "unexpected managed launch sets: {launches:?}"
    );
    go_declarations::load_poll_sources_in_tx(&mut conn, owner, machine, connection, restore)
        .await
        .unwrap()
        .into_iter()
        .map(|row| (row.account, row.profile_id, row.binding_revision))
        .collect()
}

async fn assert_report(
    pool: &PgPool,
    hub: &TestHub,
    machine: Uuid,
    peer: &Peer,
    marker: &str,
    expected: &[Pins],
) {
    assert_eq!(hub.registry.connection_id(machine), Some(peer.connection));
    let ordinary: Vec<(String, String, String)> = sqlx::query_as(
        "select m.worker_version, h.harness, h.account from machines m
         join machine_harnesses h on h.machine_id=m.id where m.id=$1",
    )
    .bind(machine)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        ordinary,
        [(marker.into(), "claude".into(), "ordinary".into())]
    );
    assert_eq!(
        visible_sources(
            pool,
            hub.installation.owner_id,
            machine,
            peer.connection,
            hub.installation.restore_generation
        )
        .await,
        expected,
        "{marker}"
    );
}

#[tokio::test]
async fn control_accepts_native_catalog_when_both_capabilities_are_offered() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    assert!(
        peer.accepted.iter().any(|cap| cap == V1),
        "v1 prerequisite was rejected"
    );
    assert!(
        peer.accepted.iter().any(|cap| cap == NATIVE),
        "Control Accepted omitted {NATIVE} after both offers: {:?}",
        peer.accepted
    );
    assert!(hub.registry.has_capability(machine.machine_id, NATIVE));
}

#[tokio::test]
async fn missing_offer_and_legacy_reconnect_do_not_inherit_v1_evidence() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let id = machine.machine_id;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;

    let mut v1 = Peer::connect(&hub, &machine, &[PILOT, V1]).await;
    assert_eq!(v1.accepted, [PILOT, V1]);
    v1.commit(report("v1-only", Some(catalog()))).await;
    assert_report(&pool, &hub, id, &v1, "v1-only", &source_pins()).await;

    let retired_control = v1.connection;
    let retired_link = hub.registry.report_link(id, v1.connection).unwrap();
    let mut legacy = v1.reconnect(&hub, &machine, &[PILOT]).await;
    assert_eq!(legacy.accepted, [PILOT]);
    assert_ne!(legacy.connection, retired_control);
    assert!(
        visible_sources(&pool, owner, id, legacy.connection, restore)
            .await
            .is_empty()
    );
    assert!(!hub.registry.has_capability(id, NATIVE));
    let mut legacy_report = report("legacy", None);
    legacy_report.go_declarations = None;
    legacy.commit(legacy_report).await;
    assert_report(&pool, &hub, id, &legacy, "legacy", &[]).await;

    // Имитируем уже переданный на применение отчёт вытесненного потока.
    Ingest::new(pool.clone())
        .with_registry(hub.registry.clone())
        .machine_report_commit(id, retired_link, report("retired", Some(catalog())))
        .await
        .unwrap();
    assert_report(&pool, &hub, id, &legacy, "legacy", &[]).await;
    assert!(
        visible_sources(&pool, owner, id, retired_control, restore)
            .await
            .is_empty()
    );

    let mut native_only = legacy.reconnect(&hub, &machine, &[PILOT, NATIVE]).await;
    assert_eq!(native_only.accepted, [PILOT]);
    native_only
        .commit(report("native-only", Some(catalog())))
        .await;
    assert_report(&pool, &hub, id, &native_only, "native-only", &[]).await;
}

#[tokio::test]
async fn native_field_variants_preserve_ordinary_reports_and_v1_source_pins() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let id = machine.machine_id;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let other = machines::add(&pool, owner, "synthetic-secondary")
        .await
        .unwrap();
    let other_peer = Peer::connect(&hub, &other, &[PILOT, V1, NATIVE]).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;

    let full = catalog();
    let mut replacement = full.clone();
    replacement.entries.pop();
    replacement.entries[0].native_revision = Uuid::from_u128(50).to_string();
    let mut unresolved = full.clone();
    unresolved.entries[0].usage_source = "missing-source".into();
    unresolved.entries[1].profile_name = ACCOUNTS[0].into();
    unresolved.entries[1].catalog_state = pb::GoCatalogState::Uncertain as i32;
    unresolved.entries[1].models.clear();
    let mut invalid = full.clone();
    invalid.entries.push(invalid.entries[0].clone());
    assert!(!valid_native_catalog(&invalid));

    for (marker, snapshot) in [
        ("full", Some(full.clone())),
        ("replacement", Some(replacement)),
        ("empty", Some(empty_native_catalog())),
        ("refilled", Some(full.clone())),
        ("omitted", None),
        ("unresolved", Some(unresolved)),
        ("invalid", Some(invalid)),
    ] {
        if marker != "invalid"
            && let Some(snapshot) = &snapshot
        {
            assert!(valid_native_catalog(snapshot), "{marker}: invalid fixture");
        }
        peer.commit(report(marker, snapshot)).await;
        assert_report(&pool, &hub, id, &peer, marker, &source_pins()).await;
    }

    let mut wrong_v1 = report("mismatched-v1", Some(full.clone()));
    let native = &full.entries[0];
    wrong_v1
        .go_declarations
        .as_mut()
        .unwrap()
        .launches
        .push(pb::GoLaunchDeclaration {
            harness: native.harness.clone(),
            account: native.usage_source.clone(),
            profile_id: native.native_profile_id.clone(),
            binding_revision: native.native_revision.clone(),
            catalog_state: native.catalog_state,
            models: vec![MODEL.into()],
            model_details: native.models.clone(),
        });
    let poll_accounts: Vec<String> = sqlx::query_scalar(
        "select account from go_usage_poll_state where owner_id=$1 and source_machine_id=$2 order by account"
    ).bind(owner).bind(id).fetch_all(&pool).await.unwrap();
    assert_eq!(poll_accounts, ACCOUNTS);
    for (read_owner, read_machine, read_control, read_restore) in [
        (Uuid::now_v7(), id, peer.connection, restore),
        (owner, other.machine_id, other_peer.connection, restore),
        (owner, id, other_peer.connection, restore),
        (owner, id, peer.connection, Uuid::now_v7()),
    ] {
        assert!(
            visible_sources(&pool, read_owner, read_machine, read_control, read_restore)
                .await
                .is_empty()
        );
    }
    peer.commit(wrong_v1).await;
    assert_report(&pool, &hub, id, &peer, "mismatched-v1", &[]).await;

    let authority: bool = sqlx::query_scalar(
        "select exists(select from go_explicit_approvals where owner_id=$1)
             or exists(select from go_account_permissions where owner_id=$1)
             or exists(select from quota_pair_lifecycle where owner_id=$1 and mode='named')
             or exists(select from go_usage_poll_state where owner_id=$1 and latest_attempt>0)
             or exists(select from go_usage_snapshots where owner_id=$1)",
    )
    .bind(owner)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !authority,
        "report intake created Go authority or ran a poll"
    );
}
