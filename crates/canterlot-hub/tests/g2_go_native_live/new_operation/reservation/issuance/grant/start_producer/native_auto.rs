//! Один Control и один Data для двух профилей с одной платной моделью.
use super::*;
use canterlot_hub::session_tools::routing;

const AUTO: &str = "/api/v1/conversations/go-native-auto";
const PAIR: &str = "/api/v1/go-accounts/native-pair";

async fn paired(pool: PgPool) -> (GrantFixture, TestClient) {
    let (worker, client, _, _) = paired_with(pool, &[CAPABILITY_INSTRUCTIONS_V1]).await;
    (worker, client)
}

pub(in super::super) async fn paired_with(
    pool: PgPool,
    caps: &[&str],
) -> (GrantFixture, TestClient, ApprovalReceipt, ApprovalReceipt) {
    paired_modes(pool, caps, false).await
}

pub(in super::super) async fn paired_modes(
    pool: PgPool,
    caps: &[&str],
    ask: bool,
) -> (GrantFixture, TestClient, ApprovalReceipt, ApprovalReceipt) {
    let mut g = GrantFixture::new(pool, caps, None, |_| {}).await;
    let f = &mut g.f;
    let mut report = free_report("opencode");
    report
        .harnesses
        .push(start_report("pi").harnesses.pop().unwrap());
    report
        .go_native_catalog
        .as_mut()
        .unwrap()
        .entries
        .push(entry(
            PI.0,
            "pi",
            1,
            PI.1,
            pb::GoCatalogState::Ready,
            vec![
                model(MODEL, &["low"], "low"),
                model(FREE_MODEL, &["low"], "low"),
            ],
        ));
    if ask {
        for harness in &mut report.harnesses {
            harness.permission_modes.push("ask".into());
        }
    }
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    activate(f).await;
    sqlx::query(
        "insert into quota_pair_lifecycle
        (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
        values($1,'opencode',$2,'named','fresh',clock_timestamp(),$3,$4)",
    )
    .bind(f.scope().owner)
    .bind(PI.1)
    .bind(Uuid::now_v7())
    .bind(f.scope().machine)
    .execute(&f.pool)
    .await
    .unwrap();
    let main = f.approve(MAIN.0).await;
    let pi = f.approve(PI.0).await;
    let policy: routing::Policy = serde_json::from_value(json!({
        "task_types":{"shared":{"title":"Synthetic route","isolated":false,"expected_minutes":35,
        "candidates":[{"harness":"pi","model":MODEL,"effort":"low"},
                      {"harness":"opencode","model":MODEL,"effort":"low"}]}},
        "providers":{"opencode":{"max_weekly_percent":100,"max_monthly_percent":100,"max_five_hour_percent":100}},
        "max_parallel":{(format!("opencode/{MODEL}")):1}
    })).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    let id = f.scope().owner;
    sqlx::query("update owners set spawn_whitelist=$2,spawn_whitelist_revision=1 where id=$1")
        .bind(id)
        .bind(json!([{"harness":"pi","model":MODEL},{"harness":"opencode","model":MODEL}]))
        .execute(&mut *tx)
        .await
        .unwrap();
    routing::save_policy(&mut tx, id, Some(&policy), None)
        .await
        .unwrap();
    canterlot_hub::go_policy::save_turn_cost_in_tx(&mut tx, id, 5, 0, f.now().await)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    (g, owner, main, pi)
}

pub(in super::super) async fn sample(f: &Fixture, account: &str, used: [u32; 3], blocked: bool) {
    let now = f.now().await;
    let poll = f.begin_at(account, now, now + TimeDelta::minutes(1)).await;
    let mut reply = success(&poll, now);
    let data = reply.success.as_mut().unwrap();
    data.rolling.as_mut().unwrap().percent = Some(used[0]);
    data.weekly.as_mut().unwrap().percent = Some(used[1]);
    data.monthly.as_mut().unwrap().percent = Some(used[2]);
    if blocked {
        data.monthly.as_mut().unwrap().status = pb::GoUsageWindowStatus::RateLimited as i32;
    }
    assert!(matches!(
        f.record(&reply, now).await,
        RecordedPollReply::Published { .. }
    ));
}

pub(in super::super) async fn pair(owner: &TestClient, account: &str) -> Value {
    let view: Value = owner
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await
        .json();
    view["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["usage_source"] == account)
        .unwrap()
        .clone()
}

pub(in super::super) async fn change(owner: &TestClient, row: &Value, action: &str) -> u16 {
    let revision = if action.starts_with("grant") {
        "live_revision"
    } else {
        "revision"
    };
    owner
        .send(
            Method::PUT,
            PAIR,
            Some(&Uuid::now_v7().to_string()),
            Some(json!({
                "action":action,"revision":row[revision].as_str().unwrap()
            })),
        )
        .await
        .status
        .as_u16()
}

pub(in super::super) async fn allow(owner: &TestClient, account: &str) {
    assert_eq!(
        change(owner, &pair(owner, account).await, "grant_owner_auto").await,
        204,
        "approved pair must support independent owner Auto consent"
    );
}

pub(in super::super) fn request_auto(f: &Fixture, harness: Option<&str>) -> Value {
    let mut body = json!({"kind":"native_auto","machine_id":f.scope().machine,"model":MODEL,
        "effort":"low","workdir":"/tmp/synthetic","permission_mode":"bypass"});
    if let Some(harness) = harness {
        body["harness"] = json!(harness)
    } else {
        body["task_type"] = json!("shared")
    }
    body
}

pub(in super::super) async fn auto(owner: &TestClient, key: &str, body: &Value) -> TestResponse {
    owner
        .send(Method::POST, AUTO, Some(key), Some(body.clone()))
        .await
}

async fn chosen(
    f: &mut Fixture,
    owner: &TestClient,
    key: &str,
    body: &Value,
    expected: &str,
) -> Value {
    let response = auto(owner, key, body).await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let receipt: Value = response.json();
    assert_eq!(receipt["label"], expected);
    assert_eq!(receipt["started"], false);
    assert!(!receipt["reason"].as_str().unwrap().is_empty());
    let id = serde_json::from_value(receipt["conversation_id"].clone()).unwrap();
    let end = marker(f, id);
    let [frame]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(start)) = frame.kind else {
        unreachable!()
    };
    let binding = start.binding.unwrap();
    assert_eq!(binding.usage_source, expected);
    assert_eq!(binding.harness, receipt["harness"].as_str().unwrap());
    assert_eq!(binding.model, body["model"].as_str().unwrap());
    assert_eq!(start.start.unwrap().effort, "low");
    let pinned: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations r
        join go_native_owner_approvals a on a.owner_id=r.owner_id and a.request_id=$2
        where r.conversation_id=$1 and r.start_anchor and r.authority_actor='owner'
          and r.authority_selection='auto' and r.authority_grant_id is null
          and (r.provenance #>> '{auto_selection,grant}')::uuid=a.owner_auto_grant_id)",
    )
    .bind(id)
    .bind(binding.approval_request_id.parse::<Uuid>().unwrap())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(pinned);
    assert_eq!(counts(f).await.5, 0);
    receipt
}

#[tokio::test]
async fn paired_manual_control_without_auto_consent() {
    let pool = testkit::db().await;
    let (mut g, owner) = paired(pool).await;
    let f = &mut g.f;
    sample(f, MAIN.1, [7; 3], false).await;
    sample(f, PI.1, [18; 3], false).await;
    let rows = inventory(&owner).await;
    for label in [PI.1, MAIN.1] {
        let row = rows
            .iter()
            .find(|row| row["label"] == label && row["model"] == MODEL && row["effort"] == "low")
            .unwrap();
        assert_eq!(row["status"], "measured");
        let result = post(&owner, label, &start_body(f, row)).await;
        assert_eq!(result.status.as_u16(), 201);
        let end = marker(f, Uuid::now_v7());
        let [frame]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
            .try_into()
            .unwrap();
        let Some(pb::command::Kind::GoNativeStart(body)) = frame.kind else {
            unreachable!()
        };
        assert_eq!(body.binding.unwrap().usage_source, label);
    }
    assert_eq!(counts(f).await, (2, 2, 2, 2, 2, 0, 0));
}

#[tokio::test]
async fn native_auto_requires_separate_consent_and_strict_request() {
    let pool = testkit::db().await;
    let (g, _) = paired(pool).await;
    let f = &g.f;
    let owner = client(f, ReleaseGates::RELEASE).as_owner();
    sample(f, MAIN.1, [7; 3], false).await;
    let request = request_auto(f, Some("opencode"));
    let refusal = auto(&owner, "denied", &request).await;
    assert_eq!(
        refusal.status.as_u16(),
        409,
        "native Auto must report no eligible pair"
    );
    assert_eq!(
        refusal.json::<Value>()["error"]["details"]["reason"],
        "go_policy_refused"
    );
    assert_eq!(refusal.json::<Value>()["error"]["code"], "invalid_state");
    assert_eq!(
        refusal.json::<Value>()["error"]["details"]["detail"],
        "native_auto_consent_required"
    );
    let initial = pair(&owner, MAIN.1).await;
    assert_eq!(initial["owner_auto_allowed"], false);
    assert_eq!(initial["delegate_auto_allowed"], false);
    assert_eq!(change(&owner, &initial, "grant").await, 204);
    assert_eq!(change(&owner, &initial, "grant_owner_auto").await, 409);
    let saved = pair(&owner, MAIN.1).await;
    assert_eq!(change(&owner, &saved, "grant_delegate_auto").await, 204);
    assert_eq!(
        auto(&owner, "denied-again", &request).await.status.as_u16(),
        409
    );
    let current = pair(&owner, MAIN.1).await;
    assert_eq!(current["delegate_auto_allowed"], true);
    assert_eq!(current["owner_auto_allowed"], false);
    let closed = client(f, ReleaseGates::tests_without_go_native_execution()).as_owner();
    assert_eq!(auto(&closed, "closed", &request).await.status.as_u16(), 409);
    assert_eq!(change(&closed, &current, "grant_owner_auto").await, 409);
    assert_eq!(
        change(
            &owner.clone().without_header("Cookie"),
            &current,
            "grant_owner_auto"
        )
        .await,
        401
    );
    allow(&owner, MAIN.1).await;
    for (field, value) in [
        ("account", MAIN.1),
        ("kind", "auto"),
        ("label", MAIN.1),
        ("task_type", "shared"),
        ("preset", "other"),
    ] {
        let mut bad = request.clone();
        bad[field] = json!(value);
        assert!(matches!(
            auto(&owner, field, &bad).await.status.as_u16(),
            400 | 422
        ));
    }
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn native_auto_ranks_once_across_harnesses_and_replays_original() {
    let pool = testkit::db().await;
    let (mut g, owner) = paired(pool).await;
    let f = &mut g.f;
    let route = request_auto(f, None);
    for label in [MAIN.1, PI.1] {
        allow(&owner, label).await;
    }
    sample(f, MAIN.1, [7; 3], false).await;
    sample(f, PI.1, [18; 3], false).await;
    let first = chosen(f, &owner, "first", &route, MAIN.1).await;
    let fixed = request_auto(f, Some("pi"));
    chosen(f, &owner, "fixed", &fixed, PI.1).await;
    sample(f, PI.1, [1; 3], false).await;
    chosen(f, &owner, "second", &route, PI.1).await;
    assert_eq!(auto(&owner, "first", &route).await.json::<Value>(), first);
    assert_eq!(auto(&owner, "first", &fixed).await.status.as_u16(), 409);
    sample(f, PI.1, [7; 3], false).await;
    chosen(f, &owner, "tie", &route, MAIN.1).await;
    let mut tx = f.pool.begin().await.unwrap();
    register(f, &mut tx, "opencode", f.now().await).await;
    tx.commit().await.unwrap();
    let busy = auto(&owner, "busy", &route).await;
    assert_eq!(busy.status.as_u16(), 201);
    assert_eq!(busy.json::<Value>()["label"], PI.1);
}

#[tokio::test]
async fn native_auto_paid_windows_and_free_without_measurement() {
    let pool = testkit::db().await;
    let (mut g, owner) = paired(pool).await;
    let f = &mut g.f;
    allow(&owner, MAIN.1).await;
    let paid = request_auto(f, Some("opencode"));
    let mut free = paid.clone();
    free["model"] = json!(FREE_MODEL);
    chosen(f, &owner, "free", &free, MAIN.1).await;
    assert_eq!(auto(&owner, "missing", &paid).await.status.as_u16(), 409);
    sample(f, MAIN.1, [1, 1, 1], true).await;
    assert_eq!(auto(&owner, "blocked", &paid).await.status.as_u16(), 409);
    sample(f, MAIN.1, [1, 90, 1], false).await;
    assert_eq!(auto(&owner, "reserve", &paid).await.status.as_u16(), 409);
    sample(f, MAIN.1, [1, 89, 1], false).await;
    chosen(f, &owner, "before-reserve", &paid, MAIN.1).await;
    sample(f, MAIN.1, [1, 1, 95], false).await;
    assert_eq!(auto(&owner, "cost", &paid).await.status.as_u16(), 409);
    sample(f, MAIN.1, [1, 1, 94], false).await;
    chosen(f, &owner, "one", &paid, MAIN.1).await;
    sqlx::query(
        "update go_usage_snapshots set hub_started_at=clock_timestamp()-interval '6 minutes'",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(auto(&owner, "stale", &paid).await.status.as_u16(), 409);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn native_auto_revocation_and_regrant_fence_pending_start() {
    use canterlot_hub::fault_injection::Point;
    let pool = testkit::db().await;
    let (mut g, owner) = paired(pool).await;
    let f = &mut g.f;
    allow(&owner, MAIN.1).await;
    let mut body = request_auto(f, Some("opencode"));
    body["model"] = json!(FREE_MODEL);
    let paused = f.hub.faults.pause_next(Point::BeforeNativeStartSend);
    let first = auto(&owner, "pending", &body).await;
    assert_eq!(first.status.as_u16(), 201);
    let release = timeout(WAIT, paused).await.unwrap().unwrap();
    let saved = pair(&owner, MAIN.1).await;
    assert_eq!(change(&owner, &saved, "revoke_owner_auto").await, 204);
    allow(&owner, MAIN.1).await;
    assert_eq!(change(&owner, &saved, "revoke_owner_auto").await, 409);
    release.send(()).unwrap();
    let replay = auto(&owner, "pending", &body).await;
    assert_eq!(replay.body, first.body);
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
async fn wait_owner_lock_chain(pool: &PgPool, holder: i32, second: i32) -> i32 {
    timeout(WAIT, async {
        loop {
            let rows: Vec<(i32, Vec<i32>, String)> = sqlx::query_as(
                "with recursive chain(pid) as (
                   select $1::integer
                   union
                   select a.pid from pg_stat_activity a join chain b
                     on b.pid=any(pg_blocking_pids(a.pid))
                    where a.datname=current_database() and a.wait_event_type='Lock'
                 )
                 select a.pid, pg_blocking_pids(a.pid), a.query
                   from chain join pg_stat_activity a using(pid)
                  where a.pid<>$1",
            )
            .bind(holder)
            .fetch_all(pool)
            .await
            .expect("owner lock chain query");
            let second_kept = rows.iter().any(|(pid, blockers, _)| {
                *pid == second && blockers.len() == 1 && blockers[0] == holder
            });
            let waiting_owner = rows.iter().find_map(|(pid, blockers, query)| {
                (*pid != second
                    && blockers.len() == 1
                    && blockers[0] == second
                    && query.contains("canterlot:attributes:"))
                .then_some(*pid)
            });
            if second_kept && let Some(pid) = waiting_owner {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first Control dequeue did not wait on the second create owner lock")
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn native_auto_second_create_holding_owner_lock_suppresses_first_dequeue() {
    use canterlot_hub::fault_injection::Point;

    let pool = testkit::db().await;
    let (mut g, owner, _, pi) = paired_with(pool, &[CAPABILITY_INSTRUCTIONS_V1]).await;
    let f = &mut g.f;
    for label in [PI.1, MAIN.1] {
        allow(&owner, label).await;
    }
    sample(f, PI.1, [1, 1, 94], false).await;
    sample(f, MAIN.1, [1, 1, 98], false).await;
    let body = request_auto(f, None);

    let paused = f.hub.faults.pause_next(Point::BeforeNativeStartSend);
    let first = auto(&owner, "dequeue-held-first", &body).await;
    assert_eq!(
        first.status.as_u16(),
        201,
        "first native Auto create: {}",
        String::from_utf8_lossy(&first.body)
    );
    let release = timeout(WAIT, paused)
        .await
        .expect("first Start did not reach the dequeue pause")
        .expect("dequeue pause sender dropped");
    let first_receipt = first.json::<Value>();

    // Отложенный триггер держит второй commit и его замок владельца,
    // пока тестовая транзакция удерживает advisory-замок.
    sqlx::raw_sql(
        "create function test_second_auto_commit() returns trigger language plpgsql as $$
           begin perform pg_advisory_xact_lock(741790); return new; end $$;
         create constraint trigger test_second_auto_commit after insert on idempotency_keys
           deferrable initially deferred for each row
           when (new.key = 'dequeue-held-second')
           execute function test_second_auto_commit();",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let mut holder = f.pool.begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("select pg_advisory_xact_lock(741790)")
        .execute(&mut *holder)
        .await
        .unwrap();

    let second = auto(&owner, "dequeue-held-second", &body);
    tokio::pin!(second);
    let second_pid = tokio::select! {
        pid = wait_blocking_query(&f.pool, holder_pid, "COMMIT") => pid,
        response = &mut second => panic!(
            "second native Auto create escaped the COMMIT boundary with status {}",
            response.status.as_u16()
        ),
    };
    assert_ne!(
        second_pid, holder_pid,
        "a different backend must hold the deferred commit"
    );

    release.send(()).unwrap();
    let first_waiter = wait_owner_lock_chain(&f.pool, holder_pid, second_pid).await;
    assert_ne!(
        first_waiter, second_pid,
        "the dequeue waiter must be distinct from the second create"
    );

    let end = marker(f, Uuid::now_v7());
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert!(
        starts(frames).is_empty(),
        "first Start must not be delivered while the second create holds the owner lock past dequeue timeout"
    );

    holder.commit().await.unwrap();
    let second = timeout(WAIT, second)
        .await
        .expect("second native Auto create did not finish after holder release");
    assert_eq!(
        second.status.as_u16(),
        201,
        "second native Auto create: {}",
        String::from_utf8_lossy(&second.body)
    );
    let second_receipt = second.json::<Value>();
    for (label, receipt) in [("first", &first_receipt), ("second", &second_receipt)] {
        assert_eq!(
            receipt["started"], false,
            "{label} receipt must not claim worker start"
        );
        assert_eq!(receipt["label"], PI.1, "{label} receipt label");
        assert_eq!(receipt["harness"], "pi", "{label} receipt harness");
        assert_eq!(receipt["model"], MODEL, "{label} receipt model");
        assert_eq!(receipt["effort"], "low", "{label} receipt effort");
        assert!(
            receipt["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{label} receipt reason"
        );
    }
    let first_conversation: Uuid =
        serde_json::from_value(first_receipt["conversation_id"].clone()).unwrap();
    let second_conversation: Uuid =
        serde_json::from_value(second_receipt["conversation_id"].clone()).unwrap();
    assert_ne!(
        first_conversation, second_conversation,
        "both receipts need distinct conversations"
    );

    let rows: Vec<(Uuid, Uuid, Uuid, Uuid, i64, i32, i32)> = sqlx::query_as(
        "select r.conversation_id,r.execution_id,r.command_id,r.operation_id,
                r.execution_generation,c.dispatch_attempt,i.dispatch_attempt
           from go_native_reservations r
           join commands c on c.id=r.command_id
           join go_native_transfer_intents i on i.command_id=r.command_id
          where r.owner_id=$1 and r.start_anchor
          order by r.conversation_id",
    )
    .bind(f.scope().owner)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "both creates must persist exactly one start reservation"
    );
    let mut identities = std::collections::HashMap::new();
    for &(
        conversation,
        execution,
        command,
        operation,
        generation,
        command_attempt,
        intent_attempt,
    ) in &rows
    {
        assert!(
            generation == 1 && command_attempt == 1 && intent_attempt == 1,
            "start for {conversation} must stay at generation 1 and dispatch attempt 1"
        );
        identities.insert(conversation, (execution, command, operation));
    }
    let first_identity = identities
        .remove(&first_conversation)
        .expect("first receipt needs a persisted start reservation");
    let second_identity = identities
        .remove(&second_conversation)
        .expect("second receipt needs a persisted start reservation");
    assert!(
        identities.is_empty(),
        "no extra auto start reservation may exist"
    );
    assert_ne!(
        first_identity, second_identity,
        "both starts need distinct execution, command and operation identities"
    );
    assert_ne!(first_identity.0, second_identity.0, "execution identities");
    assert_ne!(first_identity.1, second_identity.1, "command identities");
    assert_ne!(first_identity.2, second_identity.2, "operation identities");
    for (label, conversation) in [
        ("first", first_conversation),
        ("second", second_conversation),
    ] {
        let pinned: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_reservations r
              join go_native_owner_approvals a on a.owner_id=r.owner_id and a.request_id=$2
              where r.conversation_id=$1 and r.start_anchor and r.authority_actor='owner'
                and r.authority_selection='auto' and r.authority_grant_id is null
                and (r.provenance #>> '{auto_selection,grant}')::uuid=a.owner_auto_grant_id)",
        )
        .bind(conversation)
        .bind(pi.request_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(
            pinned,
            "{label} start must keep the original owner Auto grant"
        );
    }
    assert_eq!(
        counts(f).await,
        (2, 2, 2, 2, 2, 0, 0),
        "both starts must persist without any turn assignment before owner Input"
    );

    let (_, second_execution, _) = second_identity;
    let end = marker(f, second_execution);
    let frames = starts(drain_until_marker(&mut f.peer, end).await);
    let [start] = frames.as_slice() else {
        panic!(
            "exactly one authorized Start expected after holder release, got {}: {:?}",
            frames.len(),
            frames
                .iter()
                .map(|frame| frame.command_id.as_str())
                .collect::<Vec<_>>()
        );
    };
    assert_eq!(
        start.command_id,
        second_identity.1.to_string(),
        "second Start command identity"
    );
    assert_eq!(
        start.execution_id,
        second_identity.0.to_string(),
        "second Start execution identity"
    );
    assert_eq!(start.execution_generation, 1, "second Start generation");
    assert_eq!(start.dispatch_attempt, 1, "second Start dispatch attempt");
    let Some(pb::command::Kind::GoNativeStart(launch)) = &start.kind else {
        panic!("expected GoNativeStart on Control");
    };
    let binding = launch.binding.as_ref().expect("Start binding");
    assert_eq!(binding.usage_source, PI.1, "second Start usage source");
    assert_eq!(binding.harness, "pi", "second Start harness");
    assert_eq!(binding.model, MODEL, "second Start model");
    assert_eq!(
        binding.approval_request_id,
        pi.request_id.to_string(),
        "second Start approval"
    );
    let launch = launch.start.as_ref().expect("Start execution");
    assert_eq!(
        launch.conversation_id,
        second_conversation.to_string(),
        "second Start conversation"
    );
    assert_eq!(launch.effort, "low", "second Start effort");
}

#[tokio::test]
async fn native_auto_empty_starts_compete_only_at_first_input() {
    let pool = testkit::db().await;
    let (mut g, owner, _, pi) = paired_with(pool, &[CAPABILITY_INSTRUCTIONS_V1]).await;
    let f = &mut g.f;
    for label in [PI.1, MAIN.1] {
        allow(&owner, label).await;
    }
    sample(f, PI.1, [1, 1, 94], false).await;
    sample(f, MAIN.1, [1, 1, 98], false).await;
    let body = request_auto(f, None);
    #[cfg(feature = "fault-injection")]
    let paused = f
        .hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::BeforeNativeStartSend);
    let (first, second) = tokio::join!(auto(&owner, "one", &body), auto(&owner, "two", &body));
    #[cfg(feature = "fault-injection")]
    {
        // Оба создания уже подтверждены; теперь первая выдача снова
        // проходит проверку под свободным замком владельца.
        let release = timeout(WAIT, paused)
            .await
            .expect("first native Auto Start did not reach the dequeue gate")
            .expect("dequeue gate sender dropped");
        release.send(()).unwrap();
    }
    let receipts = [first, second].map(|response| {
        assert_eq!(
            response.status.as_u16(),
            201,
            "native Auto create: {}",
            String::from_utf8_lossy(&response.body)
        );
        let receipt: Value = response.json();
        assert_eq!(receipt["label"], PI.1);
        assert_eq!(receipt["started"], false);
        receipt
    });
    let [a, b] = [&receipts[0], &receipts[1]].map(|receipt| {
        format!(
            "/api/v1/conversations/{}/inputs",
            receipt["conversation_id"].as_str().unwrap()
        )
    });
    assert_ne!(a, b, "two starts must create distinct conversations");
    let receipt_conversations = [
        serde_json::from_value::<Uuid>(receipts[0]["conversation_id"].clone()).unwrap(),
        serde_json::from_value::<Uuid>(receipts[1]["conversation_id"].clone()).unwrap(),
    ];
    let end = marker(f, Uuid::now_v7());
    let frames = starts(drain_until_marker(&mut f.peer, end).await);
    assert_eq!(
        frames.len(),
        2,
        "exactly two native Starts required, got {:?}",
        frames
            .iter()
            .map(|frame| frame.command_id.as_str())
            .collect::<Vec<_>>()
    );
    let mut delivered = Vec::new();
    for frame in &frames {
        let Some(pb::command::Kind::GoNativeStart(body)) = &frame.kind else {
            panic!("expected GoNativeStart on authenticated Control");
        };
        let start = body.start.as_ref().expect("Start execution");
        let binding = body.binding.as_ref().expect("Start binding");
        let conversation: Uuid = start.conversation_id.parse().unwrap();
        let index = receipt_conversations
            .iter()
            .position(|id| *id == conversation)
            .unwrap_or_else(|| panic!("Start {conversation} has no matching HTTP receipt"));
        let receipt = &receipts[index];
        let stored: (Uuid, Uuid, Uuid, i64, i32, i32) = sqlx::query_as(
            "select r.execution_id,r.command_id,r.operation_id,r.execution_generation,
                    c.dispatch_attempt,i.dispatch_attempt
               from go_native_reservations r
               join commands c on c.id=r.command_id
               join go_native_transfer_intents i on i.command_id=r.command_id
              where r.conversation_id=$1 and r.start_anchor",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            frame.command_id,
            stored.1.to_string(),
            "Start command identity for {conversation}"
        );
        assert_eq!(
            frame.execution_id,
            stored.0.to_string(),
            "Start execution identity for {conversation}"
        );
        assert_eq!(
            start.conversation_id,
            conversation.to_string(),
            "Start conversation identity"
        );
        assert_eq!(
            start.effort,
            receipt["effort"].as_str().unwrap(),
            "Start effort for {conversation}"
        );
        assert_eq!(stored.3, 1, "Start generation for {conversation}");
        assert_eq!(frame.execution_generation, 1);
        assert_eq!(stored.4, 1, "stored command attempt for {conversation}");
        assert_eq!(stored.5, 1, "transfer intent attempt for {conversation}");
        assert_eq!(frame.dispatch_attempt, 1);
        assert_eq!(
            binding.usage_source,
            receipt["label"].as_str().unwrap(),
            "Start usage source for {conversation}"
        );
        assert_eq!(
            binding.harness,
            receipt["harness"].as_str().unwrap(),
            "Start harness for {conversation}"
        );
        assert_eq!(
            binding.model,
            receipt["model"].as_str().unwrap(),
            "Start model for {conversation}"
        );
        assert_eq!(
            binding.approval_request_id,
            pi.request_id.to_string(),
            "original approval for {conversation}"
        );
        let pinned: bool = sqlx::query_scalar(
            "select exists(select 1 from go_native_reservations r
              join go_native_owner_approvals a on a.owner_id=r.owner_id and a.request_id=$2
              where r.conversation_id=$1 and r.start_anchor and r.authority_actor='owner'
                and r.authority_selection='auto' and r.authority_grant_id is null
                and (r.provenance #>> '{auto_selection,grant}')::uuid=a.owner_auto_grant_id)",
        )
        .bind(conversation)
        .bind(pi.request_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(pinned, "original owner Auto grant for {conversation}");
        delivered.push((conversation, stored.1, stored.0, stored.2));
    }
    let mut delivered_conversations: Vec<Uuid> = delivered
        .iter()
        .map(|(conversation, _, _, _)| *conversation)
        .collect();
    let mut expected_conversations = receipt_conversations.to_vec();
    delivered_conversations.sort();
    expected_conversations.sort();
    assert_eq!(
        delivered_conversations, expected_conversations,
        "every receipt conversation must have exactly one exact Start"
    );
    assert_eq!(delivered.len(), 2);
    assert_ne!(
        delivered[0].1, delivered[1].1,
        "the two Start command identities must be distinct"
    );
    assert_ne!(
        delivered[0].2, delivered[1].2,
        "the two Start execution identities must be distinct"
    );
    assert_ne!(
        delivered[0].3, delivered[1].3,
        "the two Start operation identities must be distinct"
    );
    assert_eq!(
        counts(f).await,
        (2, 2, 2, 2, 2, 0, 0),
        "both empty starts persist without turn assignment before owner Input"
    );
    let journal = f.peer.journal.parse().unwrap();
    let stored = frames
        .iter()
        .map(|c| stored_body(&c.command_id, 1))
        .collect();
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::CjRecords(owner_input::batch(journal, stored))),
        })
        .await
        .unwrap();
    loop {
        if matches!(next_down(&mut f.peer).await.msg,
            Some(pb::control_down::Msg::CjAck(ack)) if ack.journal_id==f.peer.journal && ack.up_to_seq==2)
        {
            break;
        }
    }
    for start in frames {
        let sj = Uuid::now_v7();
        let launch = launch_body(start.execution_id.parse().unwrap());
        g.data_tx
            .as_ref()
            .unwrap()
            .send(pb::DataUp {
                msg: Some(pb::data_up::Msg::SjRecords(owner_input::batch(sj, launch))),
            })
            .await
            .unwrap();
        let ack = timeout(WAIT, g._data_down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(ack.msg,Some(pb::data_down::Msg::SjAck(ack)) if ack.journal_id==sj.to_string() && ack.up_to_seq==3)
        );
    }

    // Теперь другая пара свободна, но ни одно из сообщений не должно перейти на неё.
    sample(f, MAIN.1, [1; 3], false).await;
    let input = json!({"content":[{"type":"text","text":"Synthetic input"}],"device_id":"phone"});
    let (a, b) = tokio::join!(
        owner.send(Method::POST, &a, Some("input-a"), Some(input.clone())),
        owner.send(Method::POST, &b, Some("input-b"), Some(input.clone()))
    );
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort();
    assert_eq!(
        statuses,
        [201, 409],
        "first {:?}, second {:?}",
        a.json::<Value>(),
        b.json::<Value>()
    );
    let assignments: Vec<(String, String, bool)> = sqlx::query_as(
        "select a.account,r.authority_selection,(r.provenance #>> '{auto_selection,grant}')::uuid=(s.provenance #>> '{auto_selection,grant}')::uuid
           from quota_turn_assignments a join go_native_reservations r on r.command_id=a.turn_id
           join go_native_reservations s on r.execution_id=s.execution_id and s.start_anchor",
    )
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        assignments,
        vec![(PI.1.to_owned(), "auto".to_owned(), true)]
    );
}

pub(in super::super) async fn launch_auto(
    f: &mut Fixture,
    owner: &TestClient,
    harness: &str,
    model: &str,
) -> (Uuid, pb::Command) {
    allow(owner, MAIN.1).await;
    let mut body = request_auto(f, Some(harness));
    body["model"] = json!(model);
    let response = auto(owner, "launch-auto", &body).await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let id = serde_json::from_value(response.json::<Value>()["conversation_id"].clone()).unwrap();
    let end = marker(f, id);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    (id, start)
}

pub(in super::super) async fn assert_pin(pool: &PgPool, chat: Uuid, n: i64) {
    let count:i64=sqlx::query_scalar("select count(*) from go_native_reservations s
        join go_native_reservations r on r.conversation_id=s.conversation_id and r.binding=s.binding
         and (r.provenance #>> '{auto_selection,grant}')::uuid=(s.provenance #>> '{auto_selection,grant}')::uuid
         and r.provenance->'auto_selection'=s.provenance->'auto_selection'
         and r.authority_selection='auto' and r.authority_origin='direct' and r.authority_actor='owner'
        where s.start_anchor and s.execution_generation=1 and s.conversation_id=$1")
        .bind(chat).fetch_one(pool).await.unwrap();
    assert_eq!(count, n);
}

#[sqlx::test(migrations = false)]
async fn native_auto_upgrade_keeps_populated_explicit_authority(pool: PgPool) {
    use canterlot_hub::db::MIGRATOR;
    use sqlx::migrate::{MigrateError, Migrator};
    let old = Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 241)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let (g, receipt) = ready(pool.clone(), "pi").await;
    let f = &g.f;
    let binding = active_binding(f, &receipt).await;
    let grant = set_grant(f, &binding, 0).await;
    let mut tx = pool.begin().await.unwrap();
    let managed = canterlot_hub::go_policy::save_account_permissions_in_tx(
        &mut tx,
        f.scope().owner,
        MAIN.1,
        true,
        true,
        0,
        f.now().await,
    )
    .await
    .unwrap();
    assert!(managed.auto_enabled && managed.delegates_allowed);
    tx.commit().await.unwrap();
    let ticket = reserve(f, &request(f, receipt.request_id, "pi"))
        .await
        .unwrap();
    let conversation = ticket.conversation();
    let before: Value = sqlx::query_scalar(
        "select to_jsonb(r) from go_native_reservations r where conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(before["authority_selection"], "explicit");
    MIGRATOR.run(&pool).await.unwrap();
    assert!(matches!(
        old.run(&pool).await,
        Err(MigrateError::VersionMissing(242))
    ));
    let (after,no_auto):(Value,bool)=sqlx::query_as("select to_jsonb(r),(r.provenance #>> '{auto_selection,grant}')::uuid is null
        and a.owner_auto_grant_id is null and a.delegate_auto_grant_id is null and a.auto_revision=0 and a.delegation_grant_id=$2
        from go_native_reservations r join go_native_owner_approvals a on a.request_id=$3 where r.conversation_id=$1")
        .bind(conversation).bind(grant).bind(receipt.request_id).fetch_one(&pool).await.unwrap();
    assert_eq!(after, before);
    assert!(no_auto);
    let owner = client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
    assert_eq!(
        auto(&owner, "no-auto", &request_auto(f, Some("pi")))
            .await
            .status
            .as_u16(),
        409
    );
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn native_auto_respects_route_order_effort_level_and_whitelist() {
    let pool = testkit::db().await;
    let (mut g, owner) = paired(pool).await;
    let f = &mut g.f;
    for label in [MAIN.1, PI.1] {
        allow(&owner, label).await;
    }
    sample(f, MAIN.1, [7; 3], false).await;
    sample(f, PI.1, [18; 3], false).await;
    let policy:routing::Policy=serde_json::from_value(json!({"task_types":{"shared":{
        "title":"Synthetic route","isolated":false,"expected_minutes":17,
        "candidates":[{"harness":"pi","model":MODEL,"effort":"low","levels":["low"]},
        {"harness":"pi","model":FREE_MODEL,"effort":"low"},
        {"harness":"opencode","model":MODEL,"effort":"default","exclude_workdirs":["/tmp/restricted"]}]
    }}})).unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    routing::save_policy(&mut tx, f.scope().owner, Some(&policy), None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut body = request_auto(f, None);
    body["level"] = json!("low");
    let low = chosen(f, &owner, "low", &body, PI.1).await;
    assert_eq!(low["candidate_index"], 0);
    body.as_object_mut().unwrap().remove("effort");
    let result = auto(&owner, "policy-effort", &body).await;
    assert_eq!(result.status.as_u16(), 201);
    let receipt = result.json::<Value>();
    assert_eq!(receipt["label"], MAIN.1);
    assert_eq!(receipt["effort"], "default");
    assert_eq!(receipt["candidate_index"], 2);
    let end = marker(f, Uuid::now_v7());
    let [frame]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(start)) = frame.kind else {
        unreachable!()
    };
    assert_eq!(start.start.unwrap().effort, "default");
    let minutes:i64=sqlx::query_scalar("select (provenance->'auto_selection'->>'expected_minutes')::bigint from go_native_reservations where command_id=$1")
        .bind(frame.command_id.parse::<Uuid>().unwrap()).fetch_one(&f.pool).await.unwrap();
    assert_eq!(minutes, 17);
    body["model"] = json!(FREE_MODEL);
    assert_eq!(auto(&owner, "later", &body).await.status.as_u16(), 409);
    body["model"] = json!(MODEL);
    body["workdir"] = json!("/tmp/restricted/sub");
    chosen(f, &owner, "prefix", &body, PI.1).await;
    body["level"] = json!("high");
    assert_eq!(auto(&owner, "excluded", &body).await.status.as_u16(), 409);
    body["level"] = json!("low");
    body["workdir"] = json!("/tmp/synthetic");
    sqlx::query("update owners set spawn_whitelist='[]',spawn_whitelist_revision=spawn_whitelist_revision+1 where id=$1")
        .bind(f.scope().owner).execute(&f.pool).await.unwrap();
    assert_eq!(auto(&owner, "list", &body).await.status.as_u16(), 409);
    let manual = selected(f, &owner, "opencode").await;
    assert_eq!(post(&owner, "manual", &manual).await.status.as_u16(), 201);
}

#[tokio::test]
async fn native_auto_delegate_needs_both_original_grants() {
    let pool = testkit::db().await;
    let (g, _) = paired(pool).await;
    let f = &g.f;
    let owner = client(f, ReleaseGates::RELEASE).as_owner();
    sample(f, MAIN.1, [7; 3], false).await;
    let select = async || {
        testkit::native_auto_delegate_grants(
            &f.pool,
            &f.hub.registry,
            f.scope(),
            MODEL,
            "opencode",
            "low",
        )
        .await
        .unwrap()
    };
    allow(&owner, MAIN.1).await;
    assert_eq!(select().await, None);
    for action in ["grant", "revoke", "grant_delegate_auto"] {
        assert_eq!(
            change(&owner, &pair(&owner, MAIN.1).await, action).await,
            204
        );
        assert_eq!(select().await, None);
    }
    assert_eq!(
        change(&owner, &pair(&owner, MAIN.1).await, "grant").await,
        204
    );
    let (a, d) = select().await.unwrap();
    for action in ["revoke", "grant"] {
        assert_eq!(
            change(&owner, &pair(&owner, MAIN.1).await, action).await,
            204
        );
    }
    let (same, new) = select().await.unwrap();
    assert_eq!(a, same);
    assert_ne!(d, new);
    for action in ["revoke_delegate_auto", "grant_delegate_auto"] {
        assert_eq!(
            change(&owner, &pair(&owner, MAIN.1).await, action).await,
            204
        );
    }
    let (rotated, kept) = select().await.unwrap();
    assert_ne!(a, rotated);
    assert_eq!(new, kept);
    assert_eq!(pair(&owner, MAIN.1).await["owner_auto_allowed"], true);
}

#[tokio::test]
async fn native_auto_phone_preview_is_advisory_and_never_reserves() {
    let pool = testkit::db().await;
    let (mut worker, owner) = paired(pool).await;
    let f = &mut worker.f;
    for label in [MAIN.1, PI.1] {
        allow(&owner, label).await;
    }
    sample(f, MAIN.1, [7; 3], false).await;
    sample(f, PI.1, [18; 3], false).await;
    let request = request_auto(f, None);
    let response = owner
        .send(
            Method::POST,
            &format!("{AUTO}/preview"),
            None,
            Some(request.clone()),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let choice: Value = response.json();
    assert_eq!(choice["label"], MAIN.1);
    assert_eq!(choice["candidate_index"], 1);
    assert_eq!(choice["reason"], "highest_headroom");
    assert!(choice.get("conversation_id").is_none());
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    let rows = inventory(&owner).await;
    for label in [MAIN.1, PI.1] {
        assert!(rows.iter().any(|row| row["label"] == label
            && row["model"] == MODEL
            && row["owner_auto_allowed"] == true));
    }
    sample(f, PI.1, [1; 3], false).await;
    chosen(f, &owner, "start-after-preview", &request, PI.1).await;
}

#[tokio::test]
async fn native_auto_accepts_disabled_nudge_from_editor_but_never_discards_active_options() {
    let pool = testkit::db().await;
    let (mut worker, owner) = paired(pool).await;
    let f = &mut worker.f;
    allow(&owner, MAIN.1).await;
    sample(f, MAIN.1, [7; 3], false).await;
    for (field, value, expected) in [
        ("nudge", json!(true), 409),
        ("watchdog_minutes", json!(10), 409),
        ("nudge", json!(false), 200),
    ] {
        let policy: routing::Policy = serde_json::from_value(json!({
            "task_types":{"shared":{"title":"Synthetic route","isolated":false,
                "candidates":[{"harness":"opencode","model":MODEL,"effort":"low",(field):value}]}}
        }))
        .unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        routing::save_policy(&mut tx, f.scope().owner, Some(&policy), None)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let response = owner
            .send(
                Method::POST,
                "/api/v1/conversations/go-native-auto/preview",
                None,
                Some(request_auto(f, None)),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            expected,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        if expected == 200 {
            assert_eq!(response.json::<Value>()["label"], MAIN.1);
        } else {
            assert_eq!(
                response.json::<Value>()["error"]["details"]["detail"],
                "native_route_unsupported"
            );
        }
    }
    assert_eq!(counts(f).await.2, 0);
}
