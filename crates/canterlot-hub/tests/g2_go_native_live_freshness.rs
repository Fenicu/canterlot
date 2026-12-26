#![allow(dead_code)]

//! Живой снимок нативного каталога Go в реестре хаба и разрешение кандидата.

use std::time::Duration;

use canterlot_hub::{
    config::HubTimers,
    go_declarations::{self, NativeCatalogCandidate},
    grpc::PROTOCOL_VERSION,
    machines::{self, NewMachine},
    testkit::{self, TestHub},
};
use canterlot_proto::{
    go_declarations::{
        CAPABILITY_GO_DECLARATIONS_V1 as V1, SCHEMA_VERSION as V1_SCHEMA, valid_declarations,
    },
    go_native_catalog::{
        CAPABILITY_GO_NATIVE_CATALOG_V1 as NATIVE, SCHEMA_VERSION, valid_native_catalog,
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

use canterlot_hub::{
    config::LimitsConfig,
    go_native_approval::{self as approval, ApprovalReceipt, Eligibility, Outcome, Scope},
    go_sources::{self, GoAccountEvidenceView, GoAccountStatus, GoPairLifecycleMode},
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest, PollState,
        PublishedSnapshot, RecordedPollReply, StartedPoll,
    },
    quota_identity::QuotaPair,
    quota_lifecycle::{self, PairSourceMode, SelectorFactsRequest},
    session_tools::go_selection::{self, AccountEligibility, BillingEvidence, EffectiveThresholds},
};
use chrono::{DateTime, TimeDelta, Utc};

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
        Self::open(
            hub,
            machine,
            offers,
            Uuid::now_v7().to_string(),
            Uuid::now_v7(),
        )
        .await
    }

    async fn open(
        hub: &TestHub,
        machine: &NewMachine,
        offers: &[&str],
        journal: String,
        connection: Uuid,
    ) -> Self {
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

    async fn reconnect_reusing_id(
        mut self,
        hub: &TestHub,
        machine: &NewMachine,
        offers: &[&str],
    ) -> Self {
        drop(self.tx);
        timeout(WAIT, async {
            while self.down.message().await.unwrap().is_some() {}
        })
        .await
        .expect("retired Control stream ended");
        assert_eq!(hub.registry.connection_id(machine.machine_id), None);
        Self::open(hub, machine, offers, self.journal, self.connection).await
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

async fn publish(hub: &TestHub, machine: &NewMachine, peer: &mut Peer, report: pb::MachineReport) {
    peer.commit(report).await;
    wait_synced(hub, machine.machine_id, peer.connection).await;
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

const MAIN: (&str, &str) = ("native-main", "usage-main");
const PI: (&str, &str) = ("native-pi", "usage-pi");
const PERCENTS: [u32; 3] = [5, 25, 55];

struct Fixture {
    pool: PgPool,
    hub: TestHub,
    machine: NewMachine,
    peer: Peer,
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (hub, machine) = start(&pool).await;
        let peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
        let mut fixture = Self {
            pool,
            hub,
            machine,
            peer,
        };
        fixture.report("ready", declarations(), catalog()).await;
        fixture
    }

    fn scope(&self) -> Scope {
        Scope {
            owner: self.hub.installation.owner_id,
            machine: self.machine.machine_id,
            control: self.peer.connection,
            restore: self.hub.installation.restore_generation,
        }
    }

    async fn report(
        &mut self,
        marker: &str,
        sources: pb::GoDeclarations,
        native: pb::GoNativeCatalog,
    ) {
        publish(
            &self.hub,
            &self.machine,
            &mut self.peer,
            report(marker, Some(sources), Some(native)),
        )
        .await;
    }

    async fn now(&self) -> DateTime<Utc> {
        sqlx::query_scalar("select statement_timestamp()")
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn approve(&self, profile: &str) -> ApprovalReceipt {
        let scope = self.scope();
        let preview = approval::preview(&self.pool, &self.hub.registry, scope, profile)
            .await
            .unwrap()
            .expect("ready fixture must admit an approval preview");
        let request = Uuid::now_v7();
        let outcome = approval::confirm(
            &self.pool,
            &self.hub.registry,
            scope.owner,
            &preview,
            request,
        )
        .await
        .unwrap();
        let Outcome::Applied(receipt) = outcome else {
            panic!("expected an applied approval for {profile}: {outcome:?}");
        };
        assert_eq!(receipt.request_id, request);
        receipt
    }

    async fn eligible(&self, profile: &str) -> Eligibility {
        approval::eligibility(&self.pool, &self.hub.registry, self.scope(), profile)
            .await
            .unwrap()
    }

    async fn eligible_with(&self, profile: &str, limits: &LimitsConfig) -> Eligibility {
        approval::eligibility_with_limits(
            &self.pool,
            &self.hub.registry,
            self.scope(),
            profile,
            limits,
        )
        .await
        .unwrap()
    }

    async fn begin_at(
        &self,
        account: &str,
        started: DateTime<Utc>,
        deadline: DateTime<Utc>,
    ) -> StartedPoll {
        let scope = self.scope();
        let mut tx = self.pool.begin().await.unwrap();
        go_usage::request_poll_in_tx(&mut tx, scope.owner, account, started)
            .await
            .unwrap();
        let request = PollStartRequest {
            owner_id: scope.owner,
            account: account.into(),
            connection: AuthenticatedConnection {
                machine_id: scope.machine,
                connection_id: scope.control,
            },
            restore_generation: scope.restore,
            reply_deadline: deadline,
        };
        let outcome = go_usage::start_poll_in_tx(&mut tx, &request, started)
            .await
            .unwrap();
        let PollStart::Started(poll) = outcome else {
            panic!("expected a direct attempt for {account}: {outcome:?}");
        };
        tx.commit().await.unwrap();
        poll
    }

    async fn record(
        &self,
        reply: &pb::GoUsagePollResult,
        received: DateTime<Utc>,
    ) -> RecordedPollReply {
        let scope = self.scope();
        let mut tx = self.pool.begin().await.unwrap();
        let outcome = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: scope.owner,
                connection: AuthenticatedConnection {
                    machine_id: scope.machine,
                    connection_id: scope.control,
                },
                restore_generation: scope.restore,
                hub_received_at: received,
                next_due_at: received,
            },
            reply,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        outcome
    }

    async fn reading_at(
        &self,
        account: &str,
        started: DateTime<Utc>,
        received: DateTime<Utc>,
    ) -> PublishedSnapshot {
        let poll = self
            .begin_at(account, started, received + TimeDelta::minutes(1))
            .await;
        let reply = success(&poll, received);
        let outcome = self.record(&reply, received).await;
        let RecordedPollReply::Published { snapshot, .. } = outcome else {
            panic!("direct reply for {account} must publish: {outcome:?}");
        };
        assert_eq!(snapshot.attempt, poll.request.attempt);
        *snapshot
    }

    async fn quota_counts(&self) -> (i64, i64, PollState) {
        let mut conn = self.pool.acquire().await.unwrap();
        let owner = self.scope().owner;
        let snapshots =
            sqlx::query_scalar("select count(*) from go_usage_snapshots where owner_id=$1")
                .bind(owner)
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        let approvals =
            sqlx::query_scalar("select count(*) from go_native_owner_approvals where owner_id=$1")
                .bind(owner)
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        let state = go_usage::load_poll_state_in_tx(&mut conn, owner, MAIN.1)
            .await
            .unwrap()
            .expect("main poll state");
        (snapshots, approvals, state)
    }
}

fn wire_window(percent: u32, reset: DateTime<Utc>) -> pb::GoUsagePollWindow {
    pb::GoUsagePollWindow {
        status: pb::GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn success(poll: &StartedPoll, fetched: DateTime<Utc>) -> pb::GoUsagePollResult {
    let wire = poll.to_wire();
    let [rolling, weekly, monthly] = [TimeDelta::hours(4), TimeDelta::days(6), TimeDelta::days(20)];
    pb::GoUsagePollResult {
        account: wire.account,
        profile_id: wire.profile_id,
        binding_revision: wire.binding_revision,
        attempt: wire.attempt,
        restore_generation: wire.restore_generation,
        connection_id: wire.connection_id,
        success: Some(pb::GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched.timestamp_millis()).unwrap(),
            rolling: Some(wire_window(PERCENTS[0], fetched + rolling)),
            weekly: Some(wire_window(PERCENTS[1], fetched + weekly)),
            monthly: Some(wire_window(PERCENTS[2], fetched + monthly)),
        }),
        failure: None,
    }
}

#[tokio::test]
async fn shorter_configured_ttl_applies_while_five_minute_cap_remains() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;

    let stale_receipt = f.now().await - TimeDelta::seconds(10);
    let stale_started = stale_receipt - TimeDelta::minutes(6);
    let stale = f.reading_at(MAIN.1, stale_started, stale_receipt).await;
    assert!(stale.attempt > receipt.attempt_floor);
    let capped = LimitsConfig {
        stale_after: Duration::from_secs(3600),
        ..LimitsConfig::default()
    };
    assert_eq!(
        f.eligible_with(MAIN.0, &capped).await,
        Eligibility::AwaitingFreshPoll(receipt.clone()),
        "six-minute-old observation stays stale even with a longer configured TTL"
    );

    let received = f.now().await;
    let started = received - TimeDelta::seconds(2);
    let recent = f.reading_at(MAIN.1, started, received).await;
    assert!(recent.attempt > stale.attempt);
    let before = f.quota_counts().await;
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::Fresh(receipt.clone())
    );
    assert_eq!(
        f.eligible_with(MAIN.0, &capped).await,
        Eligibility::Fresh(receipt.clone()),
        "configured TTL longer than five minutes is capped, not rejected below the cap"
    );
    let short = LimitsConfig {
        stale_after: Duration::from_secs(1),
        ..LimitsConfig::default()
    };
    assert_eq!(
        f.eligible_with(MAIN.0, &short).await,
        Eligibility::AwaitingFreshPoll(receipt.clone())
    );
    let longer = LimitsConfig {
        stale_after: Duration::from_secs(15),
        ..LimitsConfig::default()
    };
    assert_eq!(
        f.eligible_with(MAIN.0, &longer).await,
        Eligibility::Fresh(receipt.clone())
    );
    assert_eq!(
        f.quota_counts().await,
        before,
        "eligibility reads leave poll state, snapshots and approvals unchanged"
    );
}

#[tokio::test]
async fn future_hub_start_and_receipt_are_rejected_against_db_clock() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let main = f.approve(MAIN.0).await;
    let pi = f.approve(PI.0).await;
    let now = f.now().await;
    let main_reading = f.reading_at(MAIN.1, now - TimeDelta::seconds(2), now).await;
    let pi_reading = f.reading_at(PI.1, now - TimeDelta::seconds(2), now).await;
    assert!(main_reading.attempt > main.attempt_floor);
    assert!(pi_reading.attempt > pi.attempt_floor);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(main.clone()));
    assert_eq!(f.eligible(PI.0).await, Eligibility::Fresh(pi.clone()));

    let future_start = f.now().await + TimeDelta::seconds(10);
    let future_received = future_start + TimeDelta::seconds(1);
    let main_future = f.reading_at(MAIN.1, future_start, future_received).await;
    assert!(main_future.attempt > main_reading.attempt);
    assert!(main_future.hub_started_at > f.now().await);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main.clone())
    );

    let received = f.now().await;
    let future_receipt = received + TimeDelta::seconds(10);
    let pi_future = f.reading_at(PI.1, received, future_receipt).await;
    assert!(pi_future.attempt > pi_reading.attempt);
    assert!(pi_future.hub_received_at > f.now().await);
    assert_eq!(
        f.eligible(PI.0).await,
        Eligibility::AwaitingFreshPoll(pi.clone())
    );
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main)
    );
}

#[tokio::test]
async fn trial_measurement_is_never_named_or_spendable_and_does_not_transfer_to_new_approval() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;
    let now = f.now().await;
    let snapshot = f.reading_at(MAIN.1, now - TimeDelta::seconds(2), now).await;
    assert!(snapshot.attempt > receipt.attempt_floor);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::Fresh(receipt.clone())
    );

    let inventory = go_sources::inventory(
        &f.pool,
        f.scope().owner,
        f.now().await,
        &LimitsConfig::default(),
    )
    .await
    .unwrap();
    let account = inventory
        .accounts
        .iter()
        .find(|account| account.account == MAIN.1)
        .expect("legacy trial account in inventory");
    assert_eq!(account.lifecycle.mode, GoPairLifecycleMode::Legacy);
    assert_eq!(account.evidence, GoAccountEvidenceView::Trial);
    assert_ne!(account.status, GoAccountStatus::Ready);
    assert!(
        account
            .blockers
            .iter()
            .any(|blocker| blocker.code == "pair_not_named"),
        "trial evidence keeps the legacy pair_not_named blocker"
    );
    let lifecycle: i64 = sqlx::query_scalar(
        "select count(*) from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(f.scope().owner)
    .bind(MAIN.1)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(lifecycle, 0);

    let pair = QuotaPair::new("opencode", MAIN.1).unwrap();
    let mut tx = canterlot_hub::db::begin(&f.pool).await.unwrap();
    let facts = quota_lifecycle::load_selector_account_facts_in_tx(
        &mut tx,
        &SelectorFactsRequest {
            owner_id: f.scope().owner,
            machine_id: f.scope().machine,
            harness: "opencode",
            account: MAIN.1,
            pair: &pair,
            billing: BillingEvidence::Free,
            thresholds: EffectiveThresholds {
                five_hour: 100.0,
                weekly: 100.0,
                monthly: 100.0,
            },
            expected_minutes: 60,
            stale_after: Duration::from_secs(300),
            turn_cost: go_selection::TurnCost::default(),
            now: f.now().await,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(facts.source_mode, PairSourceMode::Legacy);
    assert_eq!(facts.eligibility, AccountEligibility::Unavailable);
    assert_eq!(facts.eligibility_reason, Some("legacy_pair"));

    let renewed = f.approve(MAIN.0).await;
    assert_ne!(renewed.request_id, receipt.request_id);
    assert_eq!(renewed.attempt_floor, snapshot.attempt);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(renewed.clone()),
        "an earlier trial reading cannot transfer into a new approval"
    );
    let next_now = f.now().await;
    let next = f.reading_at(MAIN.1, next_now, next_now).await;
    assert!(next.attempt > renewed.attempt_floor);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(renewed));
}

#[path = "g2_go_native_live/native_proof.rs"]
mod native_proof;
