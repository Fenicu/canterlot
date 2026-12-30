use super::http::native_auto as paired;
use super::*;
use canterlot_hub::{
    schedules::{self, ClaimedRun, RunState, Schedule, ScheduleRun, admission::admit},
    session_tools::routing,
};

const PROMPT: &str = "Synthetic scheduled task";

async fn configure(f: &Fixture, harness: &str, model: &str) -> (TestClient, Value) {
    let owner = f.scope().owner;
    let policy: routing::Policy = serde_json::from_value(json!({
        "task_types": {"fixed": {
            "title": "Synthetic schedule",
            "isolated": false,
            "candidates": [{"harness":harness,"model":model,"effort":"low"}]
        }},
        "providers": {"opencode": {
            "max_five_hour_percent":100, "max_weekly_percent":100, "max_monthly_percent":100
        }}
    }))
    .unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("update owners set spawn_whitelist=$2,spawn_whitelist_revision=1 where id=$1")
        .bind(owner)
        .bind(json!([{"harness":harness,"model":model}]))
        .execute(&mut *tx)
        .await
        .unwrap();
    routing::save_policy(&mut tx, owner, Some(&policy), None)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_with_go_native_execution();
    let client = TestClient::in_process(router(app)).as_owner();
    let inventory = http::inventory(&client).await;
    let choice = http::model_choice(&inventory, model);
    assert_eq!(choice["harness"], harness);
    assert_eq!(
        choice["status"],
        if model == MODEL {
            "measured"
        } else {
            "known_free"
        }
    );
    assert!(choice["revision"].is_string());

    // Срабатывание в будущем заберёт только наш тик, фоновый планировщик его не видит.
    let cron = (f.now().await + TimeDelta::hours(12))
        .format("0 %H * * *")
        .to_string();
    let body = json!({
        "name":"Synthetic schedule", "cron":cron, "timezone":"UTC",
        "target":{"kind":"new_session", "machine_id":f.scope().machine,
                  "workdir":"/tmp/synthetic", "route":{"task_type":"fixed"}, "permission_mode":"bypass"},
        "go_intent":{"kind":"explicit","account":MAIN.1}, "prompt":PROMPT
    });
    (client, body)
}

async fn save(f: &Fixture, harness: &str, model: &str) -> Schedule {
    let (client, body) = configure(f, harness, model).await;
    let response = client
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("schedule-native"),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    response.json()
}

async fn fire(f: &Fixture, schedule: &Schedule) -> (ClaimedRun, ScheduleRun) {
    let mut tx = f.pool.begin().await.unwrap();
    let [claimed]: [ClaimedRun; 1] = schedules::claim_due(&mut tx, schedule.next_fire_at, 32)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(claimed.schedule.id, schedule.id);
    if serde_json::to_value(&schedule.go_intent).unwrap() == json!({"kind":"native_auto"}) {
        assert!(claimed.schedule.go_account.is_none());
        assert_eq!(claimed.schedule.go_intent, schedule.go_intent);
    } else {
        assert_eq!(claimed.schedule.go_account.as_deref(), Some(MAIN.1));
    }
    assert!(!claimed.run.manual && !claimed.run.run_anyway);
    let scheduler = &f.hub.app().scheduler;
    admit(scheduler, claimed.clone()).await;
    // Повтор той же заявки после фиксации не должен получить второй билет.
    admit(scheduler, claimed.clone()).await;
    let mut conn = f.pool.acquire().await.unwrap();
    let run = schedules::get_run(&mut conn, f.scope().owner, claimed.run.id)
        .await
        .unwrap()
        .unwrap();
    (claimed, run)
}

async fn scheduled_turn(pool: PgPool, harness: &str, pricing: pb::GoPricing) {
    let (mut worker, receipt, model) = if pricing == pb::GoPricing::Free {
        let worker = http::free_fixture(pool, harness).await;
        activate(&worker.f).await;
        let receipt = worker.f.approve(MAIN.0).await;
        (worker, receipt, http::FREE_MODEL)
    } else {
        let (worker, receipt) = ready(pool, harness).await;
        (worker, receipt, MODEL)
    };
    let f = &mut worker.f;
    let schedule = save(f, harness, model).await;
    let mut expected = active_binding(f, &receipt).await;
    expected.model = model.into();
    expected.pricing = pricing as i32;
    let mut tx = f.pool.begin().await.unwrap();
    let decision = native(f, &mut tx, &expected).await;
    assert!(
        matches!(
            (pricing, &decision),
            (pb::GoPricing::Free, Decision::Free(_)) | (pb::GoPricing::Paid, Decision::Paid { .. })
        ),
        "native operation control: {decision:?}"
    );
    tx.rollback().await.unwrap();
    Box::pin(check_turn(
        worker,
        schedule,
        expected,
        "/tmp/synthetic",
        "bypass",
    ))
    .await;
}

async fn check_turn(
    mut worker: GrantFixture,
    schedule: Schedule,
    expected: pb::GoNativeExecutionBinding,
    workdir: &str,
    mode: &str,
) {
    let f = &mut worker.f;
    let harness = &expected.harness;
    let pricing = expected.pricing();
    let billing = if pricing == pb::GoPricing::Free {
        "free"
    } else {
        "paid"
    };
    let (claim, run) = fire(f, &schedule).await;
    assert_eq!(
        run.state,
        RunState::Started,
        "eligible {harness} {billing} schedule: {}",
        run.detail
    );
    let conversation = run.session_id.unwrap();
    let end = marker(f, conversation);
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    let [start]: [pb::Command; 1] = starts(frames).try_into().expect("one scheduled Start");
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        unreachable!()
    };
    assert_eq!(body.binding.as_ref(), Some(&expected));
    if serde_json::to_value(&schedule.go_intent).unwrap() == json!({"kind":"native_auto"}) {
        assert_eq!(run.detail["go"]["intent"], "native_auto");
        assert_eq!(run.detail["go"]["account"], expected.usage_source);
        assert!(run.detail["go"]["reason"].is_string());
        // После выдачи Start изменение прав другого профиля не лишает победителя задания.
        let other = if expected.usage_source == PI.1 {
            MAIN.1
        } else {
            PI.1
        };
        let owner = http::client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
        if paired::pair(&owner, other).await["owner_auto_allowed"] == true {
            assert_eq!(
                paired::change(
                    &owner,
                    &paired::pair(&owner, other).await,
                    "revoke_owner_auto"
                )
                .await,
                204
            );
        }
    }
    let options = body.start.as_ref().unwrap();
    assert_eq!(options.conversation_id, conversation.to_string());
    assert_eq!(options.permission_mode, mode);
    assert_eq!(options.workdir, workdir);
    assert_eq!(options.effort, "low");
    assert!(
        !start
            .encode_to_vec()
            .windows(PROMPT.len())
            .any(|part| part == PROMPT.as_bytes())
    );
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    let start_operation = sqlx::query_scalar(
        "select operation_id from go_native_reservations where conversation_id=$1 and start_anchor",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut native = OwnerInput {
        worker,
        conversation,
        execution: start.execution_id.parse().unwrap(),
        start_operation,
        start,
    };
    assert_eq!(native.counts().await, (0, 0, 0, 0, 0));
    native.establish().await;
    let command = native.deliver().await.command.unwrap();
    let Some(pb::command::Kind::GoNativeInput(body)) = &command.kind else {
        panic!("scheduled prompt requires protected delivery");
    };
    assert_eq!(body.binding.as_ref(), Some(&expected));
    assert_eq!(command.execution_id, native.start.execution_id);
    let input = body.input.as_ref().unwrap();
    assert!(!input.direct_owner_input);
    assert_eq!(input.conversation_id, conversation.to_string());
    assert!(matches!(input.content.as_slice(), [block]
        if matches!(&block.block, Some(pb::content_block::Block::Text(text)) if text.text == PROMPT)));
    delegate::finish_input(&mut native, &command.command_id, 2, 3).await;
    let f = &native.worker.f;
    admit(&f.hub.app().scheduler, claim).await;
    let saved: Value = sqlx::query_scalar(
        "select jsonb_build_array(i.state,i.direct_owner_input,r.authority_actor,r.authority_origin,
                   r.authority_grant_id,t.connection_id,a.billing,a.state,a.completion_seq)
          from inputs i join go_native_reservations r using(command_id)
          join go_native_transfer_intents t using(command_id)
          join quota_turn_assignments a on a.turn_id=i.command_id
          join schedule_runs s on s.session_id=i.conversation_id and s.input_id=i.id
          where s.id=$1 and i.command_id=$2 and r.owner_id=$3",
    )
    .bind(run.id)
    .bind(command.command_id.parse::<Uuid>().unwrap())
    .bind(f.scope().owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        saved,
        json!([
            "accepted",
            false,
            "owner",
            "schedule",
            null,
            f.scope().control,
            billing,
            "completed",
            (pricing == pb::GoPricing::Paid).then_some(1)
        ])
    );
    assert_eq!(counts(f).await, (1, 1, 1, 2, 2, 1, 0));
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn explicit_schedule_paid_pi() {
    scheduled_turn(testkit::db().await, "pi", pb::GoPricing::Paid).await;
}

#[tokio::test]
async fn explicit_schedule_paid_opencode() {
    scheduled_turn(testkit::db().await, "opencode", pb::GoPricing::Paid).await;
}

#[tokio::test]
async fn explicit_schedule_free_pi() {
    scheduled_turn(testkit::db().await, "pi", pb::GoPricing::Free).await;
}

#[tokio::test]
async fn explicit_schedule_free_opencode() {
    scheduled_turn(testkit::db().await, "opencode", pb::GoPricing::Free).await;
}

async fn schedule_row(f: &Fixture, id: Uuid) -> Value {
    sqlx::query_scalar("select to_jsonb(s) from schedules s where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn edit_binding(pool: PgPool, harness: &str, field: &str, value: &str, reselect: bool) {
    let mut worker = GrantFixture::new(pool, &[CAPABILITY_INSTRUCTIONS_V1], None, |_| {}).await;
    let f = &mut worker.f;
    let mut report = start_report(harness);
    report
        .harnesses
        .last_mut()
        .unwrap()
        .permission_modes
        .push("ask".into());
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    activate(f).await;
    let receipt = f.approve(MAIN.0).await;
    reading_now(f).await;
    let expected = active_binding(f, &receipt).await;
    let (client, body) = configure(f, harness, MODEL).await;
    let response = client
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("create"),
            Some(body),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let schedule: Schedule = response.json();
    let path = format!("/api/v1/schedules/{}", schedule.id);
    let before = schedule_row(f, schedule.id).await;
    assert_eq!(before["go_native_choice"]["mode"], "bypass");
    assert_eq!(before["go_native_choice"]["workdir"], "/tmp/synthetic");

    let mut patch =
        json!({"base_revision": schedule.revision, "target":schedule.target, "name":"Edited"});
    patch["target"][field] = json!(value);
    let response = client
        .send(Method::PATCH, &path, Some("edit"), Some(patch.clone()))
        .await;
    if response.status.as_u16() == 200 {
        let (_, run) = fire(f, &response.json()).await;
        panic!(
            "omitted intent accepted changed {field}, run {:?}: {}",
            run.state, run.detail
        );
    }
    assert_eq!(response.status.as_u16(), 422);
    let error = response.json::<Value>();
    assert_eq!(error["error"]["code"], "schedule_invalid");
    assert_eq!(error["error"]["details"]["field"], "go_intent");
    assert_eq!(schedule_row(f, schedule.id).await, before);
    if !reselect {
        return Box::pin(check_turn(
            worker,
            schedule,
            expected,
            "/tmp/synthetic",
            "bypass",
        ))
        .await;
    }

    // Редактор после отказа повторяет запрос с тем же ключом и ревизией.
    patch["go_intent"] = json!({"kind":"explicit","account":MAIN.1});
    let response = client
        .send(Method::PATCH, &path, Some("edit"), Some(patch.clone()))
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let edited: Schedule = response.json();
    assert_eq!(edited.revision, schedule.revision + 1);
    assert_eq!(json!(edited.target), patch["target"]);
    assert_eq!(
        client
            .send(Method::PATCH, &path, Some("stale"), Some(patch.clone()))
            .await
            .status
            .as_u16(),
        409
    );
    Box::pin(check_turn(
        worker,
        edited,
        expected,
        patch["target"]["workdir"].as_str().unwrap(),
        patch["target"]["permission_mode"].as_str().unwrap(),
    ))
    .await;
}

#[tokio::test]
async fn explicit_schedule_edit_workdir_refusal_preserves_pi_turn() {
    edit_binding(testkit::db().await, "pi", "workdir", "/tmp/other", false).await;
}

#[tokio::test]
async fn explicit_schedule_edit_mode_refusal_preserves_opencode_turn() {
    edit_binding(
        testkit::db().await,
        "opencode",
        "permission_mode",
        "ask",
        false,
    )
    .await;
}

#[tokio::test]
async fn explicit_schedule_edit_workdir_reselects_opencode_turn() {
    edit_binding(
        testkit::db().await,
        "opencode",
        "workdir",
        "/tmp/other",
        true,
    )
    .await;
}

#[tokio::test]
async fn explicit_schedule_edit_mode_reselects_pi_turn() {
    edit_binding(testkit::db().await, "pi", "permission_mode", "ask", true).await;
}

#[tokio::test]
async fn explicit_schedule_cosmetic_patch_keeps_choice_without_native_registry() {
    let (worker, _) = ready(testkit::db().await, "pi").await;
    let f = &worker.f;
    let schedule = save(f, "pi", MODEL).await;
    let before = schedule_row(f, schedule.id).await;
    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_without_go_native_execution();
    let client = TestClient::in_process(router(app)).as_owner();
    let mut target = json!(schedule.target);
    target["permission_mode"] = Value::Null;
    target["preset"] = json!("clean");
    let path = format!("/api/v1/schedules/{}", schedule.id);
    let patch = json!({
        "base_revision":schedule.revision, "name":"Renamed", "cron":"15 6 * * *", "target":target
    });
    let response = client
        .send(Method::PATCH, &path, Some("rename"), Some(patch))
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let after = schedule_row(f, schedule.id).await;
    assert_eq!(after["name"], "Renamed");
    assert_eq!(after["cron"], "15 6 * * *");
    assert_eq!(after["go_native_choice"], before["go_native_choice"]);
}

async fn refused(f: &mut Fixture, schedule: &Schedule) {
    let (_, run) = fire(f, schedule).await;
    assert!(
        matches!(
            run.state,
            RunState::Failed | RunState::SkippedChanged | RunState::SkippedLimits
        ),
        "{}",
        run.detail
    );
    assert!(run.session_id.is_none() && run.input_id.is_none());
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
    let end = marker(f, Uuid::now_v7());
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert!(starts(frames).is_empty());
}

#[tokio::test]
async fn explicit_schedule_agent_without_grant_cannot_use_owner_approval() {
    let pool = testkit::db().await;
    let (mut worker, _) = ready(pool, "pi").await;
    let f = &mut worker.f;
    let schedule = save(f, "pi", MODEL).await;
    // Воспроизводим сохранённое происхождение после одобрения карточки.
    sqlx::query(
        "update schedules set agent_origin=true,agent_origin_harness='pi',
                 agent_origin_mode='bypass',agent_origin_machine_id=$2 where id=$1",
    )
    .bind(schedule.id)
    .bind(f.scope().machine)
    .execute(&f.pool)
    .await
    .unwrap();
    refused(f, &schedule).await;
}

#[tokio::test]
async fn explicit_schedule_same_label_new_approval_cannot_inherit_choice() {
    let pool = testkit::db().await;
    let (mut worker, old) = ready(pool, "opencode").await;
    let f = &mut worker.f;
    let schedule = save(f, "opencode", MODEL).await;
    let mut report = start_report("opencode");
    report.go_native_catalog.as_mut().unwrap().entries[0].native_revision =
        Uuid::now_v7().to_string();
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    let new = f.approve(MAIN.0).await;
    assert_ne!(old.request_id, new.request_id);
    reading_now(f).await;
    assert!(proves(f, &active_binding(f, &new).await).await);
    refused(f, &schedule).await;
}

#[tokio::test]
async fn explicit_schedule_paid_reserve_blocks_launch() {
    let pool = testkit::db().await;
    let (mut worker, receipt) = ready(pool, "pi").await;
    let f = &mut worker.f;
    let schedule = save(f, "pi", MODEL).await;
    let binding = active_binding(f, &receipt).await;
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::query("update provider_limits set weekly_reserve_active=true where provider='opencode' and account=$1")
        .bind(MAIN.1).execute(&mut *tx).await.unwrap();
    assert!(matches!(
        native(f, &mut tx, &binding).await,
        Decision::Denied(Denial::ReserveActive)
    ));
    tx.commit().await.unwrap();
    refused(f, &schedule).await;
}

async fn agent_choice(pool: PgPool) -> (GrantFixture, Schedule, Uuid, ApprovalReceipt) {
    proposed_choice(pool, false).await
}

async fn proposed_choice(
    pool: PgPool,
    auto: bool,
) -> (GrantFixture, Schedule, Uuid, ApprovalReceipt) {
    let mut worker = GrantFixture::new(
        pool,
        &[
            CAPABILITY_INSTRUCTIONS_V1,
            canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1,
            canterlot_hub::memory::CAPABILITY_MEMORY_SCOPE_V1,
        ],
        None,
        |_| {},
    )
    .await;
    let f = &mut worker.f;
    let mut report = start_report("pi");
    report
        .harnesses
        .last_mut()
        .unwrap()
        .permission_modes
        .push("ask".into());
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    activate(f).await;
    let receipt = f.approve(MAIN.0).await;
    reading_now(f).await;
    let binding = active_binding(f, &receipt).await;
    let grant = set_grant(f, &binding, 0).await;
    let (parent, execution) = target(f, &binding).await;
    sqlx::query(
        "update conversations set permission_mode='ask', memory_domain='personal' where id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&f.pool)
        .await
        .unwrap();
    let (client, mut after) = configure(f, "pi", MODEL).await;
    after["target"]["permission_mode"] = json!("ask");
    after["enabled"] = json!(true);
    if auto {
        assert_eq!(
            paired::change(
                &client,
                &paired::pair(&client, MAIN.1).await,
                "grant_delegate_auto"
            )
            .await,
            204
        );
        after["go_intent"] = json!({"kind":"native_auto"});
        let mut contradictory = after.clone();
        contradictory["go_account"] = json!(MAIN.1);
        let invalid = delegate::agent_call(
            f,
            execution,
            Uuid::now_v7(),
            "settings.propose",
            &json!({
                "setting":"schedule","after":contradictory,"reason":"scheduled check","base_revision":0
            }),
        )
        .await;
        assert_eq!(invalid.error_code, "invalid_arguments");
    }
    let schedule = approve_schedule(f, &client, parent, execution, after).await;
    (worker, schedule, grant, receipt)
}

async fn approve_schedule(
    f: &Fixture,
    client: &TestClient,
    parent: Uuid,
    execution: Uuid,
    after: Value,
) -> Schedule {
    let response = delegate::agent_call(
        f,
        execution,
        Uuid::now_v7(),
        "settings.propose",
        &json!({
            "setting":"schedule","after":after,"reason":"scheduled check","base_revision":0
        }),
    )
    .await;
    assert!(
        response.error_code.is_empty(),
        "schedule proposal: {} {}",
        response.error_code,
        response.error_message
    );
    let answer: Value = serde_json::from_str(&response.result_json).unwrap();
    let request: Uuid = serde_json::from_value(answer["request_id"].clone()).unwrap();
    let approved = client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{parent}/requests/{request}/decision"),
            Some("allow-schedule"),
            Some(json!({"kind":"permission","behavior":"allow","message":null})),
        )
        .await;
    assert_eq!(approved.status.as_u16(), 200);
    f.hub.app().scheduler.tick(f.now().await).await.unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    // Фоновый тик тоже разбужен решением. Если он успел забрать задание,
    // наш тик пропускает заблокированную строку. Ждём фиксацию победителя.
    let job: (String, Option<Value>) = sqlx::query_as(
        "select state,result from scheduled_jobs where conversation_id=$1
           and payload->>'action'='settings_change' and payload->>'request_id'=$2 for update",
    )
    .bind(parent)
    .bind(request.to_string())
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    if state != "decision_applied" {
        let detail:Vec<String>=sqlx::query_scalar("select payload->>'text' from scheduled_jobs where conversation_id=$1 and payload->>'action'='note'")
            .bind(parent).fetch_all(&mut *conn).await.unwrap();
        panic!("decision {state}, job {job:?}, notes {detail:?}");
    }
    let schedule_id =
        sqlx::query_scalar("select id from schedules where owner_id=$1 and agent_origin")
            .bind(f.scope().owner)
            .fetch_one(&mut *conn)
            .await
            .expect("approved agent schedule");
    schedules::get(&mut conn, f.scope().owner, schedule_id)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn explicit_schedule_agent_preserves_grant_and_occurrence() {
    check_agent_choice(agent_choice(testkit::db().await).await, MAIN.0).await;
}

#[tokio::test]
async fn native_auto_schedule_agent_preserves_grant_and_occurrence() {
    let pool = testkit::db().await;
    check_agent_choice(proposed_choice(pool, true).await, MAIN.0).await;
}

async fn check_agent_choice(
    (mut worker, schedule, grant, receipt): (GrantFixture, Schedule, Uuid, ApprovalReceipt),
    profile: &str,
) {
    let f = &mut worker.f;
    let expected = binding_for_profile(f, &receipt, profile).await;
    let (claim, run) = fire(f, &schedule).await;
    assert_eq!(run.state, RunState::Started, "{}", run.detail);
    let conversation = run.session_id.unwrap();
    let end = marker(f, conversation);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        unreachable!()
    };
    assert_eq!(body.binding.as_ref(), Some(&expected));
    assert_eq!(body.start.as_ref().unwrap().permission_mode, "ask");
    assert_eq!(counts(f).await, (2, 2, 1, 1, 1, 0, 0));
    let mut native = OwnerInput {
        worker,
        conversation,
        execution: start.execution_id.parse().unwrap(),
        start_operation: run.id,
        start,
    };
    native.establish().await;
    let command = native.deliver().await.command.unwrap();
    let Some(pb::command::Kind::GoNativeInput(body)) = &command.kind else {
        panic!("protected schedule input required")
    };
    assert_eq!(body.binding.as_ref(), Some(&expected));
    let input = body.input.as_ref().unwrap();
    assert!(!input.direct_owner_input);
    assert!(matches!(input.content.as_slice(), [block]
        if matches!(&block.block, Some(pb::content_block::Block::Text(text)) if text.text == PROMPT)));
    delegate::finish_input(&mut native, &command.command_id, 2, 3).await;
    let f = &native.worker.f;
    admit(&f.hub.app().scheduler, claim).await;
    let records:i64=sqlx::query_scalar(
        "select count(*) from go_native_reservations r join conversations c on c.id=r.conversation_id
         where r.conversation_id=$1 and c.parent_conversation_id is null and r.authority_actor='delegate'
           and r.authority_origin='schedule' and r.authority_initiator=$2 and r.authority_grant_id=$3")
        .bind(conversation).bind(run.id).bind(grant).fetch_one(&f.pool).await.unwrap();
    assert_eq!(records, 2);
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn explicit_schedule_agent_regrant_requires_reselection() {
    let (mut worker, schedule, grant, receipt) = agent_choice(testkit::db().await).await;
    let f = &mut worker.f;
    replace_grant(f, grant, &receipt).await;
    let (_, run) = fire(f, &schedule).await;
    assert!(run.session_id.is_none());
    assert_eq!(counts(f).await, (1, 1, 0, 0, 0, 0, 0));
}

async fn replace_grant(f: &Fixture, grant: Uuid, receipt: &ApprovalReceipt) {
    let mut tx = f.pool.begin().await.unwrap();
    testkit::revoke_native_delegation_in_tx(
        &mut tx,
        testkit::DelegationChange {
            owner: f.scope().owner,
            approval_id: receipt.request_id,
            expected_revision: 1,
        },
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    let replacement = set_grant(f, &active_binding(f, receipt).await, 2).await;
    assert_ne!(replacement, grant);
}

#[tokio::test]
async fn explicit_schedule_historical_label_cannot_acquire_native_authority() {
    let (mut worker, _) = ready(testkit::db().await, "pi").await;
    let f = &mut worker.f;
    let schedule = save(f, "pi", MODEL).await;
    sqlx::query("update schedules set go_native_choice=null where id=$1")
        .bind(schedule.id)
        .execute(&f.pool)
        .await
        .unwrap();
    refused(f, &schedule).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_schedule_agent_replacement_at_delivery_refuses_input() {
    use canterlot_hub::fault_injection::Point;
    let (mut worker, schedule, grant, receipt) = agent_choice(testkit::db().await).await;
    let f = &mut worker.f;
    let (_, run) = fire(f, &schedule).await;
    assert_eq!(run.state, RunState::Started, "{}", run.detail);
    let conversation = run.session_id.unwrap();
    let end = marker(f, conversation);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let mut native = OwnerInput {
        worker,
        conversation,
        execution: start.execution_id.parse().unwrap(),
        start_operation: run.id,
        start,
    };
    native.establish().await;
    let probe = native.probe().await;
    let paused = native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    native.ready(&probe).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let f = &mut native.worker.f;
    replace_grant(f, grant, &receipt).await;
    let end = marker(f, conversation);
    resume.send(()).unwrap();
    assert!(
        drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    let original:i64=sqlx::query_scalar("select count(*) from go_native_reservations
        where conversation_id=$1 and authority_origin='schedule' and authority_initiator=$2 and authority_grant_id=$3")
        .bind(conversation).bind(run.id).bind(grant).fetch_one(&f.pool).await.unwrap();
    assert_eq!(original, 2);
    native.assert_no_input_frame().await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_schedule_deleted_before_delivery_preserves_evidence_until_purge() {
    let (worker, _) = ready(testkit::db().await, "pi").await;
    let schedule = save(&worker.f, "pi", MODEL).await;
    deleted_before_delivery(worker, schedule).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn native_auto_schedule_purge_preserves_only_issued_evidence() {
    let pool = testkit::db().await;
    let (worker, _, schedule, _) = auto_schedule(pool).await;
    deleted_before_delivery(worker, schedule).await;
}

#[cfg(feature = "fault-injection")]
async fn deleted_before_delivery(mut worker: GrantFixture, schedule: Schedule) {
    use canterlot_hub::{deletion, fault_injection::Point};
    let f = &mut worker.f;
    let (_, run) = fire(f, &schedule).await;
    assert_eq!(run.state, RunState::Started, "{}", run.detail);
    let conversation = run.session_id.unwrap();
    let end = marker(f, conversation);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let mut native = OwnerInput {
        worker,
        conversation,
        execution: start.execution_id.parse().unwrap(),
        start_operation: run.id,
        start,
    };
    native.establish().await;
    let probe = native.probe().await;
    let paused = native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    native.ready(&probe).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let f = &mut native.worker.f;
    let owner = f.scope().owner;
    schedules::delete(
        &f.pool,
        owner,
        schedule.id,
        "remove-schedule",
        schedule.revision,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let end = marker(f, conversation);
    resume.send(()).unwrap();
    assert!(
        drain_until_marker(&mut f.peer, end)
            .await
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert_eq!(counts(f).await, (1, 1, 1, 2, 2, 1, 0));
    sqlx::query(
        "update executions set state='stopped',outcome='user_stop' where conversation_id=$1",
    )
    .bind(conversation)
    .execute(&f.pool)
    .await
    .unwrap();
    deletion::trash(
        &f.pool,
        owner,
        conversation,
        "trash-scheduled",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    deletion::purge(
        &f.pool,
        f.hub.app().blobs.as_ref(),
        owner,
        conversation,
        f.now().await,
        "purge-scheduled",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn explicit_schedule_fixed_route_duration_is_pinned() {
    let (mut worker, _) = ready(testkit::db().await, "pi").await;
    let f = &mut worker.f;
    let (client, body) = configure(f, "pi", MODEL).await;
    let mut conn = f.pool.acquire().await.unwrap();
    let (mut policy, revision) = routing::load_policy(&mut conn, f.scope().owner)
        .await
        .unwrap();
    policy.task_types.get_mut("fixed").unwrap().expected_minutes = 95;
    routing::save_policy(&mut conn, f.scope().owner, Some(&policy), Some(revision))
        .await
        .unwrap();
    let response = client
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("duration"),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let schedule: Schedule = response.json();
    let minutes: Option<i64> = sqlx::query_scalar(
        "select (go_native_choice->>'expected_minutes')::bigint from schedules where id=$1",
    )
    .bind(schedule.id)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(minutes, Some(95));
    policy.task_types.get_mut("fixed").unwrap().expected_minutes = 60;
    routing::save_policy(&mut conn, f.scope().owner, Some(&policy), None)
        .await
        .unwrap();
    drop(conn);
    refused(f, &schedule).await;
}

async fn auto_schedule(pool: PgPool) -> (GrantFixture, TestClient, Schedule, ApprovalReceipt) {
    let (worker, owner, _, pi) = paired::paired_with(pool, &[CAPABILITY_INSTRUCTIONS_V1]).await;
    let f = &worker.f;
    paired::sample(f, MAIN.1, [7; 3], false).await;
    paired::sample(f, PI.1, [18; 3], false).await;
    for label in [MAIN.1, PI.1] {
        paired::allow(&owner, label).await;
    }
    let cron = (f.now().await + TimeDelta::hours(12))
        .format("0 %H * * *")
        .to_string();
    let body = json!({
        "name":"Synthetic schedule", "cron":cron, "timezone":"UTC",
        "target":{"kind":"new_session", "machine_id":f.scope().machine,
                  "workdir":"/tmp/synthetic", "route":{"task_type":"shared"}, "permission_mode":"bypass"},
        "go_intent":{"kind":"native_auto"}, "prompt":PROMPT
    });
    let response = owner
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("schedule-auto"),
            Some(body),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let schedule: Schedule = response.json();
    assert_eq!(
        serde_json::to_value(&schedule.go_intent).unwrap(),
        json!({"kind":"native_auto"})
    );
    assert!(schedule.go_account.is_none());
    (worker, owner, schedule, pi)
}

#[tokio::test]
async fn native_auto_schedule_compares_at_occurrence_and_delivers_once() {
    let pool = testkit::db().await;
    let (worker, _, schedule, pi) = auto_schedule(pool).await;
    let f = &worker.f;
    paired::sample(f, PI.1, [1; 3], false).await;
    let expected = binding_for_profile(f, &pi, PI.0).await;
    Box::pin(check_turn(
        worker,
        schedule,
        expected,
        "/tmp/synthetic",
        "bypass",
    ))
    .await;
}

#[tokio::test]
async fn native_auto_schedule_regrant_does_not_restore_authority() {
    let pool = testkit::db().await;
    let (mut worker, owner, schedule, _) = auto_schedule(pool).await;
    for label in [PI.1, MAIN.1] {
        assert_eq!(
            paired::change(
                &owner,
                &paired::pair(&owner, label).await,
                "revoke_owner_auto"
            )
            .await,
            204
        );
        paired::allow(&owner, label).await;
    }
    refused(&mut worker.f, &schedule).await;
}

#[tokio::test]
async fn native_auto_schedule_lost_consent_excludes_only_that_member() {
    let pool = testkit::db().await;
    let (worker, owner, schedule, pi) = auto_schedule(pool).await;
    let f = &worker.f;
    assert_eq!(
        paired::change(
            &owner,
            &paired::pair(&owner, MAIN.1).await,
            "revoke_owner_auto"
        )
        .await,
        204
    );
    paired::allow(&owner, MAIN.1).await;
    let expected = binding_for_profile(f, &pi, PI.0).await;
    Box::pin(check_turn(
        worker,
        schedule,
        expected,
        "/tmp/synthetic",
        "bypass",
    ))
    .await;
}

#[tokio::test]
async fn native_auto_schedule_stale_route_and_omitted_edit_cannot_widen_choice() {
    let pool = testkit::db().await;
    let (mut worker, owner, schedule, _) = auto_schedule(pool).await;
    let f = &mut worker.f;
    let before = schedule_row(f, schedule.id).await;
    assert_eq!(
        before["go_native_choice"]["choices"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let mut target = serde_json::to_value(&schedule.target).unwrap();
    target["workdir"] = json!("/tmp/other");
    let denied = owner
        .send(
            Method::PATCH,
            &format!("/api/v1/schedules/{}", schedule.id),
            Some("update-auto"),
            Some(json!({"base_revision":schedule.revision,"target":target})),
        )
        .await;
    assert_eq!(denied.status.as_u16(), 422);
    assert_eq!(
        denied.json::<Value>()["error"]["details"]["field"],
        "go_intent"
    );
    assert_eq!(schedule_row(f, schedule.id).await, before);
    sqlx::query("update owners set routing_policy_revision=routing_policy_revision+1 where id=$1")
        .bind(f.scope().owner)
        .execute(&f.pool)
        .await
        .unwrap();
    refused(f, &schedule).await;
}

#[sqlx::test(migrations = false)]
async fn native_auto_schedule_upgrade_preserves_populated_explicit_choice(pool: PgPool) {
    use canterlot_hub::db::MIGRATOR;
    use sqlx::migrate::Migrator;
    let old = Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 242)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let (worker, receipt) = ready(pool.clone(), "pi").await;
    let f = &worker.f;
    let schedule = save(f, "pi", MODEL).await;
    let before = schedule_row(f, schedule.id).await;
    let raw_revision = before["revision"]
        .as_i64()
        .expect("pre-upgrade raw schedule revision");
    let visible_baseline = raw_revision.max(1);
    assert!(
        before.get("visible_revision").is_none(),
        "old schema already exposed visible_revision"
    );
    assert!(
        visible_baseline > 0,
        "post-upgrade visible baseline must be positive"
    );
    let mut expected = before.clone();
    expected["visible_revision"] = json!(visible_baseline);
    MIGRATOR.run(&pool).await.unwrap();
    assert_eq!(schedule_row(f, schedule.id).await, expected);
    assert!(
        sqlx::query("update schedules set go_intent='native_auto',go_account=null where id=$1")
            .bind(schedule.id)
            .execute(&pool)
            .await
            .is_err()
    );
    let expected = active_binding(f, &receipt).await;
    Box::pin(check_turn(
        worker,
        schedule,
        expected,
        "/tmp/synthetic",
        "bypass",
    ))
    .await;
}

#[sqlx::test(migrations = false)]
async fn schedule_claim_due_prepared_plan_survives_visible_revision_migration(pool: PgPool) {
    use canterlot_hub::db::MIGRATOR;
    use chrono::{DateTime, Utc};
    use sqlx::Acquire as _;
    use sqlx::migrate::Migrator;
    let old = Migrator {
        migrations: MIGRATOR
            .iter()
            .filter(|m| m.version <= 250)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let now = DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    // В тике claim_due вызывается в транзакции: вне неё sqlx повторяет запрос после 0A000.
    let mut tx = conn.begin().await.unwrap();
    let before = schedules::claim_due(&mut tx, now, 32).await.unwrap();
    assert!(before.is_empty());
    tx.commit().await.unwrap();
    let has_visible_revision: bool = sqlx::query_scalar(
        "select exists(select 1 from information_schema.columns
          where table_name='schedules' and column_name='visible_revision')",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert!(
        !has_visible_revision,
        "old schema already has visible_revision"
    );
    MIGRATOR.run(&pool).await.unwrap();
    let mut tx = conn.begin().await.unwrap();
    let after = schedules::claim_due(&mut tx, now, 32).await.unwrap();
    assert!(after.is_empty());
    tx.commit().await.unwrap();
    let same_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(same_pid, pid);
    let has_visible_revision: bool = sqlx::query_scalar(
        "select exists(select 1 from information_schema.columns
          where table_name='schedules' and column_name='visible_revision')",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert!(
        has_visible_revision,
        "migration 251 did not add visible_revision"
    );
}

#[tokio::test]
async fn native_auto_schedule_agent_rename_cannot_replace_the_approved_grant() {
    let pool = testkit::db().await;
    let (worker, schedule, grant, receipt) = proposed_choice(pool, true).await;
    let f = &worker.f;
    let execution: Uuid = sqlx::query_scalar("select id from executions where state='running'")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let read = delegate::agent_call(
        f,
        execution,
        Uuid::now_v7(),
        "settings.read",
        &json!({"setting":"schedule","schedule_id":schedule.id}),
    )
    .await;
    assert!(read.error_code.is_empty(), "{}", read.error_message);
    let current: Value = serde_json::from_str(&read.result_json).unwrap();
    let mut after = current["value"].clone();
    assert_eq!(after["go_intent"], json!({"kind":"native_auto"}));
    after.as_object_mut().unwrap().remove("go_intent");
    after["name"] = json!("Renamed check");
    replace_grant(f, grant, &receipt).await;
    let edit = delegate::agent_call(f,execution,Uuid::now_v7(),"settings.propose",
        &json!({"setting":"schedule","schedule_id":schedule.id,"base_revision":current["revision"],"after":after,"reason":"rename"})).await;
    assert_eq!(
        edit.error_code, "invalid_arguments",
        "{}",
        edit.error_message
    );
    assert!(
        edit.error_message.contains("native_go_choice_changed"),
        "{}",
        edit.error_message
    );
}

const PREVIEW: &str = "/api/v1/schedules/native-auto-preview";

async fn change_auto(owner: &TestClient, account: &str, action: &str) {
    assert_eq!(
        paired::change(owner, &paired::pair(owner, account).await, action).await,
        204
    );
}

async fn split_schedule(
    pool: PgPool,
) -> (GrantFixture, TestClient, Schedule, Uuid, ApprovalReceipt) {
    let (worker, owner, main, pi) = paired::paired_modes(
        pool,
        &[
            CAPABILITY_INSTRUCTIONS_V1,
            canterlot_hub::session::CAPABILITY_SESSION_TOOLS_V1,
            canterlot_hub::memory::CAPABILITY_MEMORY_SCOPE_V1,
        ],
        true,
    )
    .await;
    let f = &worker.f;
    paired::sample(f, MAIN.1, [1; 3], false).await;
    paired::sample(f, PI.1, [18; 3], false).await;
    paired::allow(&owner, MAIN.1).await;
    let grant = set_grant(f, &binding_for_profile(f, &pi, PI.0).await, 0).await;
    for label in [MAIN.1, PI.1] {
        change_auto(&owner, label, "grant_delegate_auto").await;
    }
    let (parent, execution) = target(f, &active_binding(f, &main).await).await;
    sqlx::query(
        "update conversations set permission_mode='ask', memory_domain='personal' where id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&f.pool)
        .await
        .unwrap();
    let cron = (f.now().await + TimeDelta::hours(12))
        .format("0 %H * * *")
        .to_string();
    let after = json!({
        "name":"Synthetic schedule", "cron":cron, "timezone":"UTC", "enabled":true,
        "target":{"kind":"new_session", "machine_id":f.scope().machine, "workdir":"/tmp/synthetic",
                  "route":{"task_type":"shared"}, "permission_mode":"ask"},
        "go_intent":{"kind":"native_auto"}, "prompt":PROMPT
    });
    let schedule = approve_schedule(f, &owner, parent, execution, after).await;
    assert_secondary(f, &schedule).await;
    (worker, owner, schedule, grant, pi)
}

async fn assert_secondary(f: &Fixture, schedule: &Schedule) {
    let row = schedule_row(f, schedule.id).await;
    assert_eq!(row["agent_origin"], true);
    let members = row["go_native_choice"]["choices"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["choice"]["account"], PI.1);
}

fn preview_body(schedule: &Schedule) -> Value {
    json!({"schedule_id":schedule.id,"base_revision":schedule.revision,"target":schedule.target})
}

async fn preview_auto(owner: &TestClient, body: Value) -> Value {
    let result = owner.send(Method::POST, PREVIEW, None, Some(body)).await;
    assert_eq!(
        result.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&result.body)
    );
    result.json()
}

async fn reselect(
    owner: &TestClient,
    schedule: &Schedule,
    revision: Option<&Value>,
    status: u16,
) -> Value {
    let mut body = json!({"base_revision":schedule.revision,"go_intent":{"kind":"native_auto"}});
    if let Some(revision) = revision {
        body["native_auto_revision"] = revision.clone();
    }
    let result = owner
        .send(
            Method::PATCH,
            &format!("/api/v1/schedules/{}", schedule.id),
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        result.status.as_u16(),
        status,
        "{}",
        String::from_utf8_lossy(&result.body)
    );
    result.json()
}

#[tokio::test]
async fn native_auto_schedule_delegate_opt_in_alone_does_not_authorize_edit() {
    let (worker, owner, schedule, _, _) = split_schedule(testkit::db().await).await;
    let before = schedule_row(&worker.f, schedule.id).await;
    change_auto(&owner, PI.1, "revoke").await;
    let view = preview_auto(&owner, preview_body(&schedule)).await;
    assert_eq!(view["candidates"], json!([]));
    assert!(view["revision"].is_null());
    assert_eq!(
        reselect(&owner, &schedule, None, 422).await["error"]["details"]["field"],
        "go_intent"
    );
    assert_eq!(schedule_row(&worker.f, schedule.id).await, before);
}

#[tokio::test]
async fn native_auto_schedule_reselection_requires_shown_set() {
    let (worker, owner, schedule, _, _) = split_schedule(testkit::db().await).await;
    let before = schedule_row(&worker.f, schedule.id).await;
    reselect(&owner, &schedule, None, 422).await;
    assert_eq!(schedule_row(&worker.f, schedule.id).await, before);
}

#[tokio::test]
async fn native_auto_schedule_preview_follows_saved_origin_and_regrant() {
    let (worker, owner, schedule, grant, pi) = split_schedule(testkit::db().await).await;
    let f = &worker.f;
    let before = schedule_row(f, schedule.id).await;
    let delegated = preview_auto(&owner, preview_body(&schedule)).await;
    let secondary = json!([{"label":PI.1,"harness":"pi","model":MODEL,"effort":"low"}]);
    assert!(delegated["revision"].is_string());
    assert_eq!(
        delegated,
        json!({"origin":"delegate","saved":secondary,"candidates":secondary,"revision":delegated["revision"]})
    );
    let new = preview_auto(&owner, json!({"target":schedule.target})).await;
    assert_eq!(new["origin"], "owner");
    assert_eq!(
        new["candidates"],
        json!([{"label":MAIN.1,"harness":"opencode","model":MODEL,"effort":"low"}])
    );
    assert_eq!(new["saved"], json!([]));
    reselect(&owner, &schedule, Some(&new["revision"]), 422).await;
    change_auto(&owner, MAIN.1, "revoke_owner_auto").await;
    change_auto(&owner, PI.1, "revoke_delegate_auto").await;
    let empty = preview_auto(&owner, preview_body(&schedule)).await;
    assert_eq!(empty["saved"], secondary);
    assert_eq!(empty["candidates"], json!([]));
    assert!(empty["revision"].is_null());
    change_auto(&owner, PI.1, "grant_delegate_auto").await;
    let fresh = preview_auto(&owner, preview_body(&schedule)).await;
    assert_eq!(fresh["candidates"], secondary);
    assert_ne!(fresh["revision"], delegated["revision"]);
    reselect(&owner, &schedule, Some(&delegated["revision"]), 422).await;
    assert_eq!(schedule_row(f, schedule.id).await, before);
    let edited =
        serde_json::from_value(reselect(&owner, &schedule, Some(&fresh["revision"]), 200).await)
            .unwrap();
    assert_secondary(f, &edited).await;
    check_agent_choice((worker, edited, grant, pi), PI.0).await;
}

#[tokio::test]
async fn native_auto_schedule_delegate_regrant_without_edit_stays_blocked() {
    let (worker, owner, schedule, _, _) = split_schedule(testkit::db().await).await;
    change_auto(&owner, PI.1, "revoke_delegate_auto").await;
    change_auto(&owner, PI.1, "grant_delegate_auto").await;
    let (_, run) = fire(&worker.f, &schedule).await;
    assert!(run.session_id.is_none() && run.input_id.is_none());
    assert_eq!(counts(&worker.f).await, (1, 1, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn native_auto_schedule_preview_checks_scope_and_never_reserves() {
    let (worker, owner, schedule, _) = auto_schedule(testkit::db().await).await;
    let f = &worker.f;
    let before = schedule_row(f, schedule.id).await;
    let body = preview_body(&schedule);
    let anonymous = owner.clone().without_header("Cookie");
    let disabled = http::client(f, ReleaseGates::tests_without_go_native_execution()).as_owner();
    for (client, status) in [(&anonymous, 401), (&disabled, 422)] {
        assert_eq!(
            client
                .send(Method::POST, PREVIEW, None, Some(body.clone()))
                .await
                .status
                .as_u16(),
            status
        );
    }
    for (field, value, status) in [
        ("agent_origin", json!(true), 400),
        ("schedule_id", json!(Uuid::now_v7()), 404),
        ("schedule_id", Value::Null, 422),
        ("base_revision", json!(schedule.revision + 1), 409),
    ] {
        let mut bad = body.clone();
        bad[field] = value;
        assert_eq!(
            owner
                .send(Method::POST, PREVIEW, None, Some(bad))
                .await
                .status
                .as_u16(),
            status
        );
    }
    let view = preview_auto(&owner, body).await;
    assert_eq!(view["origin"], "owner");
    assert_eq!(view["saved"], view["candidates"]);
    assert_eq!(view["saved"].as_array().unwrap().len(), 2);
    let new = preview_auto(&owner, json!({"target":schedule.target})).await;
    assert_eq!(new["candidates"], view["candidates"]);
    assert_ne!(new["revision"], view["revision"]);
    change_auto(&owner, PI.1, "revoke_owner_auto").await;
    reselect(&owner, &schedule, Some(&view["revision"]), 422).await;
    let current = preview_auto(&owner, preview_body(&schedule)).await;
    assert_eq!(current["saved"], view["saved"]);
    assert_eq!(current["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(schedule_row(f, schedule.id).await, before);
    assert_eq!(counts(f).await, (0, 0, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn native_auto_schedule_create_compares_owner_preview_before_saving() {
    let (worker, owner, schedule, _) = auto_schedule(testkit::db().await).await;
    let f = &worker.f;
    let target = json!({"target":schedule.target});
    let prior = preview_auto(&owner, target.clone()).await;
    change_auto(&owner, PI.1, "revoke_owner_auto").await;
    let fresh = preview_auto(&owner, target).await;
    let mut body = json!({
        "name":"New owner schedule", "cron":schedule.cron, "timezone":"UTC",
        "target":schedule.target, "prompt":PROMPT, "go_intent":{"kind":"native_auto"},
        "native_auto_revision":prior["revision"]
    });
    let stale = owner
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("create-preview"),
            Some(body.clone()),
        )
        .await;
    assert_eq!(stale.status.as_u16(), 422);
    assert_eq!(
        stale.json::<Value>()["error"]["details"]["field"],
        "go_intent"
    );
    body["native_auto_revision"] = fresh["revision"].clone();
    let result = owner
        .send(
            Method::POST,
            "/api/v1/schedules",
            Some("create-preview"),
            Some(body),
        )
        .await;
    assert_eq!(result.status.as_u16(), 200);
    let created: Schedule = result.json();
    let row = schedule_row(f, created.id).await;
    assert_eq!(row["agent_origin"], false);
    let members = row["go_native_choice"]["choices"].as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["choice"]["account"], MAIN.1);
}

enum NativeScenario {
    SiblingPanic,
    Manual(Option<schedules::fault::Fault>),
}

async fn supervised_native_start(pool: PgPool, scenario: NativeScenario) -> OwnerInput {
    use schedules::fault::{self, Fault};

    let (mut worker, _) = ready(pool, "pi").await;
    let f = &mut worker.f;
    let schedule = save(f, "pi", MODEL).await;
    // Перед записью в поток транспорт проверяет pending. Ранняя паника
    // удержит задание до выдачи Start и не проверит неопределённый исход.
    let gate = matches!(
        scenario,
        NativeScenario::Manual(Some(Fault::PanicNativeSubmit))
    )
    .then(|| fault::arm_stall(schedule.id));
    let conversation = if let NativeScenario::Manual(mode) = scenario {
        if let Some(mode) = mode {
            fault::arm(schedule.id, mode);
        }
        let owner = http::client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
        let reply = owner
            .send(
                Method::POST,
                &format!("/api/v1/schedules/{}/run", schedule.id),
                Some("manual-native-stop"),
                Some(json!({})),
            )
            .await;
        assert_eq!(reply.status.as_u16(), 200);
        let run: ScheduleRun = reply.json();
        assert_eq!(run.state, RunState::Started, "{}", run.detail);
        run.session_id.unwrap()
    } else {
        supervised_due(f, schedule.id, 30).await;
        timeout(WAIT, async {
            loop {
                if let Some(id) = sqlx::query_scalar::<_, Uuid>(
                    "select session_id from schedule_runs where schedule_id=$1 and state='started'",
                )
                .bind(schedule.id)
                .fetch_optional(&f.pool)
                .await
                .unwrap()
                {
                    break id;
                }
            }
        })
        .await
        .expect("background native start")
    };
    // Коммит started предшествует передаче в канал. Ждём именно кадр Start.
    let start = timeout(WAIT, async {
        loop {
            let frame = next_down(&mut f.peer).await;
            assert!(!is_input_frame(frame.msg.as_ref()));
            if let Some(start) = starts(vec![frame]).pop() {
                break start;
            }
        }
    })
    .await
    .expect("native Start on the control stream");
    let end = marker(f, conversation);
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert!(starts(frames).is_empty(), "duplicate native Start");
    let start_operation = sqlx::query_scalar(
        "select operation_id from go_native_reservations where conversation_id=$1 and start_anchor",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    if let Some(gate) = gate {
        gate.notify_one();
    }
    if matches!(scenario, NativeScenario::SiblingPanic) {
        fault::arm(schedule.id, Fault::PanicAdmission);
        supervised_due(f, schedule.id, 10).await;
        timeout(WAIT, async {
            while fault::armed(schedule.id, Fault::PanicAdmission)
                || !canterlot_hub::singleton::down_services(&f.pool).contains(&"scheduler")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("sibling failure observed");
        timeout(WAIT, async {
            while canterlot_hub::singleton::down_services(&f.pool).contains(&"scheduler") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("scheduler did not recover");
        let state: String = sqlx::query_scalar(
            "select state from go_native_delegate_tasks where conversation_id=$1",
        )
        .bind(conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(state, "pending", "sibling crash interrupted native startup");
    }
    OwnerInput {
        worker,
        conversation,
        execution: start.execution_id.parse().unwrap(),
        start_operation,
        start,
    }
}

async fn supervised_due(f: &Fixture, id: Uuid, seconds: i32) {
    sqlx::query(
        "update schedules set next_fire_at=clock_timestamp()-make_interval(secs=>$2) where id=$1",
    )
    .bind(id)
    .bind(f64::from(seconds))
    .execute(&f.pool)
    .await
    .unwrap();
    f.hub.app().scheduler.notify();
}

#[tokio::test]
async fn sibling_admission_panic_preserves_native_start() {
    let pool = testkit::db().await;
    let native = supervised_native_start(pool, NativeScenario::SiblingPanic).await;
    finish_supervised(native).await;
}

#[tokio::test]
async fn manual_native_start_survives_leader_change() {
    let pool = testkit::db().await;
    let native = supervised_native_start(pool.clone(), NativeScenario::Manual(None)).await;
    let lock = "select pid from pg_locks where locktype='advisory' and granted
                 and database=(select oid from pg_database where datname=current_database())
                 and classid::bigint=((hashtextextended('canterlot:scheduler',0)>>32)&4294967295)
                 and objid::bigint=(hashtextextended('canterlot:scheduler',0)&4294967295)
                 and objsubid=1";
    let old: i32 = sqlx::query_scalar(lock).fetch_one(&pool).await.unwrap();
    let terminated: bool = sqlx::query_scalar("select pg_terminate_backend($1)")
        .bind(old)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(terminated);
    timeout(WAIT, async {
        loop {
            let current: Option<i32> = sqlx::query_scalar(lock)
                .fetch_optional(&pool)
                .await
                .unwrap();
            if current.is_some_and(|pid| pid != old) {
                break;
            }
        }
    })
    .await
    .expect("scheduler did not reacquire its lock");
    finish_supervised(native).await;
}

async fn finish_supervised(mut native: OwnerInput) {
    native.establish().await;
    let command = native
        .deliver()
        .await
        .command
        .expect("native input after recovery");
    delegate::finish_input(&mut native, &command.command_id, 2, 3).await;
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
}

async fn manual_native_interrupted(mode: schedules::fault::Fault) {
    let pool = testkit::db().await;
    let native = supervised_native_start(pool.clone(), NativeScenario::Manual(Some(mode))).await;
    if mode == schedules::fault::Fault::PanicNativeSubmit {
        timeout(WAIT, async {
            while !canterlot_hub::singleton::down_services(&pool).contains(&"scheduler") {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("manual submission panic went unnoticed");
    }
    let child = native.conversation;
    let GrantFixture { f, .. } = native.worker;
    let Fixture { hub, peer, .. } = f;
    drop(peer);
    hub.shutdown.send(()).unwrap();
    timeout(WAIT, hub.join).await.unwrap().unwrap().unwrap();
    let result: (String, i64, i64) = sqlx::query_as(
        "select state,(select count(*) from inputs where conversation_id=$1 and not service_note),
                (select count(*) from inputs where conversation_id=$1 and service_note)
         from go_native_delegate_tasks where conversation_id=$1",
    )
    .bind(child)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(result, ("held".to_owned(), 0, 1));
}

#[tokio::test]
async fn manual_native_start_is_held_before_background_stop_returns() {
    manual_native_interrupted(schedules::fault::Fault::WaitForNativeStop).await;
}

#[tokio::test]
async fn manual_native_submit_panic_is_visible_and_held() {
    manual_native_interrupted(schedules::fault::Fault::PanicNativeSubmit).await;
}
