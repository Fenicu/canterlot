use super::*;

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

async fn stopped(pool: PgPool) -> Chat {
    let mut chat = Chat::create_with_launch(pool, "opencode", pb::GoPricing::Free, |execution| {
        let mut launch = launch_body(execution);
        let Some(Body::ExecutionState(running)) = launch.last_mut() else {
            unreachable!()
        };
        running.native_conversation_id = SESSION.into();
        launch
    })
    .await;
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
                execution_id: execution_id.clone(),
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
    chat.journal(
        9,
        vec![Body::JournalClosed(pb::JournalClosed {
            execution_id,
            generation: 1,
            reason: "user_stop".into(),
        })],
    )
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
