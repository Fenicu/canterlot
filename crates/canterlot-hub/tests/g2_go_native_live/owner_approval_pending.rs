use super::*;
use canterlot_hub::go_native_approval::{self as approval, Eligibility, Outcome, Scope};

fn scope(hub: &TestHub, machine: &NewMachine, peer: &Peer) -> Scope {
    Scope {
        owner: hub.installation.owner_id,
        machine: machine.machine_id,
        control: peer.connection,
        restore: hub.installation.restore_generation,
    }
}

async fn approve(
    pool: &PgPool,
    hub: &TestHub,
    machine: &NewMachine,
    peer: &Peer,
    profile: &str,
) -> (approval::Preview, approval::ApprovalReceipt) {
    let current = scope(hub, machine, peer);
    let preview = approval::preview(pool, &hub.registry, current, profile)
        .await
        .unwrap()
        .expect("live ready pair");
    let Outcome::Applied(receipt) =
        approval::confirm(pool, &hub.registry, current.owner, &preview, Uuid::now_v7())
            .await
            .unwrap()
    else {
        panic!("live ready pair must approve");
    };
    (preview, receipt)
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

fn partial(keep: &[&str], pending: &[&str]) -> pb::GoNativeCatalog {
    let mut catalog = catalog();
    catalog
        .entries
        .retain(|entry| keep.contains(&entry.profile_name.as_str()));
    catalog.pending_profiles = pending.iter().map(|name| (*name).into()).collect();
    catalog
}

async fn publish_raw(
    hub: &TestHub,
    machine: &NewMachine,
    peer: &mut Peer,
    marker: &str,
    native: pb::GoNativeCatalog,
) {
    publish(
        hub,
        machine,
        peer,
        report(marker, Some(declarations()), Some(native)),
    )
    .await;
}

#[tokio::test]
async fn partial_startup_preserves_sibling_and_identical_ready_resumes() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let current = scope(&hub, &machine, &peer);
    publish(
        &hub,
        &machine,
        &mut peer,
        report("full", Some(declarations()), Some(catalog())),
    )
    .await;
    let (_, main) = approve(&pool, &hub, &machine, &peer, "native-main").await;
    let (pi_preview, pi) = approve(&pool, &hub, &machine, &peer, "native-pi").await;
    let before = decisions(&pool, current).await;

    let first_sibling = partial(&["native-main"], &["native-pi"]);
    publish_raw(
        &hub,
        &machine,
        &mut peer,
        "partial-startup",
        first_sibling.clone(),
    )
    .await;
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(main.clone())
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(decisions(&pool, current).await, before);
    assert_eq!(
        approval::confirm(
            &pool,
            &hub.registry,
            current.owner,
            &pi_preview,
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        Outcome::Rejected,
        "suspended pending pair rejects its old preview without mutation"
    );

    publish_raw(
        &hub,
        &machine,
        &mut peer,
        "partial-duplicate",
        first_sibling,
    )
    .await;
    assert_eq!(decisions(&pool, current).await, before);
    publish_raw(&hub, &machine, &mut peer, "both-ready", catalog()).await;
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(main)
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(pi)
    );
    assert_eq!(decisions(&pool, current).await, before);
}

#[tokio::test]
async fn pending_names_suspend_while_bare_omission_removes() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let current = scope(&hub, &machine, &peer);
    publish(
        &hub,
        &machine,
        &mut peer,
        report("full", Some(declarations()), Some(catalog())),
    )
    .await;
    let (_, main) = approve(&pool, &hub, &machine, &peer, "native-main").await;
    let (_, pi) = approve(&pool, &hub, &machine, &peer, "native-pi").await;
    let before = decisions(&pool, current).await;

    let pending_only = partial(&[], &["native-main"]);
    publish_raw(&hub, &machine, &mut peer, "pending-only", pending_only).await;
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    let after_pending = decisions(&pool, current).await;
    assert_eq!(after_pending.len(), 2);
    assert!(after_pending.contains(&(
        main.request_id,
        "native-main".into(),
        main.attempt_floor as i64,
        "active".into()
    )));
    assert!(after_pending.contains(&(
        pi.request_id,
        "native-pi".into(),
        pi.attempt_floor as i64,
        "revoked".into()
    )));
    assert_ne!(after_pending, before);

    publish_raw(&hub, &machine, &mut peer, "ready-again", catalog()).await;
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(main)
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(decisions(&pool, current).await, after_pending);
}

#[tokio::test]
async fn malformed_pending_overlap_is_ignored_without_revoking_consent() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let current = scope(&hub, &machine, &peer);
    publish(
        &hub,
        &machine,
        &mut peer,
        report("full", Some(declarations()), Some(catalog())),
    )
    .await;
    let (_, main) = approve(&pool, &hub, &machine, &peer, "native-main").await;
    let (_, pi) = approve(&pool, &hub, &machine, &peer, "native-pi").await;
    let before = decisions(&pool, current).await;

    let mut malformed = catalog();
    malformed.pending_profiles = vec!["native-main".into()];
    assert!(!canterlot_proto::go_native_catalog::valid_native_catalog(
        &malformed
    ));
    let mut raw = report("malformed-pending", Some(declarations()), None);
    raw.go_native_catalog = Some(malformed);
    peer.commit(raw).await;
    wait_synced(&hub, machine.machine_id, peer.connection).await;
    assert_eq!(
        load(
            &pool,
            &hub,
            current.owner,
            current.machine,
            current.control,
            current.restore,
        )
        .await,
        None,
        "invalid pending list is not published as a snapshot"
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(decisions(&pool, current).await, before);

    publish_raw(&hub, &machine, &mut peer, "valid-ready", catalog()).await;
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(main)
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::AwaitingFreshPoll(pi)
    );
    assert_eq!(decisions(&pool, current).await, before);
}

#[tokio::test]
async fn restore_change_revokes_consent_and_retires_previews() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let old = scope(&hub, &machine, &peer);
    publish(
        &hub,
        &machine,
        &mut peer,
        report("full", Some(declarations()), Some(catalog())),
    )
    .await;
    let (preview, main) = approve(&pool, &hub, &machine, &peer, "native-main").await;
    let (_, pi) = approve(&pool, &hub, &machine, &peer, "native-pi").await;
    let new_restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(new_restore)
        .execute(&pool)
        .await
        .unwrap();
    publish_raw(&hub, &machine, &mut peer, "new-restore", catalog()).await;
    let current = Scope {
        restore: new_restore,
        ..old
    };
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, old, "native-main")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-main")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    let after = decisions(&pool, current).await;
    assert!(after.iter().all(|(_, _, _, state)| state == "revoked"));
    assert_eq!(
        approval::confirm(
            &pool,
            &hub.registry,
            current.owner,
            &preview,
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        Outcome::Rejected
    );
    assert_eq!(
        approval::confirm(&pool, &hub.registry, old.owner, &preview, main.request_id)
            .await
            .unwrap(),
        Outcome::Replay(main)
    );
    let fresh = approval::preview(&pool, &hub.registry, current, "native-main")
        .await
        .unwrap()
        .expect("new restore live pair");
    assert!(matches!(
        approval::confirm(&pool, &hub.registry, current.owner, &fresh, Uuid::now_v7())
            .await
            .unwrap(),
        Outcome::Applied(_)
    ));
    assert_eq!(
        approval::eligibility(&pool, &hub.registry, current, "native-pi")
            .await
            .unwrap(),
        Eligibility::Unapproved
    );
    let _ = pi;
}

async fn start_pi_attempt(pool: &PgPool, current: Scope) -> u64 {
    use canterlot_hub::go_usage::{self, AuthenticatedConnection, PollStart, PollStartRequest};
    use chrono::{DateTime, TimeDelta, Utc};

    let mut tx = pool.begin().await.unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select transaction_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    go_usage::request_poll_in_tx(&mut tx, current.owner, "usage-pi", now)
        .await
        .unwrap();
    let request = PollStartRequest {
        owner_id: current.owner,
        account: "usage-pi".into(),
        connection: AuthenticatedConnection {
            machine_id: current.machine,
            connection_id: current.control,
        },
        restore_generation: current.restore,
        reply_deadline: now + TimeDelta::minutes(1),
    };
    let PollStart::Started(poll) = go_usage::start_poll_in_tx(&mut tx, &request, now)
        .await
        .unwrap()
    else {
        panic!("Pi needs a nonzero attempt floor");
    };
    tx.commit().await.unwrap();
    poll.request.attempt
}

#[derive(Debug, PartialEq, Eq)]
struct PairObservation {
    generation: i64,
    pair_state: String,
    receipt_state: String,
    floor: i64,
    eligibility: Eligibility,
}

impl PairObservation {
    fn with_pair_state(&self, pair_state: &str, eligibility: Eligibility) -> Self {
        Self {
            generation: self.generation,
            pair_state: pair_state.into(),
            receipt_state: self.receipt_state.clone(),
            floor: self.floor,
            eligibility,
        }
    }
}

async fn observe_pair(
    pool: &PgPool,
    hub: &TestHub,
    current: Scope,
    profile: &str,
    receipt: &approval::ApprovalReceipt,
) -> PairObservation {
    let (generation, pair_state, receipt_state, floor) = sqlx::query_as(
        "select g.generation, g.state, a.state, a.attempt_floor
           from go_native_pair_generations g
           join go_native_owner_approvals a using (owner_id, machine_id, harness, profile_name)
          where g.owner_id=$1 and g.machine_id=$2 and g.profile_name=$3 and a.request_id=$4",
    )
    .bind(current.owner)
    .bind(current.machine)
    .bind(profile)
    .bind(receipt.request_id)
    .fetch_one(pool)
    .await
    .unwrap();
    PairObservation {
        generation,
        pair_state,
        receipt_state,
        floor,
        eligibility: approval::eligibility(pool, &hub.registry, current, profile)
            .await
            .unwrap(),
    }
}

async fn main_source(
    pool: &PgPool,
    current: Scope,
) -> (go_declarations::SourceState, Uuid, Uuid, i64) {
    let mut conn = pool.acquire().await.unwrap();
    let source = go_declarations::load_source_in_tx(
        &mut conn,
        current.owner,
        current.machine,
        current.control,
        current.restore,
        "usage-main",
    )
    .await
    .unwrap()
    .expect("main v1 source must be persisted");
    (
        source.source_state,
        source.profile_id,
        source.binding_revision,
        source.account_revision,
    )
}

async fn source_state_lifecycle(
    pool: PgPool,
    unavailable: Option<pb::GoNativeCatalog>,
    changed: bool,
    already_pending: bool,
) {
    use go_declarations::SourceState;

    let (hub, machine) = start(&pool).await;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let current = scope(&hub, &machine, &peer);
    let ready = report("full-ready", Some(declarations()), Some(catalog()));
    publish(&hub, &machine, &mut peer, ready.clone()).await;
    let pi_attempt = start_pi_attempt(&pool, current).await;
    let (_, main) = approve(&pool, &hub, &machine, &peer, "native-main").await;
    let (_, pi) = approve(&pool, &hub, &machine, &peer, "native-pi").await;
    let unused = approval::preview(&pool, &hub.registry, current, "native-main")
        .await
        .unwrap()
        .expect("independent preview before any unavailable native evidence");

    let observe_main = || observe_pair(&pool, &hub, current, "native-main", &main);
    let observe_pi = || observe_pair(&pool, &hub, current, "native-pi", &pi);
    let main_before = observe_main().await;
    let pi_before = observe_pi().await;
    let source_before = main_source(&pool, current).await;
    let healthy_pending = if already_pending {
        publish_raw(
            &hub,
            &machine,
            &mut peer,
            "healthy-pending",
            partial(&["native-pi"], &["native-main"]),
        )
        .await;
        Some((main_source(&pool, current).await, observe_main().await))
    } else {
        None
    };

    let mut v1 = declarations();
    if changed {
        v1.sources[0].source_state = pb::GoSourceState::Changed as i32;
    }
    publish(
        &hub,
        &machine,
        &mut peer,
        report("native-unavailable", Some(v1), unavailable.clone()),
    )
    .await;
    let during_catalog = load(
        &pool,
        &hub,
        current.owner,
        current.machine,
        current.control,
        current.restore,
    )
    .await;
    let source_during = main_source(&pool, current).await;
    let main_during = observe_main().await;
    let pi_during = observe_pi().await;

    publish(&hub, &machine, &mut peer, ready).await;
    let source_restored = main_source(&pool, current).await;
    let main_restored = observe_main().await;
    let pi_restored = observe_pi().await;

    // Снимки выше фиксируют переходы до того, как подтверждение меняет решения.
    let old_confirmation = if changed {
        let outcome =
            approval::confirm(&pool, &hub.registry, current.owner, &unused, Uuid::now_v7())
                .await
                .unwrap();
        let (_, fresh) = approve(&pool, &hub, &machine, &peer, "native-main").await;
        assert_eq!(
            approval::eligibility(&pool, &hub.registry, current, "native-main")
                .await
                .unwrap(),
            Eligibility::AwaitingFreshPoll(fresh)
        );
        assert_eq!(observe_pi().await, pi_before);
        Some(outcome)
    } else {
        None
    };

    let (_, profile_id, binding_revision, account_revision) = source_before;
    assert_eq!(source_before.0, SourceState::Ready);
    assert_eq!(during_catalog, unavailable);
    assert_eq!(source_restored, source_before);
    assert_eq!(
        source_during,
        (
            if changed {
                SourceState::Changed
            } else {
                SourceState::Ready
            },
            profile_id,
            binding_revision,
            account_revision,
        ),
        "the report only changes the v1 source state"
    );

    let main_suspended = main_before.with_pair_state("uncertain", Eligibility::Unapproved);
    if let Some((source, pair)) = healthy_pending {
        assert_eq!(source, source_before);
        assert_eq!(pair, main_suspended);
    }
    assert!(pi_attempt > 0);
    assert_eq!(pi.attempt_floor, pi_attempt);
    assert_eq!(pi_restored, pi_before);
    let pi_expected = if unavailable.is_some() {
        pi_before
    } else {
        pi_before.with_pair_state("uncertain", Eligibility::Unapproved)
    };
    assert_eq!(pi_during, pi_expected, "Pi retains its receipt and floor");

    if changed {
        let revoked = PairObservation {
            generation: main_before.generation + 1,
            receipt_state: "revoked".into(),
            ..main_before.with_pair_state("invalid", Eligibility::Unapproved)
        };
        let restored = revoked.with_pair_state("ready", Eligibility::Unapproved);
        assert_eq!(
            (main_during, main_restored, old_confirmation),
            (revoked, restored, Some(Outcome::Rejected)),
            "explicit v1 invalidation must revoke immediately and survive identical Ready evidence"
        );
    } else {
        assert_eq!((main_during, main_restored), (main_suspended, main_before));
    }
}

#[tokio::test]
async fn source_state_pending_changed_from_approved() {
    let pool = testkit::db().await;
    source_state_lifecycle(
        pool,
        Some(partial(&["native-pi"], &["native-main"])),
        true,
        false,
    )
    .await;
}

#[tokio::test]
async fn source_state_pending_changed_after_healthy_pending() {
    let pool = testkit::db().await;
    source_state_lifecycle(
        pool,
        Some(partial(&["native-pi"], &["native-main"])),
        true,
        true,
    )
    .await;
}

#[tokio::test]
async fn source_state_pending_unchanged_suspends() {
    let pool = testkit::db().await;
    source_state_lifecycle(
        pool,
        Some(partial(&["native-pi"], &["native-main"])),
        false,
        false,
    )
    .await;
}

#[tokio::test]
async fn source_state_absent_native_changed_revokes() {
    let pool = testkit::db().await;
    source_state_lifecycle(pool, None, true, false).await;
}

#[tokio::test]
async fn source_state_matching_uncertain_changed_revokes() {
    let pool = testkit::db().await;
    let mut uncertain = catalog();
    uncertain.entries[0].catalog_state = pb::GoCatalogState::Uncertain as i32;
    uncertain.entries[0].models.clear();
    source_state_lifecycle(pool, Some(uncertain), true, false).await;
}
