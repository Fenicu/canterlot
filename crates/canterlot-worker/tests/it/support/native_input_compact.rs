//! Ручное сжатие после первого хода владельца на исходных Control и Data.
use super::*;
use canterlot_hub::{
    delivery::control::{CompactOutcome, StopExecutionOutcome},
    session::CAPABILITY_COMPACT_V1,
    testkit::{Method, TestClient},
};
use serde_json::{Value, json};

async fn check_accounting(est: &Established<'_>, free: bool, turns: i64) {
    let load = workload(&est.pool, est.owner, &est.binding).await;
    if free {
        let paid_or_polled: bool = sqlx::query_scalar(
            "select exists(select 1 from quota_turn_assignments where owner_id=$1 and billing='paid')
                 or exists(select 1 from go_usage_poll_state where owner_id=$1 and latest_attempt>0)",
        )
        .bind(est.owner)
        .fetch_one(&est.pool)
        .await
        .unwrap();
        assert!(!paid_or_polled);
        assert_eq!(load, TurnWorkload::default());
    } else {
        let state = load_poll_state(&est.pool, est.owner, &est.binding).await;
        assert_eq!(state.completion_seq, turns);
        assert_eq!(state.covered_completion_seq, 0);
        assert_eq!(
            load,
            TurnWorkload {
                awaiting_reflection_paid: turns.try_into().unwrap(),
                ..Default::default()
            }
        );
    }
}

async fn check_history(client: &TestClient, path: &str, input: Uuid) {
    let history = client
        .send(Method::GET, &format!("{path}/history"), None, None)
        .await;
    assert_eq!(history.status.as_u16(), 200);
    let page: Value = history.json();
    let items = page["items"].as_array().unwrap();
    assert!(items.iter().any(|item| item["kind"] == "input"
        && item["id"] == json!(input)
        && item["state"] == "accepted"
        && item["content"][0]["text"] == NATIVE_INPUT_PROMPT));
    let mut episodes = items.iter().filter(|item| item["kind"] == "compaction");
    let episode = episodes.next().expect("manual compaction in owner history");
    assert_eq!(episode["trigger"], "manual");
    assert_eq!(episode["ok"], true);
    assert!(episodes.next().is_none());
}

async fn check_journals(est: &Established<'_>, id: Uuid) {
    until(
        "acknowledged Compact storage and terminal status",
        async || {
            let sj = input_facts(&est.pool, id).await;
            let cj = facts(&est.pool, id).await;
            assert!(cj.iter().all(|(fact, ..)| fact == "stored"), "{cj:?}");
            assert!(
                sj.iter()
                    .all(|(fact, ..)| matches!(fact.as_str(), "transmission" | "finished")),
                "{sj:?}"
            );
            sj.len() == 2 && command_acknowledged(est, id, &sj).await
        },
    )
    .await;
    let sj = input_facts(&est.pool, id).await;
    assert_eq!(sj[0].0, "transmission");
    assert_eq!(sj[1].0, "finished");
    assert!(sj[0].2 < sj[1].2);
    for (_, journal, seq) in sj {
        let record = record_at(&est.hub, &journal.to_string(), seq.try_into().unwrap())
            .expect("Compact status from the original supervisor");
        assert_eq!(
            record.kind,
            Some(std::mem::discriminant(&Body::CompactionStatus(
                Default::default()
            )))
        );
    }
    let applied: i64 = sqlx::query_scalar(
        "select count(*) from go_native_input_facts f
           join go_native_screened_records h using(command_id, journal_id, seq)
          where f.command_id=$1 and h.outcome='applied' and not h.dispute",
    )
    .bind(id)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(applied, 2);
}

pub(super) async fn exercise(est: Established<'_>, free: bool) -> Uuid {
    assert!(
        est.hub
            .registry
            .has_capability(est.machine_id, CAPABILITY_COMPACT_V1)
    );
    let supervisors = est.guard.members();
    assert_eq!(supervisors.len(), 1);
    let (est, input) = first_http_turn(est).await;
    let first = assignment_row(&est.pool, input.command).await;
    assert_eq!(first.completion_seq, (!free).then_some(1));
    check_accounting(&est, free, 1).await;
    let before = conversation_counts(&est.pool, est.conversation).await;
    let client = http::owner_client(&est.hub);
    let path = format!("/api/v1/conversations/{}", est.conversation);
    let compact = format!("{path}/compact");
    let post = || client.send(Method::POST, &compact, Some("manual-compact"), None);

    // Теряем ответ до выдачи. Повтор тем же ключом не должен открыть вторую выдачу.
    let send = est.hub.faults.pause_next(Point::BeforeCommandSend);
    let response = post().await;
    assert_eq!(
        response.status.as_u16(),
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let CompactOutcome::Requested { command_id: id } = response.json() else {
        panic!("expected a new Compact request");
    };
    let resume = timeout(WAIT, send)
        .await
        .expect("Compact before send")
        .unwrap();
    let replay = post().await;
    assert_eq!(replay.status, response.status);
    assert_eq!(replay.body, response.body);
    let image = operation_image(&est.pool, id).await;
    let command = stored_native_command(&est.pool, id).await;
    assert_eq!(command.command_id, id.to_string());
    assert_eq!(command.execution_id, est.start.execution_id);
    assert_eq!(command.execution_generation, est.start.execution_generation);
    assert_eq!(command.dispatch_attempt, 1);
    let Some(Kind::GoNativeCompact(body)) = &command.kind else {
        panic!("expected native Compact");
    };
    assert_eq!(body.binding.as_ref(), Some(&est.binding));
    assert!(body.compact.is_some());
    let assigned = assignment_row(&est.pool, id).await;
    assert_eq!(assigned.billing, if free { "free" } else { "paid" });
    assert_eq!(assigned.state, "assigned");
    assert_eq!(assigned.completion_seq, None);
    assert!(facts(&est.pool, id).await.is_empty());
    assert!(input_facts(&est.pool, id).await.is_empty());
    resume.send(()).unwrap();

    check_journals(&est, id).await;
    let replay = post().await;
    assert_eq!(replay.status, response.status);
    assert_eq!(replay.body, response.body);
    heartbeat(&est, est.connection).await;
    assert_eq!(est.session.data_attaches(), 1);
    assert_eq!(est.hub.faults.hellos().len(), 1);
    assert_eq!(est.guard.members(), supervisors);
    assert_eq!(operation_image(&est.pool, id).await, image);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        ConversationCounts {
            commands: before.commands + 1,
            reservations: before.reservations + 1,
            assignments: before.assignments + 1,
            ..before
        }
    );
    let completed = assignment_row(&est.pool, id).await;
    assert_eq!(completed.state, "completed");
    assert_eq!(completed.billing, assigned.billing);
    assert_eq!(completed.account, est.binding.usage_source);
    assert_eq!(completed.harness, est.binding.harness);
    assert_eq!(completed.completion_seq, (!free).then_some(2));
    assert!(completed.transmission_started_at.is_some() && completed.completed_at.is_some());
    if !free {
        assert_eq!(completed.completion_machine_id, Some(est.machine_id));
        assert_eq!(
            completed.completion_profile_id,
            Some(est.binding.source_profile_id.parse().unwrap())
        );
        assert_eq!(
            completed.completion_binding_revision,
            Some(est.binding.source_binding_revision.parse().unwrap())
        );
        assert_eq!(
            completed.completion_account_revision,
            Some(est.binding.account_revision)
        );
        assert_eq!(completed.completion_restore_generation, Some(est.restore));
        assert_eq!(
            completed.completion_activation_epoch,
            first.completion_activation_epoch
        );
        assert!(completed.completion_activation_epoch.is_some());
    }
    check_accounting(&est, free, 2).await;
    check_history(&client, &path, input.input).await;
    let stop = client
        .send(
            Method::POST,
            &format!("{path}/stop"),
            Some("stop"),
            Some(json!({"force":true})),
        )
        .await;
    assert_eq!(stop.status.as_u16(), 200);
    assert!(matches!(
        stop.json(),
        StopExecutionOutcome::Requested { force: true, .. }
    ));
    wait_stopped(&est).await;
    check_history(&client, &path, input.input).await;
    assert_eq!(assignment_row(&est.pool, id).await, completed);
    assert_eq!(assignment_row(&est.pool, input.command).await, first);
    check_accounting(&est, free, 2).await;

    stop_worker(est.shutdown, est.task).await;
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!((est.prompts)(), [NATIVE_INPUT_PROMPT]);
    assert_single_start(&est.hub.faults, &est.start, est.connection);
    let sent: Vec<_> = est
        .hub
        .faults
        .commands()
        .into_iter()
        .filter(|trace| trace.kind == command.kind.as_ref().map(std::mem::discriminant))
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].command_id, command.command_id);
    assert_eq!(sent[0].connection_id, est.connection);
    assert_eq!(sent[0].dispatch_attempt, 1);
    let store = WorkerStore::open(&est.config.data_dir).unwrap();
    let ownership = store.ownership().get(est.execution).unwrap();
    assert_eq!(ownership.phase, OwnershipPhase::Released as i32);
    let receipt = store.command_state(&command.command_id).unwrap().unwrap();
    assert_eq!(receipt.attempt, 1);
    assert_eq!(receipt.class, ReceiptClass::Stored);
    assert!(receipt.terminal);
    id
}
