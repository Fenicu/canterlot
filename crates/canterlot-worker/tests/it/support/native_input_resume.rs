//! Два запуска с отдельными процессами CLI и одним выбором владельца.
use super::*;
use canterlot_hub::{
    delivery::control::StopExecutionOutcome,
    executions::StartedExecution,
    testkit::{Method, TestClient},
};
use serde_json::{Value, json};

const NEXT: &str = "synthetic second owner turn";

async fn stop(est: &Established<'_>, client: &TestClient, key: &str) {
    let response = client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/stop", est.conversation),
            Some(key),
            Some(json!({"force":false})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    assert!(matches!(
        response.json(),
        StopExecutionOutcome::Requested { force: false, .. }
    ));
    wait_stopped(est).await;
}

async fn native_id(est: &Established<'_>) -> String {
    sqlx::query_scalar("select native_conversation_id from executions where id=$1")
        .bind(est.execution)
        .fetch_one(&est.pool)
        .await
        .unwrap()
}

async fn purge_stop_events(est: &Established<'_>) {
    let reason: String = sqlx::query_scalar(
        "select payload->>'reason' from events where execution_id=$1
           and kind='journal_closed' and payload->>'journal_id'=$2",
    )
    .bind(est.execution)
    .bind(est.sj_journal.to_string())
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(reason, "user_stop");
    // Состарим только журнал событий. Авторизация и замеры остаются свежими.
    let aged = sqlx::query("update events set committed_at=committed_at - interval '8 days'")
        .execute(&est.pool)
        .await
        .unwrap()
        .rows_affected();
    let purged = canterlot_hub::events::purge_older_than(
        &est.pool,
        std::time::Duration::from_secs(7 * 86400),
    )
    .await
    .unwrap();
    assert_eq!(purged, aged);
    let remaining: i64 = sqlx::query_scalar(
        "select count(*) from events where execution_id=$1 and kind='journal_closed'",
    )
    .bind(est.execution)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(remaining, 0);
}

async fn retirement(client: &TestClient, status: &str) -> Value {
    let mut row = Value::Null;
    until(status, async || {
        let response = client
            .send(Method::GET, "/api/v1/go-accounts", None, None)
            .await;
        assert_eq!(response.status.as_u16(), 200);
        row = response.json::<Value>()["legacy_polling"]["machines"][0].clone();
        row["status"] == status
    })
    .await;
    assert!(
        row["accounts"]
            .as_array()
            .unwrap()
            .contains(&json!("archive"))
    );
    row
}

async fn receipt(est: &Established<'_>) -> (Uuid, Uuid, String) {
    sqlx::query_as(
        "select request_incarnation,worker_fence,request_account from go_legacy_shutdown
        where machine_id=$1 and acknowledged_at is not null and request_verified",
    )
    .bind(est.machine_id)
    .fetch_one(&est.pool)
    .await
    .unwrap()
}

async fn ordinary_catalog(est: &Established<'_>) -> bool {
    sqlx::query_scalar(
        "select exists(select from machine_harnesses where machine_id=$1 and provider='opencode')",
    )
    .bind(est.machine_id)
    .fetch_one(&est.pool)
    .await
    .unwrap()
}

// Обычный процесс входит в ту же базу после Stop. На том же Control
// ждём обновления от готового каталога до пустого и обратно.
async fn ordinary_occupancy(est: &Established<'_>, client: &TestClient, resume: &str) {
    use canterlot_proto::worker::v1::GoCatalogState;
    use canterlot_worker::adapter::opencode::process::{self, DataLayout, ServerProcess};
    let (connection, _) = wait_live_catalog(
        &est.hub,
        &est.pool,
        est.owner,
        est.machine_id,
        est.restore,
        &est.binding,
        "approved profile before ordinary use",
    )
    .await;
    let count = conversation_counts(&est.pool, est.conversation).await;
    let layout =
        DataLayout::for_worker(est.config.opencode.as_ref().unwrap(), &est.config.data_dir);
    let env = process::base_env(std::iter::empty(), &layout, &layout.tmp());
    let script = est.config.data_dir.join("ordinary");
    fs::write(
        &script,
        "#!/bin/sh\necho '{\"url\":\"http://127.0.0.1:1234\"}'\nread line || exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = ServerProcess::spawn_probe(&script, &layout.tmp(), &env)
        .await
        .unwrap();
    child.ready_url(WAIT).await.unwrap();
    until(
        "approved profile suspended while database in use",
        async || {
            let Some((_, catalog)) = est.hub.registry.test_readiness_scope(
                est.owner,
                est.machine_id,
                connection,
                est.restore,
            ) else {
                return false;
            };
            catalog.entries.iter().any(|entry| {
                entry.native_profile_id == est.binding.native_profile_id
                    && entry.native_revision == est.binding.native_revision
                    && entry.catalog_state == GoCatalogState::Uncertain as i32
                    && entry.models.is_empty()
            })
        },
    )
    .await;
    let blocked = client
        .send(
            Method::POST,
            resume,
            Some("ordinary-busy"),
            Some(json!({"continue_queue":true})),
        )
        .await;
    assert!(blocked.status.is_client_error());
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        count
    );
    assert_eq!((est.launches)(), 1);
    let active: bool = sqlx::query_scalar(
        "select exists(select from go_native_owner_approvals
        where request_id=$1 and pair_generation=$2 and state='active')",
    )
    .bind(Uuid::parse_str(&est.binding.approval_request_id).unwrap())
    .bind(est.binding.pair_generation)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert!(active);
    child.close_stdin();
    assert!(child.wait().await.unwrap().success());
    let (restored, _) = wait_live_catalog(
        &est.hub,
        &est.pool,
        est.owner,
        est.machine_id,
        est.restore,
        &est.binding,
        "same approval after ordinary use",
    )
    .await;
    assert_eq!(restored, connection);
}

async fn restart(mut est: Established<'_>) -> Established<'_> {
    let mut app = est.hub.app().clone();
    app.release = ReleaseGates::tests_with_native_and_direct_poll();
    let owner = TestClient::in_process(canterlot_hub::http::router(app)).as_owner();
    for (status, action, field) in [
        ("interrupted", "begin", "preview"),
        ("check_interrupted", "confirm_extinction", "challenge"),
    ] {
        let row = retirement(&owner, status).await;
        assert_eq!(row["machine_id"], json!(est.machine_id));
        let response = owner
            .send(
                Method::PUT,
                "/api/v1/go-accounts/legacy-polling",
                Some(action),
                Some(json!({"machine_id":est.machine_id,"action":action,"revision":row[field]})),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            204,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
    }
    retirement(&owner, "confirmed").await;
    let (old, fence, account) = receipt(&est).await;
    assert_eq!(account, "owner");
    assert!(ordinary_catalog(&est).await);
    let supervisors = est.guard.members();
    assert_eq!(supervisors.len(), 1);
    stop_worker(est.shutdown, est.task).await;
    until("old control gone", async || {
        est.hub.registry.session_info(est.machine_id).is_none()
    })
    .await;
    assert_eq!(est.guard.members(), supervisors);

    est.session = SessionProbe::default();
    (est.shutdown, est.state, est.task) = spawn_registered_worker(
        StartPath::HttpRecovery,
        est.config.clone(),
        est.config.data_dir.parent().unwrap(),
        Some(est.session.clone()),
        None,
    );
    wait_live(&mut est.state, "reattached worker").await;
    let (connection, _) = wait_live_catalog(
        &est.hub,
        &est.pool,
        est.owner,
        est.machine_id,
        est.restore,
        &est.binding,
        "same pin after worker restart",
    )
    .await;
    assert_ne!(est.connection, connection);
    heartbeat(&est, connection).await;
    retirement(&owner, "confirmed").await;
    let (new, current, address) = receipt(&est).await;
    assert_ne!(old, new);
    assert_eq!((current, address), (fence, account));
    assert_eq!(
        fs::read_to_string(est.config.data_dir.join("legacy-go-in-flight")).unwrap(),
        "archive"
    );
    assert!(!ordinary_catalog(&est).await);
    assert_eq!(est.guard.members(), supervisors);
    assert_eq!((est.launches)(), 1);
    est
}

pub(super) async fn exercise(
    est: Established<'_>,
    free: bool,
    purge: bool,
    recovery: bool,
    prepare_resume: impl FnOnce(&str),
) {
    let (mut est, first) = first_http_turn(est).await;
    let client = http::owner_client(&est.hub);
    let path = format!("/api/v1/conversations/{}", est.conversation);
    let resume = format!("{path}/resume");
    let inputs = format!("{path}/inputs");
    let original = native_id(&est).await;
    assert!(!original.is_empty());
    let first_charge = assignment_row(&est.pool, first.command).await;
    if recovery {
        est = Box::pin(restart(est)).await;
        // Старый запуск не получает права на ввод от нового Control.
        let counts = conversation_counts(&est.pool, est.conversation).await;
        let denied = client
            .send(
                Method::POST,
                &inputs,
                Some("before-stop"),
                Some(json!({"content":[{"type":"text","text":NEXT}],"device_id":"phone"})),
            )
            .await;
        assert!(denied.status.is_client_error());
        assert_eq!(
            conversation_counts(&est.pool, est.conversation).await,
            counts
        );
        assert_eq!(assignment_row(&est.pool, first.command).await, first_charge);
        assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT]);
    }
    stop(&est, &client, "stop-first").await;
    if recovery {
        until("ordinary catalog after Stop", async || {
            ordinary_catalog(&est).await
        })
        .await;
        Box::pin(ordinary_occupancy(&est, &client, &resume)).await;
    }
    let terminal: (String, bool) =
        sqlx::query_as("select outcome,owner_stop_requested from executions where id=$1")
            .bind(est.execution)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    assert_eq!(terminal, ("user_stop".into(), true));
    let mut before = conversation_counts(&est.pool, est.conversation).await;
    let body = json!({"content":[{"type":"text","text":NEXT}],"device_id":"phone"});
    let input = || client.send(Method::POST, &inputs, Some("next"), Some(body.clone()));
    assert!(input().await.status.is_client_error());
    let mut off = est.hub.app().clone();
    off.release = ReleaseGates::tests_without_go_native_execution();
    let off = TestClient::in_process(canterlot_hub::http::router(off)).as_owner();
    assert!(
        off.send(
            Method::POST,
            &resume,
            Some("off"),
            Some(json!({"continue_queue":true}))
        )
        .await
        .status
        .is_client_error()
    );

    // Снятие паузы и явное возобновление — разные действия телефона.
    if free {
        let cleared = client
            .send(
                Method::POST,
                &format!("{path}/queue/continue"),
                Some("clear"),
                None,
            )
            .await;
        assert_eq!(cleared.status.as_u16(), 200);
    } else {
        assert!(
            client
                .send(
                    Method::POST,
                    &resume,
                    Some("paused"),
                    Some(json!({"continue_queue":false}))
                )
                .await
                .status
                .is_client_error()
        );
    }
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        before
    );
    assert_eq!((est.launches)(), 1);
    let connection = if free {
        // Новый Control после закрытого SJ не даёт прав на старый запуск.
        let current = reconnect_after_input(&mut est).await;
        assert!(input().await.status.is_client_error());
        assert_eq!(
            conversation_counts(&est.pool, est.conversation).await,
            before
        );
        assert_eq!((est.launches)(), 1);
        current
    } else if recovery {
        est.hub.registry.connection_id(est.machine_id).unwrap()
    } else {
        est.connection
    };
    if purge {
        assert!(before.input_events > 0);
        purge_stop_events(&est).await;
        before.input_events = 0;
        assert_eq!(
            conversation_counts(&est.pool, est.conversation).await,
            before
        );
        assert_eq!(native_id(&est).await, original);
        assert_eq!(assignment_row(&est.pool, first.command).await, first_charge);
    }
    prepare_resume(&original);
    let post = || {
        client.send(
            Method::POST,
            &resume,
            Some("resume"),
            Some(json!({"continue_queue":!free})),
        )
    };
    let barrier = est.hub.faults.pause_next(Point::BeforeNativeStartSend);
    let response = post().await;
    if response.status.as_u16() != 201 {
        stop_worker(est.shutdown, est.task).await;
        est.hub.shutdown.send(()).unwrap();
        timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
        panic!(
            "owner resume after confirmed normal Stop returned {}: {}",
            response.status,
            String::from_utf8_lossy(&response.body)
        );
    }
    let release = timeout(WAIT, barrier)
        .await
        .expect("resume Start before dequeue")
        .unwrap();
    let replay = post().await;
    assert_eq!(replay.status, response.status);
    assert_eq!(replay.body, response.body);
    let started: StartedExecution = replay.json();
    assert_eq!(started.generation, 2);
    assert_ne!(started.execution_id, est.execution);
    assert!(input().await.status.is_client_error());
    assert!(
        client
            .send(
                Method::POST,
                &resume,
                Some("another"),
                Some(json!({"continue_queue":true}))
            )
            .await
            .status
            .is_client_error()
    );
    let start = stored_native_command(&est.pool, started.command_id).await;
    let mut expected = est.start.clone();
    assert_ne!(expected.command_id, start.command_id);
    expected.command_id = started.command_id.to_string();
    expected.execution_id = started.execution_id.to_string();
    expected.execution_generation = 2;
    let Some(Kind::GoNativeStart(operation)) = &mut expected.kind else {
        panic!("native Start")
    };
    operation.start.as_mut().unwrap().native_conversation_id = original.clone();
    assert_eq!(start, expected);
    release.send(()).unwrap();
    until("second authenticated native Start", async || {
        let facts = facts(&est.pool, started.command_id).await;
        start_evidence(&facts).is_some()
    })
    .await;
    let facts_now = facts(&est.pool, started.command_id).await;
    let evidence = start_evidence(&facts_now).unwrap();
    assert_ne!(evidence.running.0, est.sj_journal);
    est.execution = started.execution_id;
    est.sj_journal = evidence.running.0;
    assert_start_evidence(&facts_now, evidence, est.cj_journal, est.sj_journal);
    assert_eq!(native_id(&est).await, original);
    assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT]);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        ConversationCounts {
            commands: before.commands + 1,
            reservations: before.reservations + 1,
            start_intents: 2,
            ..before
        }
    );

    let delivery = est.hub.faults.pause_next(Point::BeforePrivateDeliveryYield);
    let second = input().await;
    assert_eq!(
        second.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let receipt: canterlot_hub::delivery::SubmittedInput = second.json();
    assert_eq!(receipt.input_seq, 2);
    assert_ne!(receipt.command_id, first.command);
    assert_ne!(receipt.input_id, first.input);
    assert!(receipt.go_confirmed);
    assert_eq!(
        receipt.go_account.as_deref(),
        Some(est.binding.usage_source.as_str())
    );
    let deliver = timeout(WAIT, delivery)
        .await
        .expect("second Input after Ready")
        .unwrap();
    assert_eq!(input().await.body, second.body);
    assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT]);
    let draft = InputDraft {
        command: receipt.command_id,
        input: receipt.input_id,
        ..InputDraft::new(NEXT)
    };
    let mut expected = draft.expected_command(est.conversation, est.execution, &est.binding);
    expected.execution_generation = 2;
    assert_eq!(
        stored_native_command(&est.pool, draft.command).await,
        expected
    );
    deliver.send(()).unwrap();
    until("second distinct turn finished", async || {
        let facts = input_facts(&est.pool, draft.command).await;
        facts.len() == 3
            && command_acknowledged(&est, draft.command, &facts).await
            && slot(&est.pool, est.conversation).await.0 == "free"
    })
    .await;
    for (command, expected) in [
        (est.start.command_id.parse().unwrap(), est.connection),
        (first.command, est.connection),
        (started.command_id, connection),
        (draft.command, connection),
    ] {
        let issued: Vec<Uuid> = sqlx::query_scalar(
            "select connection_id from go_native_transfer_intents where command_id=$1",
        )
        .bind(command)
        .fetch_all(&est.pool)
        .await
        .unwrap();
        assert_eq!(issued, [expected]);
    }
    let charge = assignment_row(&est.pool, draft.command).await;
    assert_eq!(charge.billing, if free { "free" } else { "paid" });
    assert_eq!(charge.state, "completed");
    assert_eq!(charge.account, est.binding.usage_source);
    assert_eq!(charge.completion_seq, (!free).then_some(2));
    assert_eq!(
        charge.completion_profile_id,
        first_charge.completion_profile_id
    );
    assert_eq!(
        charge.completion_binding_revision,
        first_charge.completion_binding_revision
    );
    assert_eq!(
        charge.completion_activation_epoch,
        first_charge.completion_activation_epoch
    );
    assert_eq!(assignment_row(&est.pool, first.command).await, first_charge);
    let counts = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        (
            counts.inputs,
            counts.intents,
            counts.assignments,
            counts.start_intents
        ),
        (2, 2, 2, 2)
    );
    let runs = runs_for_conversation(&est.pool, est.conversation).await;
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|r| r.3.as_deref() == Some("completed") && r.4 && r.5 == 1 && !r.6)
    );
    stop(&est, &client, "stop-second").await;
    assert_eq!(post().await.body, response.body);
    assert_eq!(input().await.body, second.body);
    let history: Value = client
        .send(Method::GET, &format!("{path}/history"), None, None)
        .await
        .json();
    for (id, text) in [(first.input, NATIVE_INPUT_PROMPT), (draft.input, NEXT)] {
        assert!(
            history["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "input"
                    && item["id"] == json!(id)
                    && item["state"] == "accepted"
                    && item["content"][0]["text"] == text)
        );
    }
    stop_worker(est.shutdown, est.task).await;
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 2);
    assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT, NEXT]);
}
