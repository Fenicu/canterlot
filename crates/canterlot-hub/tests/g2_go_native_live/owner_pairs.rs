//! Решения с телефона проходят через тот же обзор и настоящие отчёты машины.
use super::*;

const WRITE: &str = "/api/v1/go-accounts/native-pair";

async fn pair(owner: &TestClient, profile: &str) -> Value {
    inventory(owner).await["native_pairs"]
        .as_array()
        .expect("owner pair previews")
        .iter()
        .find(|row| row["profile"] == profile)
        .expect("exact profile")
        .clone()
}

fn decision(row: &Value, action: &str) -> Value {
    let field = if matches!(action, "confirm" | "grant") {
        "live_revision"
    } else {
        "revision"
    };
    json!({"action":action,"revision":row[field].as_str().expect("decision revision")})
}

async fn write(owner: &TestClient, key: &str, body: &Value) -> u16 {
    owner
        .send(Method::PUT, WRITE, Some(key), Some(body.clone()))
        .await
        .status
        .as_u16()
}

#[tokio::test]
async fn pair_release_and_owner_guards() {
    let pool = testkit::db().await;
    let f = fixture(pool, true).await;
    activate(&f).await;
    let disabled = client(&f, false).as_owner();
    assert!(inventory(&disabled).await.get("native_pairs").is_none());
    let body = json!({"action":"confirm","revision":"Z".repeat(43)});
    assert_eq!(write(&disabled, "closed", &body).await, 409);
    let owner = client(&f, true).as_owner();
    assert_eq!(
        write(&owner.clone().without_header("Cookie"), "anonymous", &body).await,
        401
    );
    assert_eq!(
        write(
            &owner.clone().without_header("X-Canterlot-Client"),
            "csrf",
            &body
        )
        .await,
        403
    );
    assert_eq!(
        owner
            .send(Method::PUT, WRITE, None, Some(body))
            .await
            .status
            .as_u16(),
        400
    );
    let live = decision(&pair(&owner, MAIN.0).await, "confirm");
    for field in ["owner_id", "machine_id", "actor", "profile", "approval_id"] {
        let mut forged = live.clone();
        forged[field] = json!(Uuid::now_v7());
        assert!(matches!(write(&owner, field, &forged).await, 400 | 422));
    }
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
}

#[tokio::test]
async fn exact_preview_confirmation_requires_new_paid_reading_and_does_not_grant() {
    let pool = testkit::db().await;
    let (f, _tx, _down) = Fixture::with_start_data(pool, catalog()).await;
    let owner = client(&f, true).as_owner();
    let before = pair(&owner, MAIN.0).await;
    assert!(before["live_revision"].is_null(), "trial source");
    activate(&f).await;
    reading_now(&f).await;
    let initial = pair(&owner, MAIN.0).await;
    assert_eq!(initial["usage_source"], MAIN.1);
    assert_eq!(initial["machine_name"], "synthetic");
    assert_eq!(initial["harness"], "opencode");
    assert_eq!(initial["approved"], false);
    assert_eq!(initial["delegates_allowed"], false);
    assert!(initial["generation"].as_i64().unwrap() > 0);
    assert!(initial["account_revision"].as_i64().unwrap() > 0);
    let other = pair(&owner, PI.0).await;
    assert_eq!(other["usage_source"], PI.1);
    assert_eq!(other["harness"], "pi");
    let body = decision(&initial, "confirm");
    assert_eq!(
        write(&owner, "premature", &decision(&initial, "grant")).await,
        409
    );
    let (first, retry) = tokio::join!(write(&owner, "one", &body), write(&owner, "one", &body));
    assert_eq!((first, retry), (204, 204));
    assert_eq!(write(&owner, "another", &body).await, 409);
    let approved = pair(&owner, MAIN.0).await;
    assert_eq!(approved["approved"], true);
    assert_eq!(approved["delegates_allowed"], false);
    assert_eq!(approved["delegation_revision"], 0);
    assert_eq!(other, pair(&owner, PI.0).await);
    let Eligibility::AwaitingFreshPoll(receipt) = f.eligible(MAIN.0).await else {
        panic!("old reading reused")
    };
    for private in [
        receipt.request_id.to_string(),
        f.scope().owner.to_string(),
        f.scope().machine.to_string(),
        f.scope().control.to_string(),
        f.scope().restore.to_string(),
        catalog().entries[0].native_profile_id.clone(),
        catalog().entries[0].native_revision.clone(),
        source_pins()[0].1.to_string(),
        source_pins()[0].2.to_string(),
    ] {
        assert!(!approved.to_string().contains(&private));
    }
    assert_eq!(
        main_choice(&choices(&owner).await)["status"],
        "awaiting_measurement"
    );
    reading_now(&f).await;
    assert_eq!(main_choice(&choices(&owner).await)["status"], "measured");
    assert_eq!(
        write(&owner, "one", &decision(&approved, "grant")).await,
        409
    );
    assert_eq!(approved, pair(&owner, MAIN.0).await);
}

#[tokio::test]
async fn delegation_is_independent_revisioned_and_revocable_offline() {
    let pool = testkit::db().await;
    let f = fixture(pool, true).await;
    activate(&f).await;
    let receipt = f.approve(MAIN.0).await;
    let owner = client(&f, true).as_owner();
    let mut state = f.hub.app().clone();
    state.release = ReleaseGates::tests_with_native_input_and_catalog();
    state.registry = canterlot_hub::session::Registry::new(HubTimers::default());
    let offline = TestClient::in_process(router(state)).as_owner();
    let saved = pair(&owner, MAIN.0).await;
    let grant = decision(&saved, "grant");
    assert_eq!(write(&offline, "absent", &grant).await, 409);
    assert_eq!(write(&owner, "allow", &grant).await, 204);
    let enabled = pair(&offline, MAIN.0).await;
    assert!(enabled["live_revision"].is_null());
    assert_eq!(enabled["delegates_allowed"], true);
    assert_eq!(enabled["delegation_revision"], 1);
    assert_eq!(
        write(&offline, "old", &decision(&saved, "revoke")).await,
        409
    );
    let revoke = decision(&enabled, "revoke");
    assert_eq!(write(&offline, "stop", &revoke).await, 204);
    assert_eq!(write(&offline, "stop", &revoke).await, 204);
    assert_eq!(write(&owner, "allow", &grant).await, 204);
    assert_eq!(write(&owner, "stale", &grant).await, 409);
    let current = pair(&owner, MAIN.0).await;
    assert_eq!(current["approved"], true);
    assert_eq!(current["delegates_allowed"], false);
    assert_eq!(current["delegation_revision"], 2);
    assert_eq!(
        f.eligible(MAIN.0).await,
        Eligibility::AwaitingFreshPoll(receipt)
    );
    assert_eq!(
        write(&owner, "renew", &decision(&current, "grant")).await,
        204
    );
    assert_eq!(write(&owner, "old-revoke", &revoke).await, 409);
    let renewed = pair(&owner, MAIN.0).await;
    assert_eq!(renewed["delegation_revision"], 3);
    assert_eq!(
        write(&offline, "disable", &decision(&renewed, "disable")).await,
        204
    );
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
    let after = pair(&owner, MAIN.0).await;
    assert_eq!(after["delegates_allowed"], false);
    assert_eq!(
        after["generation"].as_i64(),
        Some(renewed["generation"].as_i64().unwrap() + 1)
    );
    assert_eq!(
        write(&owner, "after", &decision(&current, "grant")).await,
        409
    );
}

#[tokio::test]
async fn replacement_cannot_inherit_or_be_changed_by_old_decisions() {
    let pool = testkit::db().await;
    let mut f = fixture(pool, true).await;
    activate(&f).await;
    let owner = client(&f, true).as_owner();
    let original = decision(&pair(&owner, MAIN.0).await, "confirm");
    assert_eq!(write(&owner, "approve", &original).await, 204);
    let approved = pair(&owner, MAIN.0).await;
    assert_eq!(
        write(&owner, "allow", &decision(&approved, "grant")).await,
        204
    );
    let old = pair(&owner, MAIN.0).await;
    let mut changed = catalog();
    changed.entries[0].native_revision = Uuid::now_v7().to_string();
    f.report("replace", declarations(), changed.clone()).await;
    assert_eq!(write(&owner, "approve", &original).await, 204);
    assert_eq!(write(&owner, "stale-confirm", &original).await, 409);
    let fresh = pair(&owner, MAIN.0).await;
    assert_eq!(fresh["approved"], false);
    assert_eq!(fresh["delegates_allowed"], false);
    let confirm = decision(&fresh, "confirm");
    assert_eq!(write(&owner, "new", &confirm).await, 204);
    assert_eq!(
        write(&owner, "old-grant", &decision(&approved, "grant")).await,
        409
    );
    assert_eq!(
        write(&owner, "old-disable", &decision(&old, "disable")).await,
        409
    );
    assert_eq!(
        write(&owner, "old-revoke", &decision(&old, "revoke")).await,
        409
    );
    let next = pair(&owner, MAIN.0).await;
    assert_eq!(next["approved"], true);
    assert_eq!(next["delegates_allowed"], false);
    let mut rotated = declarations();
    rotated.sources[0].binding_revision = Uuid::now_v7().to_string();
    f.report("rotate", rotated, changed).await;
    assert_eq!(
        write(&owner, "rotated", &decision(&next, "grant")).await,
        409
    );
    assert_eq!(f.eligible(MAIN.0).await, Eligibility::Unapproved);
}

#[tokio::test]
async fn fresh_registration_recognizes_only_the_matching_live_native_catalog() {
    let pool = testkit::db().await;
    let (mut f, _tx, _down) = Fixture::with_start_data(pool, catalog()).await;
    let owner = client(&f, true).as_owner();
    let disabled = client(&f, false).as_owner();
    let machine = f.scope().machine;
    let preview = async |http: &TestClient| {
        let response = http
            .send(
                Method::POST,
                "/api/v1/go-accounts/conversion/preview",
                None,
                Some(json!({"kind":"fresh","account":MAIN.1,"polling_machine_id":machine})),
            )
            .await;
        assert_eq!(response.status.as_u16(), 200);
        response.json::<Value>()
    };
    let blocked = |view: &Value, code: &str| {
        view["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["code"] == code)
    };
    assert!(blocked(&preview(&owner).await, "snapshot_missing"));
    let trial = reading_now(&f).await;
    assert!(blocked(&preview(&disabled).await, "catalog_missing"));
    let live = preview(&owner).await;
    assert_eq!(live["expected"]["launches"], json!([]));
    assert_eq!(live["expected"]["snapshot_attempt"], trial.attempt);
    assert_eq!(live["blockers"], json!([]));
    assert_eq!(live["status"], "ready");
    let view = inventory(&owner).await;
    let row = view["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account"] == MAIN.1)
        .unwrap();
    assert!(!blocked(row, "catalog_missing"));
    assert!(blocked(row, "pair_not_named"));
    assert_eq!(row["consumers"], json!([]));
    assert!(pair(&owner, MAIN.0).await["live_revision"].is_null());

    // Предпросмотр с нативным каталогом не переносится на хаб без этой возможности.
    let response = disabled
        .send(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            Some("native-preview-on-legacy"),
            Some(json!({
                "preview_id":live["preview_id"], "confirmation_id":live["confirmation_id"],
                "kind":"fresh", "account":MAIN.1, "expected":live["expected"]
            })),
        )
        .await;
    assert_eq!(response.status.as_u16(), 409);
    assert_eq!(
        response.json::<Value>()["error"]["details"]["detail"],
        "preview_changed"
    );
    assert!(pair(&owner, MAIN.0).await["live_revision"].is_null());

    // Соседний готовый профиль не заменяет исчезнувший каталог этой подписки.
    let mut other = catalog();
    other.entries.remove(0);
    f.report("only-pi", declarations(), other).await;
    assert!(blocked(&preview(&owner).await, "catalog_missing"));
}
