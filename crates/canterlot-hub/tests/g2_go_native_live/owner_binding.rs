use super::*;

async fn publish(hub: &TestHub, machine: &NewMachine, peer: &mut Peer, report: pb::MachineReport) {
    peer.commit(report).await;
    wait_synced(hub, machine.machine_id, peer.connection).await;
}

fn rotated_native() -> pb::GoNativeCatalog {
    let mut native = catalog();
    native.entries[0].native_revision = Uuid::from_u128(45).to_string();
    native
}

#[tokio::test]
async fn native_revision_aba_and_duplicate_have_the_same_descriptive_identity() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let offers = [PILOT, V1, NATIVE];
    let mut peer = Peer::connect(&hub, &machine, &offers).await;
    let describe = |control| resolve(&pool, &hub, owner, id, control, restore, "native-main");

    let a = report("a", Some(declarations()), Some(catalog()));
    publish(&hub, &machine, &mut peer, a.clone()).await;
    let held_a = describe(peer.connection).await.expect("first A");

    publish(&hub, &machine, &mut peer, a.clone()).await;
    assert_eq!(describe(peer.connection).await, Some(held_a.clone()));

    let b = report("b", Some(declarations()), Some(rotated_native()));
    publish(&hub, &machine, &mut peer, b).await;
    let mut expected_b = held_a.clone();
    expected_b.native_revision = Uuid::from_u128(45);
    assert_eq!(
        describe(peer.connection).await,
        Some(expected_b),
        "only the native revision changed while the first candidate was held"
    );

    publish(&hub, &machine, &mut peer, a.clone()).await;
    assert_eq!(
        describe(peer.connection).await,
        Some(held_a.clone()),
        "the descriptive fields alone cannot distinguish the return to A from a duplicate"
    );

    let retired = peer.connection;
    let mut peer = peer.reconnect(&hub, &machine, &offers).await;
    wait_synced(&hub, id, peer.connection).await;
    assert_ne!(peer.connection, retired);
    assert_eq!(describe(peer.connection).await, None);
    publish(&hub, &machine, &mut peer, a).await;
    assert_eq!(describe(peer.connection).await, Some(held_a));
    assert_eq!(describe(retired).await, None);
}

#[tokio::test]
async fn native_only_evidence_cannot_reconstitute_v1_authority() {
    let pool = testkit::db().await;
    let (hub, machine) = start(&pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    assert_eq!(peer.accepted, [PILOT, V1, NATIVE]);
    let native = catalog();
    let mut managed = declarations();
    let source = &managed.sources[0];
    managed.launches.push(pb::GoLaunchDeclaration {
        harness: "opencode".into(),
        account: source.account.clone(),
        profile_id: source.profile_id.clone(),
        binding_revision: source.binding_revision.clone(),
        catalog_state: pb::GoCatalogState::Ready as i32,
        models: vec![MODEL.into()],
        model_details: native.entries[0].models.clone(),
    });
    let launch_sets = |control| {
        let pool = &pool;
        async move {
            let mut conn = pool.acquire().await.unwrap();
            go_declarations::load_launch_sets_in_tx(&mut conn, owner, id, control, restore)
                .await
                .unwrap()
        }
    };

    publish(
        &hub,
        &machine,
        &mut peer,
        report("managed-control", Some(managed), Some(native.clone())),
    )
    .await;
    assert_eq!(launch_sets(peer.connection).await.len(), 1);
    assert_eq!(
        visible_sources(&pool, owner, id, peer.connection, restore).await,
        ready_source_pins()
    );

    publish(
        &hub,
        &machine,
        &mut peer,
        report("native-without-v1-evidence", None, Some(native.clone())),
    )
    .await;
    assert_eq!(
        load(&pool, &hub, owner, id, peer.connection, restore).await,
        Some(native)
    );
    assert!(
        resolve(
            &pool,
            &hub,
            owner,
            id,
            peer.connection,
            restore,
            "native-main"
        )
        .await
        .is_none()
    );
    assert!(launch_sets(peer.connection).await.is_empty());
    assert!(
        visible_sources(&pool, owner, id, peer.connection, restore)
            .await
            .is_empty()
    );
}

#[path = "owner_approval.rs"]
mod owner_approval;

#[path = "owner_approval_extra.rs"]
mod owner_approval_extra;

#[path = "owner_approval_continuity.rs"]
mod owner_approval_continuity;

#[path = "owner_approval_pending.rs"]
mod owner_approval_pending;

#[path = "owner_approval_freshness.rs"]
mod owner_approval_freshness;
