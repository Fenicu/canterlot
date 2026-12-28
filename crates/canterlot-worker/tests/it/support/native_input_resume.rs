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

pub(super) async fn exercise(
    est: Established<'_>,
    free: bool,
    purge: bool,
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
    stop(&est, &client, "stop-first").await;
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
    off.release = ReleaseGates::RELEASE;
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
