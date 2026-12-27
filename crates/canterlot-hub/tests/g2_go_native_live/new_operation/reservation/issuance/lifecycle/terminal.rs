use super::*;

fn ended(n: &Native, value: &str, outcome: &str) -> Body {
    Body::ExecutionState(pb::ExecutionState {
        execution_id: n.execution.to_string(),
        generation: 1,
        state: value.into(),
        outcome: outcome.into(),
        ..Default::default()
    })
}

fn closed(n: &Native, reason: &str) -> Body {
    Body::JournalClosed(pb::JournalClosed {
        execution_id: n.execution.to_string(),
        generation: 1,
        reason: reason.into(),
    })
}

async fn issue_input(n: &Native) -> Draft {
    let draft = Draft::new("synthetic terminal native input");
    n.submit(&draft).await.unwrap();
    assert_eq!(
        n.issue(&draft, Uuid::now_v7()).await.unwrap(),
        Some(NativeIssueOutcome::Issued)
    );
    draft
}

async fn assert_dispatching(n: &Native, draft: &Draft) {
    assert_eq!(
        slot(n).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
}

async fn assert_retired(n: &Native, draft: &Draft, journal_seq: i64, terminal_state: &str) {
    let proof: (String, bool, i64) = sqlx::query_as(
        "select e.state, j.closed, j.committed_seq from executions e
          join journal_cursors j on j.execution_id=e.id where j.journal_id=$1 and e.id=$2",
    )
    .bind(n.sj.unwrap())
    .bind(n.execution)
    .fetch_one(&n.f.pool)
    .await
    .unwrap();
    assert_eq!(proof, (terminal_state.into(), true, journal_seq));
    assert_eq!(
        slot(n).await,
        ("free".into(), None, None),
        "definitive closure must release the exact native Dispatching slot"
    );
    assert!(
        stored_pauses(n).await.contains(&uncertainty(draft)),
        "queue must surface unresolved delivery"
    );
    let pending = workload(&n.f).await;
    assert_eq!(
        (pending.active_paid, pending.awaiting_reflection_paid),
        (1, 0)
    );
    assert_eq!(finished_events(n, draft.command).await, 0);
}

fn uncertainty(draft: &Draft) -> serde_json::Value {
    serde_json::json!({"reason":"unconfirmed_delivery","input_id":draft.input})
}

#[tokio::test]
async fn stored_only_retires_on_original_sj_close_with_stop_and_charge_preserved() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    let issued_assignment = assignment(&n, draft.command).await;
    assert_eq!(issued_assignment, ("assigned".into(), None, None));
    assert_eq!(input_state(&n, draft.input).await.0, "on_machine");

    let StopOutcome::Requested {
        withdraw_command_id: Some(withdraw),
        ..
    } = request_stop(
        &n.f.pool,
        n.owner(),
        n.conversation,
        "terminal-stop",
        Uuid::now_v7(),
    )
    .await
    .unwrap()
    else {
        panic!("Stop must create the exact Withdraw");
    };
    assert!(matches!(
        request_stop_execution(
            &n.f.pool,
            n.owner(),
            n.conversation,
            false,
            "terminal-stop-execution",
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        StopExecutionOutcome::Requested { .. }
    ));
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "stopped", "user_stop"),
        ],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    let prior_pauses = stored_pauses(&n).await;
    assert!(prior_pauses.contains(&serde_json::json!({"reason":"user_stop"})));

    n.commit_ingest(JournalKind::Sj, sj, 6, vec![closed(&n, "user_stop")])
        .await;
    assert_retired(&n, &draft, 6, "stopped").await;
    let pauses = stored_pauses(&n).await;
    assert!(prior_pauses.iter().all(|pause| pauses.contains(pause)));
    assert_eq!(assignment(&n, draft.command).await, issued_assignment);
    assert_eq!(control_state(&n, withdraw).await.0, "pending");
    let _ = reading_now(&n.f).await;
    assert_eq!(workload(&n.f).await.active_paid, 1);

    trash_reserved_chat(&n.f, n.conversation).await;
    purge_reserved_chat(&n.f, n.conversation).await;
    let archived: Vec<String> =
        sqlx::query_scalar("select to_jsonb(w)::text from go_purged_paid_workload w")
            .fetch_all(&n.f.pool)
            .await
            .unwrap();
    assert_eq!(archived.len(), 1);
    assert!(archived[0].contains(MAIN.1));
    assert!(!archived[0].contains(&id));
}

#[tokio::test]
async fn grant_only_retires_before_late_cj_storage_and_clean_cancel() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let id = draft.command.to_string();
    assert_eq!(journal_cursor(&n, n.cj).await, Some(1));
    assert_eq!(input_state(&n, draft.input).await.0, "dispatched");
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "terminal-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("Cancel must target the issued attempt");
    };

    let sj_tail = || {
        vec![
            state(n.execution, "stopping"),
            ended(&n, "stopped", "machine_shutdown"),
            closed(&n, "machine_shutdown"),
        ]
    };
    n.commit_ingest(JournalKind::Sj, sj, 4, sj_tail()).await;
    assert_retired(&n, &draft, 6, "stopped").await;
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );
    let before_replay = n.snapshot().await;
    n.commit_ingest(JournalKind::Sj, sj, 4, sj_tail()).await;
    assert_eq!(n.snapshot().await, before_replay);
    let retry = canterlot_hub::conversations::submit_message(
        &n.f.pool,
        canterlot_hub::conversations::SubmitMessage {
            owner_id: n.owner(),
            conversation_id: n.conversation,
            key: "terminal-retry".into(),
            content: content("synthetic replay"),
            attachment_ids: vec![],
            retry_of: Some(draft.input),
            received_at: n.f.now().await,
        },
        Uuid::now_v7(),
    )
    .await;
    assert!(
        matches!(
            retry,
            Err(canterlot_hub::delivery::SubmitError::InvalidRequest {
                reason: "invalid_retry"
            })
        ),
        "{retry:?}"
    );
    assert_eq!(n.snapshot().await, before_replay);

    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        2,
        vec![stored(&id, 1), cancel_won(&id, 2)],
    )
    .await;
    assert_retired(&n, &draft, 6, "stopped").await;
    assert_eq!(control_state(&n, cancel_command_id).await.0, "pending");
    n.commit_ingest(JournalKind::Cj, n.cj, 4, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(input_state(&n, draft.input).await.0, "cancelled");
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(
        control_state(&n, cancel_command_id).await,
        ("completed".into(), serde_json::json!({"cancelled":true}))
    );
    n.commit_ingest(JournalKind::Cj, n.cj, 4, vec![cancel_won(&id, 1)])
        .await;
    assert_eq!(workload(&n.f).await.active_paid, 0);
}

#[tokio::test]
async fn transmitted_without_acceptance_retires_only_after_worker_confirms_death() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let id = draft.command.to_string();
    n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![stored(&id, 1)])
        .await;
    n.commit_ingest(JournalKind::Sj, sj, 4, vec![transmission(&id, 1)])
        .await;
    let charged = assignment(&n, draft.command).await;
    assert_eq!(charged.0, "active");
    assert!(charged.1.is_some());
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![state(n.execution, "owner_lost"), unconfirmed(&id, 1)],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    assert_eq!(assignment(&n, draft.command).await, charged);

    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        5,
        vec![ended(&n, "failed", "supervisor_died")],
    )
    .await;
    assert_retired(&n, &draft, 4, "failed").await;
    assert_eq!(assignment(&n, draft.command).await, charged);
    n.commit_ingest(JournalKind::Sj, sj, 5, vec![accepted(&id, 1)])
        .await;
    assert_retired(&n, &draft, 5, "failed").await;
    assert_eq!(assignment(&n, draft.command).await, charged);
}

#[tokio::test]
async fn loss_or_a_second_sj_close_without_retirement_cannot_free_the_slot() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let other = Uuid::now_v7();
    n.commit_ingest(
        JournalKind::Sj,
        other,
        1,
        vec![opened(n.execution), closed(&n, "stopped")],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    let n = report_sj(n, sj, 0).await;
    assert_dispatching(&n, &draft).await;
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        2,
        vec![state(n.execution, "owner_lost")],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        3,
        vec![ended(&n, "failed", "supervisor_died")],
    )
    .await;
    assert_retired(&n, &draft, 3, "failed").await;
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );
}

#[tokio::test]
async fn terminal_slot_release_rolls_back_with_the_sj_cursor() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "failed", "crashed"),
        ],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    sqlx::raw_sql(
        "create function fail_terminal_cursor() returns trigger language plpgsql as $$
         begin
           if new.closed and new.committed_seq = 6 then
               raise exception 'synthetic terminal cursor failure';
           end if;
           return new;
         end $$;
         create trigger fail_terminal_cursor before update on journal_cursors
         for each row execute function fail_terminal_cursor();",
    )
    .execute(&n.f.pool)
    .await
    .unwrap();
    let failed = n
        .ingest(JournalKind::Sj, sj, 6, vec![closed(&n, "crashed")])
        .await;
    assert!(failed.is_err(), "{failed:?}");
    assert_dispatching(&n, &draft).await;
    assert_eq!(journal_cursor(&n, sj).await, Some(5));
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );

    sqlx::query("drop trigger fail_terminal_cursor on journal_cursors")
        .execute(&n.f.pool)
        .await
        .unwrap();
    n.commit_ingest(JournalKind::Sj, sj, 6, vec![closed(&n, "crashed")])
        .await;
    assert_retired(&n, &draft, 6, "failed").await;
}

#[tokio::test]
async fn drained_terminal_sj_can_be_retired_by_cj_after_death_before_close_record() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "stopped", "force_stopped"),
        ],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        2,
        vec![ended(&n, "failed", "supervisor_died")],
    )
    .await;
    assert_eq!(
        slot(&n).await,
        ("free".into(), None, None),
        "definitive closure must release the exact native Dispatching slot"
    );
    assert_retired(&n, &draft, 5, "stopped").await;
}

#[tokio::test]
async fn cj_rejection_before_closure_keeps_charge_without_terminal_pause() {
    cj_rejection_around_closure(false).await;
}

#[tokio::test]
async fn late_cj_rejection_keeps_charge_and_only_clears_its_pause() {
    cj_rejection_around_closure(true).await;
}

async fn cj_rejection_around_closure(late: bool) {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let id = draft.command.to_string();
    if !late {
        n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![rejected(&id, 1)])
            .await;
        assert_eq!(slot(&n).await, ("free".into(), None, None));
    }
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "failed", "crashed"),
            closed(&n, "crashed"),
        ],
    )
    .await;
    if late {
        assert_retired(&n, &draft, 6, "failed").await;
        let other = Uuid::now_v7();
        let foreign_pause = serde_json::json!({"reason":"unconfirmed_delivery","input_id":other});
        sqlx::query(
            "update queue_state set run_slot='dispatching',run_slot_input_id=$2,
                                        run_slot_attempt=2,pause_reasons=pause_reasons||$3
                  where conversation_id=$1",
        )
        .bind(n.conversation)
        .bind(other)
        .bind(serde_json::json!([foreign_pause]))
        .execute(&n.f.pool)
        .await
        .unwrap();
        n.commit_ingest(JournalKind::Cj, n.cj, 2, vec![rejected(&id, 2)])
            .await;
        assert!(stored_pauses(&n).await.contains(&uncertainty(&draft)));
        n.commit_ingest(JournalKind::Cj, n.cj, 3, vec![rejected(&id, 1)])
            .await;
        assert_eq!(slot(&n).await, ("dispatching".into(), Some(other), Some(2)));
        assert!(stored_pauses(&n).await.contains(&foreign_pause));
    }
    assert_eq!(input_state(&n, draft.input).await.0, "rejected");
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(assignment(&n, draft.command).await.0, "uncertain");
    assert_eq!(assignment(&n, draft.command).await.2, None);
    assert_eq!(workload(&n.f).await.active_paid, 1);
}

#[tokio::test]
async fn original_sj_close_does_not_clear_a_different_slot_attempt() {
    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    sqlx::query("update queue_state set run_slot_attempt=2 where conversation_id=$1")
        .bind(n.conversation)
        .execute(&n.f.pool)
        .await
        .unwrap();
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "stopped", "normal_exit"),
            closed(&n, "normal_exit"),
        ],
    )
    .await;
    assert_eq!(
        slot(&n).await,
        ("dispatching".into(), Some(draft.input), Some(2))
    );
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(
        assignment(&n, draft.command).await,
        ("assigned".into(), None, None)
    );
}

#[tokio::test]
async fn admin_resolution_without_confirmed_death_does_not_retire_native_input() {
    let n = Native::new(testkit::db().await).await;
    let draft = issue_input(&n).await;
    n.commit_ingest(
        JournalKind::Cj,
        n.cj,
        2,
        vec![
            state(n.execution, "owner_lost"),
            ended(&n, "failed", "admin_resolved"),
        ],
    )
    .await;
    assert_dispatching(&n, &draft).await;
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(assignment(&n, draft.command).await.0, "assigned");
}

#[tokio::test]
async fn cj_cancel_and_sj_closure_serialize_on_the_same_queue() {
    use super::super::locks;

    let n = Native::new(testkit::db().await).await;
    let sj = n.sj.unwrap();
    let draft = issue_input(&n).await;
    let CancelOutcome::CancelRequested { cancel_command_id } = cancel_input(
        &n.f.pool,
        n.owner(),
        draft.input,
        "concurrent-terminal-cancel",
        Uuid::now_v7(),
    )
    .await
    .unwrap() else {
        panic!("Cancel must target the issued attempt");
    };
    n.commit_ingest(
        JournalKind::Sj,
        sj,
        4,
        vec![
            state(n.execution, "stopping"),
            ended(&n, "failed", "crashed"),
        ],
    )
    .await;

    let mut writer = n.f.pool.begin().await.unwrap();
    let holder = locks::hold_queue(&mut writer, n.conversation).await;
    let mut observer = n.f.pool.acquire().await.unwrap();
    let sj_pool = locks::dedicated_pool(&n.f.pool, 1).await;
    let cj_pool = locks::dedicated_pool(&n.f.pool, 1).await;
    let sj_pid = locks::pid(&mut sj_pool.acquire().await.unwrap()).await;
    let cj_pid = locks::pid(&mut cj_pool.acquire().await.unwrap()).await;
    let credential = Sha256::digest(n.f.machine.token.as_bytes());
    let machine = n.f.scope().machine;
    let sj_ingest = Ingest::new(sj_pool);
    let cj_ingest = Ingest::new(cj_pool);
    let close_batch = batch(sj, 6, vec![closed(&n, "crashed")]);
    let cancel_batch = batch(n.cj, 2, vec![cancel_won(&draft.command.to_string(), 1)]);
    let closing = sj_ingest.apply_batch(machine, &credential, JournalKind::Sj, &close_batch);
    let cancelling = cj_ingest.apply_batch(machine, &credential, JournalKind::Cj, &cancel_batch);
    const SJ_QUEUE: &str = "select q.conversation_id from queue_state q join executions e on e.conversation_id = q.conversation_id join conversations c on c.id = q.conversation_id where e.id = $1 and c.machine_id = $2 for update of q";
    tokio::pin!(closing, cancelling);
    wait_queue_exact(
        &mut observer,
        sj_pid,
        holder,
        n.conversation,
        "sj_terminal_queue",
        SJ_QUEUE,
        &mut closing,
    )
    .await
    .expect("SJ closure waits on the exact queue");
    wait_queue_exact(
        &mut observer,
        cj_pid,
        holder,
        n.conversation,
        "cj_cancel_queue",
        MATERIALIZE_QUEUE,
        &mut cancelling,
    )
    .await
    .expect("CJ cancellation waits on the exact queue");
    writer.commit().await.unwrap();
    let (closed, cancelled) = timeout(WAIT, async { tokio::join!(closing, cancelling) })
        .await
        .expect("both journal transactions finish");
    assert_eq!(closed.unwrap(), IngestOutcome::Committed { up_to_seq: 6 });
    assert_eq!(
        cancelled.unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    assert_eq!(slot(&n).await, ("free".into(), None, None));
    assert!(!stored_pauses(&n).await.contains(&uncertainty(&draft)));
    assert_eq!(
        control_state(&n, cancel_command_id).await.1["cancelled"],
        true
    );
    assert_eq!(assignment(&n, draft.command).await.0, "cancelled");
    assert_eq!(workload(&n.f).await.active_paid, 0);
}
