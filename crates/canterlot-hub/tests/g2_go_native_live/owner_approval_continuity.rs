use super::*;
use canterlot_hub::{
    go_native_approval::{self as approval, ApprovalReceipt, Eligibility, Outcome, Preview, Scope},
    go_usage::{self, AuthenticatedConnection, PollReplyTrust, PollStart, PollStartRequest},
};
use chrono::{DateTime, TimeDelta, Utc};
use sqlx::postgres::PgPoolOptions;

const OFFERS: &[&str] = &[PILOT, V1, NATIVE];
const PROFILES: [&str; 2] = ["native-main", "native-pi"];
const ACCOUNTS: [&str; 2] = ["usage-main", "usage-pi"];

struct Fixture {
    pool: PgPool,
    hub: TestHub,
    machine: NewMachine,
    peer: Peer,
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (hub, machine) = start(&pool).await;
        let peer = Peer::connect(&hub, &machine, OFFERS).await;
        let mut fixture = Self {
            pool,
            hub,
            machine,
            peer,
        };
        fixture.catalog("ready", Some(catalog())).await;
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

    async fn catalog(&mut self, marker: &str, native: Option<pb::GoNativeCatalog>) {
        self.evidence(marker, declarations(), native).await;
    }

    async fn evidence(
        &mut self,
        marker: &str,
        v1: pb::GoDeclarations,
        native: Option<pb::GoNativeCatalog>,
    ) {
        publish(
            &self.hub,
            &self.machine,
            &mut self.peer,
            report(marker, Some(v1), native.clone()),
        )
        .await;
        let scope = self.scope();
        assert_eq!(
            load(
                &self.pool,
                &self.hub,
                scope.owner,
                scope.machine,
                scope.control,
                scope.restore
            )
            .await,
            native,
            "{marker}: report replaces the live catalog"
        );
    }

    async fn preview(&self, profile: &str) -> Preview {
        approval::preview(&self.pool, &self.hub.registry, self.scope(), profile)
            .await
            .unwrap()
            .expect("live Ready pair admits a preview")
    }

    async fn confirm(&self, preview: &Preview, request: Uuid) -> Outcome {
        approval::confirm(
            &self.pool,
            &self.hub.registry,
            self.scope().owner,
            preview,
            request,
        )
        .await
        .unwrap()
    }

    async fn approve(&self, profile: &str) -> (Preview, ApprovalReceipt) {
        let preview = self.preview(profile).await;
        let outcome = self.confirm(&preview, Uuid::now_v7()).await;
        let Outcome::Applied(receipt) = outcome else {
            panic!("current preview must apply: {outcome:?}");
        };
        (preview, receipt)
    }

    async fn eligibility(&self, scope: Scope) -> [Eligibility; 2] {
        let check = |profile| approval::eligibility(&self.pool, &self.hub.registry, scope, profile);
        [
            check(PROFILES[0]).await.unwrap(),
            check(PROFILES[1]).await.unwrap(),
        ]
    }

    async fn decisions(&self) -> Vec<(Uuid, String, i64, String)> {
        decisions(&self.pool, self.scope()).await
    }

    async fn quota(&self) -> [Option<go_usage::PublishedSnapshot>; 2] {
        let mut conn = self.pool.acquire().await.unwrap();
        let owner = self.scope().owner;
        [
            go_usage::load_latest_snapshot_in_tx(&mut conn, owner, ACCOUNTS[0])
                .await
                .unwrap(),
            go_usage::load_latest_snapshot_in_tx(&mut conn, owner, ACCOUNTS[1])
                .await
                .unwrap(),
        ]
    }
}

async fn decisions(pool: &PgPool, scope: Scope) -> Vec<(Uuid, String, i64, String)> {
    sqlx::query_as(
        "select request_id, profile_name, attempt_floor, state
           from go_native_owner_approvals
          where owner_id=$1 and machine_id=$2 order by request_id",
    )
    .bind(scope.owner)
    .bind(scope.machine)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn retire(peer: Peer, hub: &TestHub, machine: &NewMachine) -> String {
    let Peer {
        tx,
        mut down,
        journal,
        ..
    } = peer;
    drop(tx);
    timeout(WAIT, async {
        while down.message().await.unwrap().is_some() {}
    })
    .await
    .expect("Control reached EOF");
    assert_eq!(hub.registry.connection_id(machine.machine_id), None);
    journal
}

async fn open_with_connection(
    hub: &TestHub,
    machine: &NewMachine,
    journal: String,
    connection: Uuid,
) -> Peer {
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
                optional_capabilities: OFFERS.iter().map(|cap| (*cap).into()).collect(),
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
        let reply = down.message().await.unwrap().unwrap().msg;
        let Some(pb::control_down::Msg::HelloReply(pb::HelloReply {
            result: Some(pb::hello_reply::Result::Accepted(hello)),
        })) = reply
        else {
            panic!("reused Control UUID was not admitted: {reply:?}");
        };
        Peer {
            connection,
            journal,
            accepted: hello.capabilities,
            tx,
            down,
        }
    })
    .await
    .expect("reused Control hello receipt")
}

async fn wait_blocked(pool: &PgPool, waiter: i32, holder: i32) {
    timeout(WAIT, async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "select exists(select 1 from pg_stat_activity
                  where pid=$1 and wait_event_type='Lock' and $2=any(pg_blocking_pids(pid)))",
            )
            .bind(waiter)
            .bind(holder)
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("confirm backend reached the held poll-pair lock");
}

async fn confirm_after_poll_lock(pool: PgPool, disconnect: bool) {
    let fixture = Fixture::new(pool).await;
    let (main_preview, main) = fixture.approve(PROFILES[0]).await;
    let (_, pi) = fixture.approve(PROFILES[1]).await;
    let pending = fixture.preview(PROFILES[0]).await;
    let scope = fixture.scope();
    let before = fixture.decisions().await;
    let Fixture {
        pool,
        hub,
        machine,
        peer,
    } = fixture;

    let confirm_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let waiter = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&confirm_pool)
        .await
        .unwrap();
    let mut lock = pool.begin().await.unwrap();
    let holder = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    go_usage::lock_poll_pair_in_tx(&mut lock, scope.owner, ACCOUNTS[0])
        .await
        .unwrap();
    let request = Uuid::now_v7();
    let (result, peer) = tokio::join!(
        timeout(
            WAIT * 3,
            approval::confirm(&confirm_pool, &hub.registry, scope.owner, &pending, request)
        ),
        async {
            wait_blocked(&pool, waiter, holder).await;
            let peer = if disconnect {
                retire(peer, &hub, &machine).await;
                None
            } else {
                assert_eq!(
                    hub.registry.connection_id(scope.machine),
                    Some(scope.control)
                );
                Some(peer)
            };
            lock.rollback().await.unwrap();
            peer
        }
    );
    let result = result
        .expect("confirmation completed after lock release")
        .unwrap();
    let after = decisions(&pool, scope).await;
    let replay = approval::confirm(
        &pool,
        &hub.registry,
        scope.owner,
        &main_preview,
        main.request_id,
    )
    .await
    .unwrap();
    assert_eq!(
        replay,
        Outcome::Replay(main),
        "exact replay returns the original receipt"
    );
    if let Some(peer) = peer {
        let fixture = Fixture {
            pool,
            hub,
            machine,
            peer,
        };
        let Outcome::Applied(receipt) = result else {
            panic!("healthy lock waiter must apply: {result:?}");
        };
        assert_eq!(receipt.request_id, request);
        assert_eq!(
            fixture.eligibility(scope).await,
            [
                Eligibility::AwaitingFreshPoll(receipt),
                Eligibility::AwaitingFreshPoll(pi)
            ]
        );
    } else {
        assert_eq!(
            (result, after),
            (Outcome::Rejected, before),
            "retired Control must neither add a decision nor revoke the active pair or its sibling"
        );
    }
}

#[tokio::test]
async fn poll_lock_wait_with_live_control_applies() {
    let pool = testkit::db().await;
    confirm_after_poll_lock(pool, false).await;
}

#[tokio::test]
async fn poll_lock_wait_rejects_confirmation_after_control_eof() {
    let pool = testkit::db().await;
    confirm_after_poll_lock(pool, true).await;
}

#[tokio::test]
async fn reused_control_uuid_rejects_unused_preview_and_keeps_replay_inert() {
    let pool = testkit::db().await;
    let mut fixture = Fixture::new(pool).await;
    let (confirmed, main) = fixture.approve(PROFILES[0]).await;
    let held = fixture.preview(PROFILES[1]).await;
    let old = fixture.scope();
    let before = fixture.decisions().await;
    let journal = retire(fixture.peer, &fixture.hub, &fixture.machine).await;
    fixture.peer = open_with_connection(&fixture.hub, &fixture.machine, journal, old.control).await;
    assert_eq!(fixture.scope(), old);
    fixture
        .catalog("identical-reused-uuid", Some(catalog()))
        .await;
    let _current = fixture.preview(PROFILES[1]).await;
    assert_eq!(
        fixture.confirm(&confirmed, main.request_id).await,
        Outcome::Replay(main)
    );
    assert_eq!(fixture.decisions().await, before, "exact replay is inert");
    let result = fixture.confirm(&held, Uuid::now_v7()).await;
    assert_eq!(
        (result, fixture.decisions().await),
        (Outcome::Rejected, before),
        "a prior incarnation's unused preview is invalid even with identical evidence and UUID"
    );
}

async fn poll_reading(fixture: &Fixture, account: &str) -> u64 {
    let scope = fixture.scope();
    let mut tx = fixture.pool.begin().await.unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let started = now - TimeDelta::seconds(2);
    let connection = AuthenticatedConnection {
        machine_id: scope.machine,
        connection_id: scope.control,
    };
    let request = PollStartRequest {
        owner_id: scope.owner,
        account: account.into(),
        connection,
        restore_generation: scope.restore,
        reply_deadline: now + TimeDelta::minutes(1),
    };
    go_usage::request_poll_in_tx(&mut tx, scope.owner, account, started)
        .await
        .unwrap();
    let PollStart::Started(poll) = go_usage::start_poll_in_tx(&mut tx, &request, started)
        .await
        .unwrap()
    else {
        panic!("historical reading fixture needs a started attempt");
    };
    let wire = poll.to_wire();
    let window = |percent, reset: DateTime<Utc>| pb::GoUsagePollWindow {
        status: pb::GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let reply = pb::GoUsagePollResult {
        account: wire.account,
        profile_id: wire.profile_id,
        binding_revision: wire.binding_revision,
        attempt: wire.attempt,
        restore_generation: wire.restore_generation,
        connection_id: wire.connection_id,
        success: Some(pb::GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(started.timestamp_millis()).unwrap(),
            rolling: Some(window(20, started + TimeDelta::hours(4))),
            weekly: Some(window(30, started + TimeDelta::days(6))),
            monthly: Some(window(40, started + TimeDelta::days(20))),
        }),
        failure: None,
    };
    let trust = PollReplyTrust {
        owner_id: scope.owner,
        connection,
        restore_generation: scope.restore,
        hub_received_at: now,
        next_due_at: now,
    };
    assert!(matches!(
        go_usage::record_reply_in_tx(&mut tx, trust, &reply)
            .await
            .unwrap(),
        go_usage::RecordedPollReply::Published { .. }
    ));
    tx.commit().await.unwrap();
    reply.attempt
}

async fn approve_with_history(fixture: &Fixture) -> [(Preview, ApprovalReceipt); 2] {
    let first = poll_reading(fixture, ACCOUNTS[0]).await;
    let second = poll_reading(fixture, ACCOUNTS[1]).await;
    let main = fixture.approve(PROFILES[0]).await;
    let pi = fixture.approve(PROFILES[1]).await;
    assert_eq!([main.1.attempt_floor, pi.1.attempt_floor], [first, second]);
    assert!(first > 0 && second > 0);
    [main, pi]
}

async fn continuity(pool: PgPool, restart: bool) {
    let mut fixture = Fixture::new(pool).await;
    let [(confirmed, main), (_, pi)] = approve_with_history(&fixture).await;
    let held = fixture.preview(PROFILES[1]).await;
    let quota = fixture.quota().await;
    let before = fixture.decisions().await;
    let old = fixture.scope();
    let journal = retire(fixture.peer, &fixture.hub, &fixture.machine).await;
    if restart {
        fixture.hub.shutdown.send(()).unwrap();
        timeout(WAIT, fixture.hub.join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        fixture.hub = testkit::spawn_test_hub(fixture.pool.clone(), HubTimers::default()).await;
    }
    fixture.peer = Peer::open(&fixture.hub, &fixture.machine, OFFERS, journal).await;
    let current = fixture.scope();
    assert_ne!(old.control, current.control);
    assert_eq!(old.restore, current.restore);
    wait_synced(&fixture.hub, current.machine, current.control).await;
    assert_eq!(
        fixture.eligibility(current).await,
        [Eligibility::Unapproved, Eligibility::Unapproved]
    );
    assert_eq!(
        fixture.decisions().await,
        before,
        "absence of current evidence only suspends"
    );
    fixture.catalog("identical-ready", Some(catalog())).await;
    assert_eq!(
        fixture.eligibility(old).await,
        [Eligibility::Unapproved, Eligibility::Unapproved]
    );
    assert_eq!(
        fixture.confirm(&held, Uuid::now_v7()).await,
        Outcome::Rejected
    );
    assert_eq!(
        fixture.confirm(&confirmed, main.request_id).await,
        Outcome::Replay(main.clone())
    );
    assert_eq!(fixture.decisions().await, before);
    assert_eq!(
        fixture.quota().await,
        quota,
        "reconnection does not renew either quota snapshot"
    );
    assert_eq!(
        fixture.eligibility(current).await,
        [
            Eligibility::AwaitingFreshPoll(main),
            Eligibility::AwaitingFreshPoll(pi)
        ],
        "identical current Ready evidence resumes the original consents and floors"
    );
}

#[tokio::test]
async fn unchanged_live_pair_resumes_after_control_reconnect() {
    let pool = testkit::db().await;
    continuity(pool, false).await;
}

#[tokio::test]
async fn unchanged_live_pair_resumes_after_hub_restart() {
    let pool = testkit::db().await;
    continuity(pool, true).await;
}

fn with_main_state(state: pb::GoCatalogState) -> pb::GoNativeCatalog {
    let mut native = catalog();
    native.entries[0].catalog_state = state as i32;
    native.entries[0].models.clear();
    native
}

async fn suspend_then_resume(pool: PgPool, pending: Option<pb::GoNativeCatalog>) {
    let mut fixture = Fixture::new(pool).await;
    let [(_, main), (_, pi)] = approve_with_history(&fixture).await;
    let decisions = fixture.decisions().await;
    let quota = fixture.quota().await;
    let sibling = if pending.is_some() {
        Eligibility::AwaitingFreshPoll(pi.clone())
    } else {
        Eligibility::Unapproved
    };
    fixture.catalog("pending", pending).await;
    assert_eq!(
        fixture.eligibility(fixture.scope()).await,
        [Eligibility::Unapproved, sibling]
    );
    let suspended = fixture.decisions().await;
    fixture.catalog("same-pins-ready", Some(catalog())).await;
    assert_eq!(
        fixture.quota().await,
        quota,
        "probing does not renew either quota snapshot"
    );
    assert_eq!(
        (
            suspended,
            fixture.decisions().await,
            fixture.eligibility(fixture.scope()).await
        ),
        (
            decisions.clone(),
            decisions,
            [
                Eligibility::AwaitingFreshPoll(main),
                Eligibility::AwaitingFreshPoll(pi)
            ]
        ),
        "pending evidence suspends matching consent, then identical Ready resumes it"
    );
}

#[tokio::test]
async fn absent_native_field_with_unchanged_v1_suspends_then_resumes() {
    let pool = testkit::db().await;
    suspend_then_resume(pool, None).await;
}

#[tokio::test]
async fn matching_uncertain_native_row_suspends_then_resumes() {
    let pool = testkit::db().await;
    suspend_then_resume(pool, Some(with_main_state(pb::GoCatalogState::Uncertain))).await;
}

#[tokio::test]
async fn authoritative_replacement_and_invalidation_do_not_inherit_consent() {
    let pool = testkit::db().await;
    let mut fixture = Fixture::new(pool).await;
    let (_, pi) = fixture.approve(PROFILES[1]).await;
    let mut omitted = catalog();
    omitted.entries.remove(0);
    let mut rotated_usage = declarations();
    rotated_usage.sources[0].binding_revision = Uuid::from_u128(25).to_string();
    for (marker, v1, replacement) in [
        ("removed-main", declarations(), omitted),
        (
            "stale-main",
            declarations(),
            with_main_state(pb::GoCatalogState::Stale),
        ),
        (
            "missing-main",
            declarations(),
            with_main_state(pb::GoCatalogState::Missing),
        ),
        ("rotated-native-main", declarations(), rotated_native()),
        ("rotated-usage-main", rotated_usage, catalog()),
    ] {
        let (old, main) = fixture.approve(PROFILES[0]).await;
        fixture.evidence(marker, v1, Some(replacement)).await;
        assert_eq!(
            fixture.eligibility(fixture.scope()).await,
            [
                Eligibility::Unapproved,
                Eligibility::AwaitingFreshPoll(pi.clone())
            ],
            "{marker}: only main is invalidated"
        );
        fixture.catalog("original-ready", Some(catalog())).await;
        assert_eq!(
            fixture.confirm(&old, Uuid::now_v7()).await,
            Outcome::Rejected,
            "{marker}"
        );
        assert_eq!(
            fixture.confirm(&old, main.request_id).await,
            Outcome::Replay(main),
            "{marker}: historical replay remains available"
        );
        assert_eq!(
            fixture.eligibility(fixture.scope()).await,
            [
                Eligibility::Unapproved,
                Eligibility::AwaitingFreshPoll(pi.clone())
            ],
            "{marker}: returning pins and replay must leave main unapproved"
        );
    }

    fixture.approve(PROFILES[0]).await;
    assert!(
        approval::disable(
            &fixture.pool,
            &fixture.hub.registry,
            fixture.scope(),
            PROFILES[0]
        )
        .await
        .unwrap()
    );
    fixture
        .catalog("ready-after-disable", Some(catalog()))
        .await;
    assert_eq!(
        fixture.eligibility(fixture.scope()).await,
        [Eligibility::Unapproved, Eligibility::AwaitingFreshPoll(pi)]
    );

    fixture.approve(PROFILES[0]).await;
    fixture
        .catalog("explicit-empty", Some(empty_native_catalog()))
        .await;
    fixture.catalog("ready-after-empty", Some(catalog())).await;
    assert_eq!(
        fixture.eligibility(fixture.scope()).await,
        [Eligibility::Unapproved, Eligibility::Unapproved]
    );
}
