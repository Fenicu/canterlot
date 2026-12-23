use super::*;
use canterlot_hub::{
    go_native_approval::{self as approval, ApprovalReceipt, Eligibility, Outcome, Scope},
    go_usage::{
        self, AuthenticatedConnection, IgnoreReason, PollFailure, PollReplyTrust, PollStart,
        PollStartRequest, PollState, PublishedSnapshot, RecordedPollReply, StartedPoll,
        WindowStatus,
    },
};
use chrono::{DateTime, TimeDelta, Utc};

const OFFERS: &[&str] = &[PILOT, V1, NATIVE];
const MAIN: (&str, &str) = ("native-main", "usage-main");
const PI: (&str, &str) = ("native-pi", "usage-pi");
const PERCENTS: [u32; 3] = [0, 27, 63];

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
        self.eligible_in(self.scope(), profile).await
    }

    async fn eligible_in(&self, scope: Scope, profile: &str) -> Eligibility {
        approval::eligibility(&self.pool, &self.hub.registry, scope, profile)
            .await
            .unwrap()
    }

    async fn quota(&self, account: &str) -> (PollState, Option<PublishedSnapshot>) {
        let mut conn = self.pool.acquire().await.unwrap();
        let owner = self.scope().owner;
        let state = go_usage::load_poll_state_in_tx(&mut conn, owner, account)
            .await
            .unwrap()
            .expect("live report installed the designated source");
        let latest = go_usage::load_latest_snapshot_in_tx(&mut conn, owner, account)
            .await
            .unwrap();
        (state, latest)
    }

    async fn reading_counts(&self) -> (i64, i64) {
        sqlx::query_as(
            "select (select count(*) from go_usage_snapshots where owner_id=$1),
                    (select count(*) from go_native_owner_approvals where owner_id=$1)",
        )
        .bind(self.scope().owner)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn begin(&self, account: &str) -> StartedPoll {
        let now = self.now().await;
        self.begin_at(account, now, now + TimeDelta::minutes(1))
            .await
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

    async fn published(
        &self,
        poll: &StartedPoll,
        reply: &pb::GoUsagePollResult,
        received: DateTime<Utc>,
    ) -> PublishedSnapshot {
        let outcome = self.record(reply, received).await;
        let RecordedPollReply::Published { snapshot, .. } = outcome else {
            panic!(
                "direct reply for {} must publish: {outcome:?}",
                reply.account
            );
        };
        assert_eq!(snapshot.attempt, poll.request.attempt);
        assert_eq!(snapshot.machine_id, self.scope().machine);
        assert_eq!(snapshot.connection_id, self.scope().control);
        assert_eq!(snapshot.restore_generation, self.scope().restore);
        assert_eq!(snapshot.profile_id, poll.request.profile_id);
        assert_eq!(snapshot.binding_revision, poll.request.binding_revision);
        assert_eq!(snapshot.hub_started_at, poll.hub_started_at);
        assert_eq!(snapshot.hub_received_at, received);
        let (state, latest) = self.quota(&reply.account).await;
        assert_eq!(latest.as_ref(), Some(snapshot.as_ref()));
        assert_eq!(state.last_success_attempt, Some(snapshot.attempt));
        assert_eq!(state.last_success_received_at, Some(received));
        assert_eq!(state.latest_attempt, snapshot.attempt);
        assert!(state.outstanding.is_none() && state.last_failure.is_none());
        *snapshot
    }

    async fn reading(&self, account: &str) -> PublishedSnapshot {
        let poll = self.begin(account).await;
        let received = self.now().await;
        self.published(&poll, &success(&poll, received), received)
            .await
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

fn windows(snapshot: &PublishedSnapshot) -> [&go_usage::WindowSnapshot; 3] {
    [&snapshot.rolling, &snapshot.weekly, &snapshot.monthly]
}

// Проверяем условия из current_go_snapshot_in_tx поверх настоящих записей опроса.
// Попытка должна быть строго новее границы из docs/design/go-owner-approval.md.
#[tokio::test]
async fn poll_floor_excludes_history_and_an_in_flight_success_but_admits_the_next_exact_reading() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let old = f.reading(MAIN.1).await;
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
    let flight = f.begin(MAIN.1).await;
    let main = f.approve(MAIN.0).await;
    let pi = f.approve(PI.0).await;
    assert_eq!(main.attempt_floor, flight.request.attempt);
    assert!(old.attempt < main.attempt_floor);
    assert_eq!(f.quota(MAIN.1).await.1, Some(old));
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main.clone())
    );

    let received = f.now().await;
    let at_floor = f
        .published(&flight, &success(&flight, received), received)
        .await;
    assert_eq!(at_floor.attempt, main.attempt_floor);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main.clone())
    );
    assert_eq!(
        f.eligible(PI.0).await,
        Eligibility::AwaitingFreshPoll(pi.clone())
    );

    let main_snapshot = f.reading(MAIN.1).await;
    assert!(main_snapshot.attempt > main.attempt_floor);
    let pi_snapshot = f.reading(PI.1).await;
    assert!(pi_snapshot.attempt > pi.attempt_floor);
    assert_ne!(main_snapshot.profile_id, pi_snapshot.profile_id);
    for ((window, percent), delta) in windows(&main_snapshot).into_iter().zip(PERCENTS).zip([
        TimeDelta::hours(4),
        TimeDelta::days(6),
        TimeDelta::days(20),
    ]) {
        assert_eq!(window.status, WindowStatus::Ok);
        assert_eq!(u32::from(window.percent), percent);
        assert_eq!(window.resets_at, main_snapshot.hub_received_at + delta);
    }

    let before = [f.quota(MAIN.1).await, f.quota(PI.1).await];
    let counts = f.reading_counts().await;
    assert_eq!(counts, (4, 2));
    for wrong_scope in [
        Scope {
            owner: Uuid::now_v7(),
            ..f.scope()
        },
        Scope {
            restore: Uuid::now_v7(),
            ..f.scope()
        },
    ] {
        assert_eq!(
            f.eligible_in(wrong_scope, MAIN.0).await,
            Eligibility::Unapproved
        );
    }
    let both = [f.eligible(MAIN.0).await, f.eligible(PI.0).await];
    assert_eq!(both, [f.eligible(MAIN.0).await, f.eligible(PI.0).await]);
    assert_eq!(before, [f.quota(MAIN.1).await, f.quota(PI.1).await]);
    assert_eq!(counts, f.reading_counts().await);
    assert_eq!(both, [Eligibility::Fresh(main), Eligibility::Fresh(pi)]);
}

#[tokio::test]
async fn reapproval_aba_disable_and_source_replacement_require_new_attempts_only_for_main() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let mut main = f.approve(MAIN.0).await;
    let pi = f.approve(PI.0).await;
    let mut latest = f.reading(MAIN.1).await;
    f.reading(PI.1).await;
    let sibling = f.quota(PI.1).await;
    let mut observed = vec![("before reapproval", f.eligible(MAIN.0).await)];
    let mut expected = vec![("before reapproval", Eligibility::Fresh(main.clone()))];

    for change in ["reapproval", "native ABA", "disable", "source replacement"] {
        let flight = f.begin(MAIN.1).await;
        let source = f.quota(MAIN.1).await.0.source.unwrap();
        match change {
            "native ABA" => {
                f.report("native-b", declarations(), rotated_native()).await;
                assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
                f.report("native-a", declarations(), catalog()).await;
            }
            "disable" => assert!(
                approval::disable(&f.pool, &f.hub.registry, f.scope(), MAIN.0)
                    .await
                    .unwrap()
            ),
            "source replacement" => {
                let mut sources = declarations();
                sources.sources[0].binding_revision = Uuid::from_u128(25).to_string();
                f.report("source-b", sources, catalog()).await;
            }
            _ => {}
        }
        let current_source = f.quota(MAIN.1).await.0.source.unwrap();
        if change != "reapproval" {
            assert_eq!(
                f.eligible(MAIN.0).await,
                Eligibility::Unapproved,
                "{change}"
            );
        }
        assert_eq!(source != current_source, change == "source replacement");
        let renewed = f.approve(MAIN.0).await;
        assert_ne!(main.request_id, renewed.request_id);
        assert!(renewed.attempt_floor > main.attempt_floor);
        assert_eq!(renewed.attempt_floor, flight.request.attempt);
        assert_eq!(f.quota(MAIN.1).await.1.as_ref(), Some(&latest), "{change}");
        assert_eq!(
            f.eligible(MAIN.0).await,
            Eligibility::AwaitingFreshPoll(renewed.clone()),
            "{change}: the previous completed sample cannot qualify"
        );
        let received = f.now().await;
        let reply = success(&flight, received);
        if change == "source replacement" {
            assert_eq!(
                f.record(&reply, received).await,
                RecordedPollReply::Ignored(IgnoreReason::AlreadySettled)
            );
            let (state, snapshot) = f.quota(MAIN.1).await;
            assert_eq!(snapshot.as_ref(), Some(&latest));
            let failure = state.last_failure.unwrap();
            assert_eq!(failure.attempt, flight.request.attempt);
            assert_eq!(failure.code, "source_changed");
        } else {
            assert_eq!(
                f.published(&flight, &reply, received).await.attempt,
                renewed.attempt_floor
            );
        }

        assert_eq!(
            f.eligible(MAIN.0).await,
            Eligibility::AwaitingFreshPoll(renewed.clone()),
            "{change}: a reply at the new floor cannot qualify"
        );
        latest = f.reading(MAIN.1).await;
        assert!(latest.attempt > renewed.attempt_floor, "{change}");
        assert_eq!(latest.binding_revision, current_source.binding_revision);
        observed.extend([
            (change, f.eligible(MAIN.0).await),
            (change, f.eligible(PI.0).await),
        ]);
        expected.extend([
            (change, Eligibility::Fresh(renewed.clone())),
            (change, Eligibility::Fresh(pi.clone())),
        ]);
        assert_eq!(f.quota(PI.1).await, sibling, "{change}");
        main = renewed;
    }

    assert_eq!(observed, expected);
}

#[tokio::test]
async fn settled_failures_supersede_success_and_replayed_replies_do_not_restore_it() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;
    let good = f.begin(MAIN.1).await;
    let received = f.now().await;
    let reply = success(&good, received);
    let snapshot = f.published(&good, &reply, received).await;
    assert!(snapshot.attempt > receipt.attempt_floor);
    let fresh = f.eligible(MAIN.0).await;

    let persisted = f.quota(MAIN.1).await;
    assert_eq!(
        f.record(&reply, f.now().await).await,
        RecordedPollReply::Ignored(IgnoreReason::AlreadySettled)
    );
    assert_eq!(f.quota(MAIN.1).await, persisted);
    let duplicate = f.eligible(MAIN.0).await;

    for (case, expected, code) in [
        (
            "wire failure",
            PollFailure::Wire {
                code: pb::GoUsagePollFailureCode::Network,
                retry_after_seconds: None,
            },
            "wire_network",
        ),
        ("empty reply", PollFailure::InvalidResult, "invalid_result"),
        (
            "missing window",
            PollFailure::InvalidResult,
            "invalid_result",
        ),
        (
            "reply past deadline",
            PollFailure::ReplyTimeout,
            "reply_timeout",
        ),
    ] {
        let poll = if expected == PollFailure::ReplyTimeout {
            let now = f.now().await;
            f.begin_at(MAIN.1, now, now + TimeDelta::microseconds(1))
                .await
        } else {
            f.begin(MAIN.1).await
        };
        let outstanding = f.quota(MAIN.1).await;
        let received = f.now().await;
        let received = if expected == PollFailure::ReplyTimeout {
            received.max(poll.reply_deadline + TimeDelta::microseconds(1))
        } else {
            received
        };
        assert_eq!(
            f.record(&reply, received).await,
            RecordedPollReply::Ignored(IgnoreReason::OldAttempt),
            "{case}"
        );
        assert_eq!(f.quota(MAIN.1).await, outstanding, "{case}");
        let mut damaged = success(&poll, received);
        match case {
            "wire failure" => {
                damaged.success = None;
                damaged.failure = Some(pb::GoUsagePollFailure {
                    code: pb::GoUsagePollFailureCode::Network as i32,
                    retry_after_seconds: None,
                });
            }
            "empty reply" => damaged.success = None,
            "missing window" => damaged.success.as_mut().unwrap().weekly = None,
            _ => {}
        }
        assert_eq!(
            f.record(&damaged, received).await,
            RecordedPollReply::Failed {
                attempt: poll.request.attempt,
                failure: expected,
                next_due_at: received,
            },
            "{case}"
        );
        let settled = f.quota(MAIN.1).await;
        let failure = settled.0.last_failure.as_ref().unwrap();
        assert_eq!(failure.attempt, poll.request.attempt, "{case}");
        assert_eq!(failure.code, code, "{case}");
        assert!(failure.attempt > snapshot.attempt);
        assert!(settled.0.outstanding.is_none());
        assert_eq!(settled.1.as_ref(), Some(&snapshot), "{case}");
        assert_eq!(
            f.record(&success(&poll, received), received).await,
            RecordedPollReply::Ignored(IgnoreReason::AlreadySettled),
            "{case}: a corrected duplicate cannot republish a settled attempt"
        );
        assert_eq!(f.quota(MAIN.1).await, settled, "{case}");
        assert_eq!(
            f.eligible(MAIN.0).await,
            Eligibility::AwaitingFreshPoll(receipt.clone()),
            "{case}"
        );
    }

    let restored = f.reading(MAIN.1).await;
    assert!(restored.attempt > snapshot.attempt);
    assert_eq!(
        [fresh, duplicate, f.eligible(MAIN.0).await],
        std::array::from_fn(|_| Eligibility::Fresh(receipt.clone()))
    );
}

#[tokio::test]
async fn each_window_independently_rejects_limited_exhausted_or_expired_readings() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let receipt = f.approve(MAIN.0).await;

    // Срок истекает между получением ответа и чтением допуска, без ожидания.
    let anchor = f.now().await - TimeDelta::seconds(30);
    let received = anchor + TimeDelta::seconds(1);
    let mut post_approval = receipt.attempt_floor;
    for (index, percent) in PERCENTS.into_iter().enumerate() {
        for reason in [
            "limited below 100%",
            "exhausted with OK status",
            "expired after receipt",
        ] {
            let poll = f
                .begin_at(MAIN.1, received, anchor + TimeDelta::minutes(1))
                .await;
            let mut reply = success(&poll, received);
            let reading = reply.success.as_mut().unwrap();
            let wire = [
                &mut reading.rolling,
                &mut reading.weekly,
                &mut reading.monthly,
            ]
            .into_iter()
            .nth(index)
            .unwrap()
            .as_mut()
            .unwrap();
            match reason {
                "limited below 100%" => wire.status = pb::GoUsageWindowStatus::RateLimited as i32,
                "exhausted with OK status" => wire.percent = Some(100),
                _ => *wire = wire_window(percent, received + TimeDelta::seconds(1)),
            }
            let snapshot = f.published(&poll, &reply, received).await;
            assert!(snapshot.attempt > post_approval);
            post_approval = snapshot.attempt;
            for (position, window) in windows(&snapshot).into_iter().enumerate() {
                let limited = position == index && reason == "limited below 100%";
                let exhausted = position == index && reason == "exhausted with OK status";
                let expired = position == index && reason == "expired after receipt";
                assert_eq!(
                    window.status,
                    if limited {
                        WindowStatus::RateLimited
                    } else {
                        WindowStatus::Ok
                    }
                );
                assert_eq!(
                    u32::from(window.percent),
                    if exhausted { 100 } else { PERCENTS[position] }
                );
                assert!(window.resets_at > received);
                assert_eq!(window.resets_at <= anchor + TimeDelta::seconds(30), expired);
            }
            assert_eq!(
                f.eligible(MAIN.0).await,
                Eligibility::AwaitingFreshPoll(receipt.clone()),
                "window {index}: {reason}"
            );
        }
    }
    let valid = f.reading(MAIN.1).await;
    assert!(valid.attempt > post_approval);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Fresh(receipt));
}

#[tokio::test]
async fn reconnect_and_reads_preserve_age_since_hub_start_even_with_recent_receipt() {
    let pool = testkit::db().await;
    let mut f = Fixture::new(pool).await;
    let main = f.approve(MAIN.0).await;
    let pi = f.approve(PI.0).await;

    // Порядок задаётся номерами попыток. Для проверки возраста передаём
    // доверенные часы начала и получения в сам протокол без ожидания.
    let received = f.now().await;
    let started = received - TimeDelta::minutes(6);
    let poll = f
        .begin_at(MAIN.1, started, received + TimeDelta::minutes(1))
        .await;
    let stale = f
        .published(&poll, &success(&poll, received), received)
        .await;
    assert!(stale.attempt > main.attempt_floor);
    assert!(stale.hub_received_at - stale.hub_started_at > TimeDelta::minutes(5));
    assert_eq!(
        stale.worker_fetched_at.timestamp_millis(),
        received.timestamp_millis()
    );
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main.clone())
    );

    f.reading(PI.1).await;
    let pi_before = f.eligible(PI.0).await;
    let old = f.scope();
    let before = [f.quota(MAIN.1).await, f.quota(PI.1).await];
    f.peer = f.peer.reconnect(&f.hub, &f.machine, OFFERS).await;
    assert_ne!(f.scope().control, old.control);
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
    f.report("same-pins-after-reconnect", declarations(), catalog())
        .await;
    assert_eq!(f.eligible_in(old, PI.0).await, Eligibility::Unapproved);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(main.clone())
    );
    let pi_after = f.eligible(PI.0).await;
    assert_eq!([f.quota(MAIN.1).await, f.quota(PI.1).await], before);

    let recovered = f.reading(MAIN.1).await;
    assert!(recovered.attempt > stale.attempt);
    assert_eq!(
        [pi_before, pi_after, f.eligible(MAIN.0).await],
        [
            Eligibility::Fresh(pi.clone()),
            Eligibility::Fresh(pi),
            Eligibility::Fresh(main)
        ]
    );
}
