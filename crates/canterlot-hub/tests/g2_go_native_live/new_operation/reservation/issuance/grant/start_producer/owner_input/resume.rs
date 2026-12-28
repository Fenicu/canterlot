use super::*;

#[path = "routed_auto.rs"]
mod routed_auto;

const SESSION: &str = "ses_owner_history";

async fn resume(chat: &Chat, owner: &TestClient, key: &str) -> TestResponse {
    owner
        .send(
            Method::POST,
            &chat.native.url("resume"),
            Some(key),
            Some(json!({"continue_queue":true})),
        )
        .await
}

async fn stop(chat: &Chat, key: &str) {
    let response = chat
        .owner
        .send(
            Method::POST,
            &chat.native.url("stop"),
            Some(key),
            Some(json!({"force":false})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    assert!(matches!(
        response.json(),
        canterlot_hub::delivery::control::StopExecutionOutcome::Requested { force: false, .. }
    ));
}

fn closure(execution: Uuid, reason: &str) -> Body {
    Body::JournalClosed(pb::JournalClosed {
        execution_id: execution.to_string(),
        generation: 1,
        reason: reason.into(),
    })
}

async fn stopped(pool: PgPool) -> Chat {
    stopped_with_reason(pool, "user_stop").await
}

async fn stopped_with_reason(pool: PgPool, reason: &str) -> Chat {
    let chat = Chat::create_with_launch(pool, "opencode", pb::GoPricing::Free, |execution| {
        let mut launch = launch_body(execution);
        let Some(Body::ExecutionState(running)) = launch.last_mut() else {
            unreachable!()
        };
        running.native_conversation_id = SESSION.into();
        launch
    })
    .await;
    stop_after_first(chat, reason).await
}

async fn stop_after_first(mut chat: Chat, reason: &str) -> Chat {
    let first = chat.issue(1, "first", TEXT).await;
    chat.accept(&first).await;
    chat.finish(&first).await;
    stop(&chat, "initial-stop").await;
    let f = &mut chat.native.worker.f;
    let end = marker(f, chat.native.execution);
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    let execution_id = chat.native.execution.to_string();
    chat.journal(
        7,
        vec![
            Body::ExecutionState(pb::ExecutionState {
                execution_id: execution_id.clone(),
                generation: 1,
                state: "stopping".into(),
                ..Default::default()
            }),
            Body::ExecutionState(pb::ExecutionState {
                execution_id,
                generation: 1,
                state: "stopped".into(),
                outcome: "user_stop".into(),
                ..Default::default()
            }),
        ],
    )
    .await;
    // Остановка уже видна телефону, но хвост SJ ещё не закрыт.
    assert_eq!(
        resume(&chat, &chat.owner, "before-close")
            .await
            .status
            .as_u16(),
        409
    );
    chat.journal(9, vec![closure(chat.native.execution, reason)])
        .await;
    assert_eq!(counts(&chat.native.worker.f).await, (1, 1, 1, 2, 2, 1, 0));
    chat
}

#[tokio::test]
async fn owner_resume_rechecks_price_settings_and_explicit_choice_before_one_start() {
    let pool = testkit::db().await;
    let mut chat = stopped(pool.clone()).await;
    let f = &chat.native.worker.f;
    reading_now(f).await;
    let expensive = owner_with_prices(f, Arc::new(repriced_authority()));
    assert_eq!(
        resume(&chat, &expensive, "new-price").await.status.as_u16(),
        409
    );
    for (field, sql, old, new) in [
        (
            "effort",
            "update conversations set effort=$1 where id=$2",
            "low",
            "default",
        ),
        (
            "workdir",
            "update conversations set workdir=$1 where id=$2",
            "/tmp/synthetic",
            "/tmp/other",
        ),
        (
            "permission",
            "update conversations set permission_mode=$1 where id=$2",
            "bypass",
            "changed",
        ),
    ] {
        sqlx::query(sql)
            .bind(new)
            .bind(chat.native.conversation)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(resume(&chat, &chat.owner, field).await.status.as_u16(), 409);
        sqlx::query(sql)
            .bind(old)
            .bind(chat.native.conversation)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(counts(f).await, (1, 1, 1, 2, 2, 1, 0));
    let (a, b) = tokio::join!(
        resume(&chat, &chat.owner, "once"),
        resume(&chat, &chat.owner, "once")
    );
    assert_eq!(
        a.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&a.body)
    );
    assert_eq!(a.body, b.body);
    let end = marker(f, chat.native.execution);
    let [start]: [pb::Command; 1] =
        starts(drain_until_marker(&mut chat.native.worker.f.peer, end).await)
            .try_into()
            .unwrap();
    assert_eq!(start.execution_generation, 2);
    assert_ne!(start.execution_id, chat.native.start.execution_id);
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        unreachable!()
    };
    assert_eq!(body.start.as_ref().unwrap().native_conversation_id, SESSION);
    // В проекции уже есть запрошенный идентификатор. Без его подтверждения
    // в running даже правильные CJ и начало SJ не разрешают следующий ввод.
    chat.cj_record(3, stored_body(&start.command_id, 1), 3)
        .await;
    chat.sj = Uuid::now_v7();
    let mut launch = launch_body(start.execution_id.parse().unwrap());
    for fact in &mut launch {
        match fact {
            Body::JournalOpened(f) => f.generation = 2,
            Body::ExecutionState(f) => f.generation = 2,
            _ => unreachable!(),
        }
    }
    chat.journal(1, launch).await;
    assert_eq!(
        chat.post("missing-history", NEXT).await.status.as_u16(),
        409
    );
    assert_eq!(counts(&chat.native.worker.f).await, (1, 2, 2, 3, 3, 1, 0));
}

#[tokio::test]
async fn owner_resume_refuses_replaced_profile_after_normal_stop() {
    let pool = testkit::db().await;
    let mut chat = stopped(pool).await;
    let f = &mut chat.native.worker.f;
    let mut report = start_report("opencode");
    let entry = &mut report.go_native_catalog.as_mut().unwrap().entries[0];
    entry.models.extend([
        model(FREE_MODEL, &["low"], "low"),
        model(MODEL_SECOND, &["low"], "low"),
    ]);
    entry.native_profile_id = Uuid::now_v7().to_string();
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::MachineReport(report)),
        })
        .await
        .unwrap();
    heartbeat_until_ack(&mut f.peer, 1).await;
    wait_synced(&f.hub, f.machine.machine_id, f.peer.connection).await;
    assert_eq!(
        resume(&chat, &chat.owner, "replaced").await.status.as_u16(),
        409
    );
    assert_eq!(counts(&chat.native.worker.f).await, (1, 1, 1, 2, 2, 1, 0));
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_resume_stop_before_dequeue_blocks_launch_even_after_pause_clear() {
    let pool = testkit::db().await;
    let mut chat = stopped(pool).await;
    let paused = chat
        .native
        .worker
        .f
        .hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::BeforeNativeStartSend);
    let response = resume(&chat, &chat.owner, "resume").await;
    assert_eq!(response.status.as_u16(), 201);
    let release = timeout(WAIT, paused).await.unwrap().unwrap();
    stop(&chat, "race-stop").await;
    let cleared = chat
        .owner
        .send(
            Method::POST,
            &chat.native.url("queue/continue"),
            Some("clear"),
            None,
        )
        .await;
    assert_eq!(cleared.status.as_u16(), 200);
    assert_eq!(
        resume(&chat, &chat.owner, "resume").await.body,
        response.body
    );
    let f = &mut chat.native.worker.f;
    let end = marker(f, chat.native.execution);
    release.send(()).unwrap();
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 2, 2, 3, 3, 1, 0));
}

async fn refused(chat: &Chat, key: &str) {
    let response = resume(chat, &chat.owner, key).await;
    assert_eq!(response.status.as_u16(), 409, "resume accepted {key}");
    assert_eq!(counts(&chat.native.worker.f).await, (1, 1, 1, 2, 2, 1, 0));
}

#[tokio::test]
async fn owner_resume_refuses_wrong_and_ambiguous_closure() {
    let pool = testkit::db().await;
    let mut chat = stopped_with_reason(pool, "supervisor_died").await;
    refused(&chat, "wrong-reason").await;
    // Новая позиция не может исправить другую причину закрытия того же SJ.
    chat.journal(10, vec![closure(chat.native.execution, "user_stop")])
        .await;
    refused(&chat, "two-closures").await;
}

#[tokio::test]
async fn owner_resume_refuses_disputed_closure_even_after_exact_replay() {
    let pool = testkit::db().await;
    let mut chat = stopped(pool.clone()).await;
    let execution = chat.native.execution;
    chat.journal(9, vec![closure(execution, "supervisor_died")])
        .await;
    chat.journal(9, vec![closure(execution, "user_stop")]).await;
    let disputes: i64 = sqlx::query_scalar(
        "select count(*) from go_native_screened_records
          where journal_id=$1 and seq=9 and class='closed' and dispute",
    )
    .bind(chat.sj)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(disputes, 1);
    refused(&chat, "disputed").await;
}

#[tokio::test]
async fn owner_resume_refuses_legacy_closure_despite_cursor_event_and_exact_replay() {
    let pool = testkit::db().await;
    let mut chat = stopped(pool.clone()).await;
    // Старый снимок до сохранения доказательства. Событие и курсор не меняем.
    let mut tx = pool.begin().await.unwrap();
    let command: Uuid = sqlx::query_scalar(
        "delete from go_native_screened_records
          where journal_id=$1 and seq=9 and class='closed' and not dispute returning command_id",
    )
    .bind(chat.sj)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_native_screened_records(command_id,journal_id,seq,class,outcome)
         values ($1,$2,9,'closed','noop')",
    )
    .bind(command)
    .bind(chat.sj)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    chat.journal(9, vec![closure(chat.native.execution, "user_stop")])
        .await;
    refused(&chat, "legacy-closure").await;
}

#[tokio::test]
async fn owner_resume_requires_exact_terminal_body() {
    let pool = testkit::db().await;
    let chat = stopped(pool.clone()).await;
    let changed = sqlx::query(
        "update journal_cursors set last_record_digest=null
          where journal_id=$1 and committed_seq=9 and last_record_digest is not null",
    )
    .bind(chat.sj)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(changed.rows_affected(), 1);
    refused(&chat, "missing-digest").await;
}

#[tokio::test]
async fn native_auto_preserves_original_start_through_input_resume_and_purge() {
    let pool = testkit::db().await;
    let mut worker = free_fixture(pool.clone(), "opencode").await;
    let f = &mut worker.f;
    activate(f).await;
    f.approve(MAIN.0).await;
    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_with_native_input_and_catalog();
    let owner = TestClient::in_process(router(app)).as_owner();
    let (conversation, start) = native_auto::launch_auto(f, &owner, "opencode", FREE_MODEL).await;
    let chat = Chat::establish_chat(
        worker,
        owner,
        conversation,
        start,
        pb::GoPricing::Free,
        |execution| {
            let mut launch = launch_body(execution);
            let Some(Body::ExecutionState(running)) = launch.last_mut() else {
                unreachable!()
            };
            running.native_conversation_id = SESSION.into();
            launch
        },
    )
    .await;
    let mut chat = stop_after_first(chat, "user_stop").await;
    let launch = resume(&chat, &chat.owner, "resume").await;
    assert_eq!(launch.status.as_u16(), 201);
    assert_eq!(resume(&chat, &chat.owner, "resume").await.body, launch.body);
    let f = &mut chat.native.worker.f;
    let end = marker(f, chat.native.execution);
    let [frame]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(body)) = frame.kind else {
        unreachable!()
    };
    assert_eq!(body.start.unwrap().native_conversation_id, SESSION);
    native_auto::assert_pin(&pool, conversation, 3).await;
    trash_reserved_chat(f, conversation).await;
    purge_reserved_chat(f, conversation).await;
    assert_eq!(counts(f).await.3, 0);
}
