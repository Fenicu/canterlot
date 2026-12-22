use super::*;
use sqlx::PgConnection;

const ACCOUNT: &str = "usage-main";
const NATIVE_ID: Uuid = Uuid::from_u128(30);
const NATIVE_A: Uuid = Uuid::from_u128(40);
const NATIVE_B: Uuid = Uuid::from_u128(41);
const NATIVE_C: Uuid = Uuid::from_u128(42);
const SOURCE_A: (Uuid, Uuid) = (Uuid::from_u128(10), Uuid::from_u128(20));
const SOURCE_B: (Uuid, Uuid) = (Uuid::from_u128(70), Uuid::from_u128(80));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Update {
    Matching,
    Changed,
    Rotated,
    Removed,
    RotatedBack,
}

fn snapshot_report(
    marker: &str,
    native_revision: Uuid,
    source: Option<((Uuid, Uuid), pb::GoSourceState)>,
) -> (pb::MachineReport, pb::GoNativeCatalog) {
    let mut native = entry(
        ACCOUNT,
        "opencode",
        0,
        ACCOUNT,
        pb::GoCatalogState::Ready,
        vec![model(MODEL, &["high"], "high")],
    );
    native.native_revision = native_revision.to_string();
    let catalog = pb::GoNativeCatalog {
        pending_profiles: Vec::new(),
        schema_version: SCHEMA_VERSION,
        entries: vec![native],
    };
    let declarations = pb::GoDeclarations {
        schema_version: V1_SCHEMA,
        sources: source
            .into_iter()
            .map(|((profile, binding), state)| pb::GoSourceDeclaration {
                account: ACCOUNT.into(),
                profile_id: profile.to_string(),
                binding_revision: binding.to_string(),
                source_state: state as i32,
            })
            .collect(),
        launches: Vec::new(),
    };
    (
        report(marker, Some(declarations), Some(catalog.clone())),
        catalog,
    )
}

type SourceRow = (Uuid, Uuid, String, i64);

async fn select_source(conn: &mut PgConnection, machine: Uuid) -> Option<SourceRow> {
    sqlx::query_as(
        "select profile_id, binding_revision, source_state, account_revision
         from go_profile_sources where machine_id = $1 and account = $2",
    )
    .bind(machine)
    .bind(ACCOUNT)
    .fetch_optional(conn)
    .await
    .unwrap()
}

fn expected_candidate(
    native_revision: Uuid,
    source: (Uuid, Uuid),
    account_revision: i64,
) -> NativeCatalogCandidate {
    NativeCatalogCandidate {
        profile_name: ACCOUNT.into(),
        harness: "opencode".into(),
        native_profile_id: NATIVE_ID,
        native_revision,
        usage_source: ACCOUNT.into(),
        source_profile_id: source.0,
        source_binding_revision: source.1,
        account_revision,
        models: vec![go_declarations::GoLaunchModel {
            model: MODEL.into(),
            efforts: vec!["high".into()],
            default_effort: "high".into(),
        }],
    }
}

async fn check_update(pool: &PgPool, update: Update) {
    use pb::GoSourceState::{Changed, Ready};

    let (hub, machine) = start(pool).await;
    let owner = hub.installation.owner_id;
    let restore = hub.installation.restore_generation;
    let id = machine.machine_id;
    let mut peer = Peer::connect(&hub, &machine, &[PILOT, V1, NATIVE]).await;
    let control = peer.connection;

    let (report_a, _) = snapshot_report("snapshot-a", NATIVE_A, Some((SOURCE_A, Ready)));
    peer.commit(report_a).await;
    wait_synced(&hub, id, control).await;

    let mut pinned =
        canterlot_hub::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .unwrap();
    // Сам BEGIN ещё не фиксирует снимок PostgreSQL.
    let a = select_source(&mut pinned, id).await.expect("SQL source A");
    assert!(a.3 > 0);
    assert_eq!(a, (SOURCE_A.0, SOURCE_A.1, "ready".into(), a.3));
    assert_ne!(NATIVE_ID, SOURCE_A.0);
    assert_ne!(NATIVE_A, SOURCE_A.1);
    assert_eq!(
        go_declarations::resolve_native_candidate_in_tx(
            &mut pinned,
            &hub.registry,
            owner,
            id,
            control,
            restore,
            ACCOUNT,
        )
        .await
        .unwrap(),
        Some(expected_candidate(NATIVE_A, SOURCE_A, a.3)),
        "matching report A must resolve in repeatable read with distinct pins under one label"
    );

    let mut fresh = pool.acquire().await.unwrap();
    let (final_revision, final_source) = match update {
        Update::Matching => (NATIVE_B, Some((SOURCE_A, Ready))),
        Update::Changed => (NATIVE_B, Some((SOURCE_A, Changed))),
        Update::Rotated => (NATIVE_B, Some((SOURCE_B, Ready))),
        Update::Removed => (NATIVE_B, None),
        Update::RotatedBack => {
            let (report_b, _) = snapshot_report("snapshot-b", NATIVE_B, Some((SOURCE_B, Ready)));
            peer.commit(report_b).await;
            wait_synced(&hub, id, control).await;
            let b = select_source(&mut fresh, id).await.expect("SQL source B");
            assert!(b.3 > a.3);
            assert_eq!(b, (SOURCE_B.0, SOURCE_B.1, "ready".into(), b.3));
            (NATIVE_C, Some((SOURCE_A, Ready)))
        }
    };
    let (latest_report, latest_catalog) =
        snapshot_report("snapshot-latest", final_revision, final_source);
    peer.commit(latest_report).await;
    wait_synced(&hub, id, control).await;

    assert_eq!(
        load(pool, &hub, owner, id, control, restore).await,
        Some(latest_catalog),
        "{update:?}: the live catalog exposes the latest native revision"
    );
    assert_eq!(
        select_source(&mut pinned, id).await.as_ref(),
        Some(&a),
        "{update:?}: SQL on the pinned connection must still see source A"
    );
    let latest = select_source(&mut fresh, id).await;
    let expected_fresh = match (latest.as_ref(), final_source) {
        (None, None) => None,
        (Some(row), Some((pins, state))) => {
            let state_name = if state == Ready { "ready" } else { "changed" };
            assert_eq!(*row, (pins.0, pins.1, state_name.into(), row.3));
            match update {
                Update::Matching | Update::Changed => assert_eq!(row.3, a.3),
                Update::Rotated | Update::RotatedBack => assert!(row.3 > a.3),
                Update::Removed => unreachable!(),
            }
            (state == Ready).then(|| expected_candidate(final_revision, pins, row.3))
        }
        _ => panic!("{update:?}: unexpected fresh SQL row {latest:?}"),
    };
    assert_eq!(
        resolve(pool, &hub, owner, id, control, restore, ACCOUNT).await,
        expected_fresh,
        "{update:?}: fresh resolution must follow the latest source"
    );

    let pinned_result = go_declarations::resolve_native_candidate_in_tx(
        &mut pinned,
        &hub.registry,
        owner,
        id,
        control,
        restore,
        ACCOUNT,
    )
    .await
    .unwrap();
    pinned.rollback().await.unwrap();
    let expected_pinned = if update == Update::Matching {
        expected_fresh
    } else {
        None
    };
    assert_eq!(
        pinned_result, expected_pinned,
        "{update:?}: pinned SQL A {a:?}, current SQL {latest:?}, current native revision {final_revision}"
    );
}

#[tokio::test]
async fn same_label_resolves_with_matching_source() {
    let pool = testkit::db().await;
    check_update(&pool, Update::Matching).await;
}

#[tokio::test]
async fn rejects_source_now_changed() {
    let pool = testkit::db().await;
    check_update(&pool, Update::Changed).await;
}

#[tokio::test]
async fn rejects_source_rotated_under_same_label() {
    let pool = testkit::db().await;
    check_update(&pool, Update::Rotated).await;
}

#[tokio::test]
async fn rejects_source_removed_from_report() {
    let pool = testkit::db().await;
    check_update(&pool, Update::Removed).await;
}

#[tokio::test]
async fn rejects_source_rotated_back_to_same_pins() {
    let pool = testkit::db().await;
    check_update(&pool, Update::RotatedBack).await;
}
