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
