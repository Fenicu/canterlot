//! Обзор владельца строится по тому же живому отчёту, что и решение о паре.
use super::*;
use axum::http::Method;
use canterlot_hub::{http::router, testkit::TestClient};
use canterlot_proto::{
    go_native_execution::{CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1},
    release::ReleaseGates,
};
use serde_json::{Value, json};

const PATH: &str = "/api/v1/go-accounts";

async fn fixture(pool: PgPool, modern: bool) -> Fixture {
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        testkit::TestHubOptions {
            http: Some(testkit::test_http_config()),
            test_go_native_execution: true,
            ..Default::default()
        },
    )
    .await;
    let machine = machines::add(&pool, hub.installation.owner_id, "synthetic")
        .await
        .unwrap();
    let mut offers = vec![PILOT, V1, NATIVE];
    if modern {
        offers.extend([
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_DATA_INCARNATION_V1,
        ]);
    }
    let peer = Peer::connect(&hub, &machine, &offers).await;
    assert_eq!(
        peer.accepted
            .iter()
            .any(|c| c == CAPABILITY_GO_NATIVE_EXECUTION_V1),
        modern
    );
    let mut f = Fixture {
        pool,
        hub,
        machine,
        peer,
    };
    f.report("initial", declarations(), resolution_catalog())
        .await;
    f
}

fn client(f: &Fixture, enabled: bool) -> TestClient {
    let mut state = f.hub.app().clone();
    state.release = if enabled {
        ReleaseGates::tests_with_native_input_and_catalog()
    } else {
        ReleaseGates::tests_without_go_native_execution()
    };
    TestClient::in_process(router(state))
}

async fn inventory(client: &TestClient) -> Value {
    let res = client.send(Method::GET, PATH, None, None).await;
    assert_eq!(res.status.as_u16(), 200);
    res.json()
}

async fn choices(client: &TestClient) -> Vec<Value> {
    let view = inventory(client).await;
    view["native_choices"]
        .as_array()
        .expect("native pairing inventory on enabled hub")
        .clone()
}

fn main_choice(rows: &[Value]) -> &Value {
    rows.iter()
        .find(|row| row["label"] == MAIN.1 && row["effort"] == "high")
        .unwrap()
}

#[tokio::test]
async fn owner_only_and_hidden_when_disabled_even_with_live_approval() {
    let pool = testkit::db().await;
    let f = fixture(pool, true).await;
    f.approve(MAIN.0).await;
    activate(&f).await;
    reading_now(&f).await;
    let anonymous = client(&f, true).send(Method::GET, PATH, None, None).await;
    assert_eq!(anonymous.status.as_u16(), 401);
    let view = inventory(&client(&f, false).as_owner()).await;
    assert!(view.get("native_choices").is_none());
    assert!(!view.to_string().contains(MAIN.0));
    assert!(
        view["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["consumers"] == json!([]))
    );
}

#[tokio::test]
async fn exact_named_measurement_is_read_only_and_revision_is_opaque() {
    let pool = testkit::db().await;
    let (f, _tx, _down) = Fixture::with_start_data(pool, resolution_catalog()).await;
    let client = client(&f, true).as_owner();
    let receipt = f.approve(MAIN.0).await;
    activate(&f).await;
    reading_now(&f).await;
    assert!(matches!(f.eligible(MAIN.0).await, Eligibility::Fresh(_)));
    let before = f.quota_counts().await;
    let rows = choices(&client).await;
    let revision = main_choice(&rows)["revision"].as_str().unwrap();
    assert!(!revision.is_empty());
    assert_ne!(revision, receipt.request_id.to_string());
    for effort in ["medium", "high"] {
        assert!(rows.contains(&json!({
            "machine_id": f.scope().machine, "label": MAIN.1, "harness": "opencode",
            "model": MODEL, "effort": effort, "status": "measured", "revision": revision
        })));
    }
    assert_eq!(rows, choices(&client).await);
    assert_eq!(before, f.quota_counts().await);
    let encoded = json!(rows).to_string();
    for hidden in [
        MAIN.0.to_owned(),
        f.scope().control.to_string(),
        f.scope().restore.to_string(),
        receipt.request_id.to_string(),
        catalog().entries[0].native_profile_id.clone(),
        catalog().entries[0].native_revision.clone(),
        source_pins()[0].1.to_string(),
        source_pins()[0].2.to_string(),
        "/tmp".into(),
    ] {
        assert!(!encoded.contains(&hidden));
    }
    f.approve(MAIN.0).await;
    assert_eq!(
        main_choice(&choices(&client).await)["status"],
        "awaiting_measurement"
    );
    reading_now(&f).await;
    let renewed = choices(&client).await;
    assert_eq!(main_choice(&renewed)["status"], "measured");
    assert_ne!(main_choice(&renewed)["revision"], revision);
}

#[tokio::test]
async fn mixed_missing_stale_trial_replacement_and_partial_reports_never_borrow_a_choice() {
    let pool = testkit::db().await;
    let (mut f, _tx, _down) = Fixture::with_start_data(pool, resolution_catalog()).await;
    let client = client(&f, true).as_owner();
    let rows = choices(&client).await;
    assert_eq!(rows.len(), 6);
    for row in &rows {
        let expected = match row["label"].as_str().unwrap() {
            "usage-main" | "usage-pi" => "unapproved",
            "usage-changed" | "usage-missing" => "source_unavailable",
            other => panic!("unexpected label {other}"),
        };
        assert_eq!(row["status"], expected);
        assert!(row.get("revision").is_none());
    }
    f.approve(MAIN.0).await;
    reading_now(&f).await;
    assert!(matches!(f.eligible(MAIN.0).await, Eligibility::Fresh(_)));
    assert_eq!(
        main_choice(&choices(&client).await)["status"],
        "awaiting_measurement"
    );
    activate(&f).await;
    reading_now(&f).await;
    let mut short = f.hub.app().clone();
    short.release = ReleaseGates::tests_with_native_input_and_catalog();
    short.limits = LimitsConfig {
        stale_after: Duration::ZERO,
        ..Default::default()
    }
    .into();
    let stale = choices(&TestClient::in_process(router(short)).as_owner()).await;
    assert_eq!(main_choice(&stale)["status"], "awaiting_measurement");
    assert_eq!(main_choice(&choices(&client).await)["status"], "measured");

    let mut changed = catalog();
    changed.entries[0].native_revision = Uuid::now_v7().to_string();
    f.report("changed", declarations(), changed).await;
    assert_eq!(main_choice(&choices(&client).await)["status"], "unapproved");
    let mut partial = catalog();
    partial.entries.remove(0);
    partial.pending_profiles.push(MAIN.0.into());
    f.report("partial", declarations(), partial).await;
    assert!(
        choices(&client)
            .await
            .iter()
            .all(|row| row["label"] == PI.1 && row["status"] == "unapproved")
    );
    publish(
        &f.hub,
        &f.machine,
        &mut f.peer,
        report("absent", Some(declarations()), None),
    )
    .await;
    assert!(choices(&client).await.is_empty());
}

#[tokio::test]
async fn catalog_only_worker_cannot_supply_a_selectable_profile() {
    let pool = testkit::db().await;
    let f = fixture(pool, false).await;
    f.approve(MAIN.0).await;
    activate(&f).await;
    reading_now(&f).await;
    let rows = choices(&client(&f, true).as_owner()).await;
    assert_eq!(main_choice(&rows)["status"], "unsupported");
    assert!(rows.iter().all(|row| row.get("revision").is_none()));
}

#[path = "owner_pairs.rs"]
mod owner_pairs;
