//! Явный выбор через тот же маршрут расписания до одного запроса процессу.
use super::*;
use canterlot_hub::{
    schedules::{self, RunState, Schedule, admission::admit},
    session_tools::routing,
    testkit::Method,
};
use serde_json::json;

pub(in crate::native_input) async fn fire(
    hub: &TestHub,
    pool: &PgPool,
    request: &testkit::NativeStartRequest<'_>,
    binding: &GoNativeExecutionBinding,
) -> (Uuid, Uuid, Uuid, Uuid, StartDelivery) {
    let client = http::owner_client(hub);
    let owner = request.scope.owner;
    let candidate = json!({"harness":request.harness,"model":request.model});
    let policy:routing::Policy=serde_json::from_value(json!({
        "task_types":{"fixed":{"title":"Synthetic schedule","isolated":false,
          "candidates":[{"harness":request.harness,"model":request.model,"effort":request.effort}]}},
        "providers":{"opencode":{"max_five_hour_percent":100,"max_weekly_percent":100,"max_monthly_percent":100}}
    })).unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("update owners set spawn_whitelist=$2,spawn_whitelist_revision=1 where id=$1")
        .bind(owner)
        .bind(json!([candidate]))
        .execute(&mut *tx)
        .await
        .unwrap();
    routing::save_policy(&mut tx, owner, Some(&policy), None)
        .await
        .unwrap();
    let now: DateTime<Utc> = sqlx::query_scalar("select statement_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let cron = (now + TimeDelta::hours(12))
        .format("0 %H * * *")
        .to_string();
    let response=client.send(Method::POST,"/api/v1/schedules",Some("new-schedule"),Some(json!({
        "name":"Synthetic schedule","cron":cron,"timezone":"UTC","prompt":NATIVE_INPUT_PROMPT,
        "target":{"kind":"new_session","machine_id":request.scope.machine,"workdir":request.workdir,
          "route":{"task_type":"fixed"},"permission_mode":request.permission_mode},
        "go_intent":{"kind":"explicit","account":binding.usage_source}
    }))).await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let schedule: Schedule = response.json();
    let mut tx = pool.begin().await.unwrap();
    let [claim]: [_; 1] = schedules::claim_due(&mut tx, schedule.next_fire_at, 1)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(claim.schedule.id, schedule.id);
    let operation = claim.run.id;
    Box::pin(admit(&hub.app().scheduler, claim.clone())).await;
    Box::pin(admit(&hub.app().scheduler, claim)).await;
    let mut conn = pool.acquire().await.unwrap();
    let run = schedules::get_run(&mut conn, owner, operation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.state, RunState::Started, "{}", run.detail);
    let conversation = run.session_id.unwrap();
    let (execution, command): (Uuid, Uuid) = sqlx::query_as(
        "select execution_id,command_id from go_native_reservations
         where conversation_id=$1 and operation_id=$2 and start_anchor
           and authority_origin='schedule' and authority_initiator=$2",
    )
    .bind(conversation)
    .bind(operation)
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    let before = conversation_counts(pool, conversation).await;
    assert_eq!(
        (before.commands, before.inputs, before.assignments),
        (1, 0, 0)
    );
    (
        conversation,
        execution,
        command,
        operation,
        StartDelivery::Enqueued,
    )
}

pub(super) async fn settle(est: Established<'_>) {
    let (input, command): (Uuid, Uuid) = sqlx::query_as(
        "select i.id,i.command_id from schedule_runs s join inputs i
         on i.id=s.input_id and i.conversation_id=s.session_id
         where s.id=$1 and s.session_id=$2 and not i.direct_owner_input",
    )
    .bind(est.start_operation)
    .bind(est.conversation)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    let draft = InputDraft {
        input,
        command,
        ..InputDraft::new(NATIVE_INPUT_PROMPT)
    };
    let records = wait_input_completed(&est, &draft, None).await;
    assert_eq!(
        records.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["transmission", "accepted", "finished"]
    );
    assert_eq!(
        stored_native_command(&est.pool, command).await,
        draft.expected_command(est.conversation, est.execution, &est.binding)
    );
    let charge = assignment_row(&est.pool, command).await;
    let paid = est.binding.pricing == GoPricing::Paid as i32;
    assert_eq!(charge.billing, if paid { "paid" } else { "free" });
    assert_eq!(charge.state, "completed");
    assert_eq!(charge.completion_seq, paid.then_some(1));
    heartbeat(&est, est.connection).await;
    let counts = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        (
            counts.commands,
            counts.inputs,
            counts.assignments,
            counts.reservations
        ),
        (2, 1, 1, 2)
    );
    assert_eq!(est.session.data_attaches(), 1);
    assert_eq!(est.hub.faults.hellos().len(), 1);
    stop_execution(&est).await;
    heartbeat(&est, est.connection).await;
    stop_worker(est.shutdown, est.task).await;
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT]);
}
