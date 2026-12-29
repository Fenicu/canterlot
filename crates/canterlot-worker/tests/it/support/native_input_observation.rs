//! Отдельный процесс сопровождения удерживает проверку ровно одной команды.
//! Закрытие его конца сокета означает, что будущее проверки уже уничтожено.
use super::*;
use canterlot_hub::testkit::InputObservationCurrency;
use canterlot_proto::{
    go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1,
    worker::v1::{GoNativeInputDisposition as Disposition, GoNativeInputReceipt as Receipt},
};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::UnixListener};

async fn idle_checkpoint(est: &Established<'_>) -> u64 {
    let path = est
        .config
        .data_dir
        .join("executions")
        .join(est.execution.to_string())
        .join("sj");
    let mut through = None;
    // Отложенный ACK меняет срез SJ. Дожидаемся его записи до пробы.
    until("durable idle SJ acknowledgement", async || {
        let idle: bool = sqlx::query_scalar(
            "select state='running' and phase is not distinct from 'awaiting_input'
             from executions where id=$1",
        )
        .bind(est.execution)
        .fetch_one(&est.pool)
        .await
        .unwrap();
        if idle
            && let Ok(sj) = canterlot_journal::Journal::open_read_only(&path)
            && sj.id().0 == est.sj_journal
            && !sj.incomplete()
            && sj.last_seq() == sj.acked_seq()
            && sj.last_seq() > 0
        {
            through = Some(sj.last_seq());
            return true;
        }
        false
    })
    .await;
    through.unwrap()
}

async fn assert_pending(est: &Established<'_>, input: &SubmittedInput, issue: &CommittedIssue) {
    let draft = &input.draft;
    assert!((est.prompts)().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!(operation_image(&est.pool, draft.command).await, issue.image);
    assert_eq!(
        assignment_row(&est.pool, draft.command).await,
        input.assigned
    );
    assert_eq!(
        slot(&est.pool, est.conversation).await,
        ("dispatching".into(), Some(draft.input), Some(1))
    );
    assert_eq!(input_row(&est.pool, draft.input).await.state, "on_machine");
    assert_eq!(
        input_record_counts(&est.hub, &input.input_command_id),
        (1, 0)
    );
    assert!(input_facts(&est.pool, draft.command).await.is_empty());
    assert!(
        runs_for_conversation(&est.pool, est.conversation)
            .await
            .is_empty()
    );
    assert_eq!(
        workload(&est.pool, est.owner, &est.binding).await,
        TurnWorkload {
            active_paid: 1,
            awaiting_reflection_paid: 0,
            free: 0,
            uncertain_paid: 0
        }
    );
}

async fn observations(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar(
        "select to_jsonb(o) || jsonb_build_object('request_id',p.request_id,'command_id',i.command_id)
           from go_native_input_observations o
           join go_native_input_probes p using(issuance_id)
           join go_native_transfer_intents i using(issuance_id)",
    )
        .fetch_all(pool)
        .await
        .unwrap()
}

pub(super) async fn exercise(mut est: Established<'_>, path: InputPath) {
    let through = idle_checkpoint(&est).await;
    let supervisors = est.guard.members();
    assert_eq!(supervisors.len(), 1);
    let input = submit_direct_input(&est).await;
    let draft = &input.draft;
    // Занимаем одно место обычного Control до публикации Ready, как при
    // одновременном heartbeat. Остальные сценарии оставляем без нагрузки.
    let winning = probe_persisted(&est, &input, "observed", path == InputPath::Prevent).await;
    let (issue, grant) = commit_original_issue(&est, &input, winning).await;
    let offer = grant.issuance_id();
    let request: Uuid = sqlx::query_scalar(
        "select request_id from go_native_input_probes
          where issuance_id=$1 and format_version=1 and proof_version=1",
    )
    .bind(offer)
    .fetch_one(&est.pool)
    .await
    .expect("persisted reconcilable Ready");
    let observer = grant.observer().expect("original observer");
    let duplicate = grant.observer().expect("same original slot");
    let stale = grant.observer().unwrap();
    let socket = est
        .config
        .data_dir
        .join(format!("verify-{}", draft.command));
    let listener = UnixListener::bind(socket).unwrap();
    deliver_committed_issue(&est, &input, &issue, grant).await;
    let (mut held, _) = timeout(WAIT, listener.accept())
        .await
        .expect("exact verification")
        .unwrap();
    assert_eq!(
        held.peer_cred().unwrap().pid(),
        Some(supervisors[0].0 as i32)
    );
    let mut identity = [0; 16];
    timeout(WAIT, held.read_exact(&mut identity))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(Uuid::from_bytes(identity), offer);
    assert_eq!(
        timeout(WAIT, held.read_u64()).await.unwrap().unwrap(),
        through
    );
    until("original CJ applied and acknowledged", async || {
        journals_acknowledged(&est, draft, &[]).await
    })
    .await;
    let stored = facts(&est.pool, draft.command).await;
    let counts = conversation_counts(&est.pool, est.conversation).await;
    let poll = load_poll_state(&est.pool, est.owner, &est.binding).await;
    assert_pending(&est, &input, &issue).await;
    heartbeat(&est, est.connection).await;
    assert_eq!(est.session.data_attaches(), 1);
    let limits = LimitsConfig::default();
    let budget = Duration::from_secs(5);
    let pending = observer
        .start(&est.pool, &limits, budget)
        .await
        .expect("observation admitted");
    assert!(duplicate.start(&est.pool, &limits, budget).await.is_none());
    // EOF приходит только после отзыва подготовки. Не отпускаем проверку
    // раньше этого сигнала и не принимаем таймаут за доказательство отзыва.
    let mut byte = [0];
    assert_eq!(
        timeout(WAIT, held.read(&mut byte))
            .await
            .expect("retired preparation")
            .unwrap(),
        0
    );
    drop(held);
    drop(listener);
    let mut recorded = None;
    let connection = if matches!(path, InputPath::Lose | InputPath::HttpLose) {
        // Ответ может находиться в пути или уже ждать получателя. В обоих
        // случаях замена связи до проверки лишает его доказательной силы.
        est.hub.faults.fail_control(tonic::Code::Unavailable);
        until("replacement Control", async || {
            est.hub
                .registry
                .connection_id(est.machine_id)
                .is_some_and(|id| id != est.connection)
        })
        .await;
        let (replacement, _) = wait_live_catalog(
            &est.hub,
            &est.pool,
            est.owner,
            est.machine_id,
            est.restore,
            &est.binding,
            "replacement live catalog",
        )
        .await;
        wait_live(&mut est.state, "replacement live").await;
        assert_ne!(replacement, est.connection);
        assert!(est.session.data_attaches() > 1);
        assert!(
            !est.hub
                .registry
                .has_capability(est.machine_id, CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1)
        );
        if path == InputPath::HttpLose {
            assert!(pending.wait_and_record().await.unwrap().is_none());
        } else {
            assert!(pending.wait().await.is_none());
        }
        assert!(observations(&est.pool).await.is_empty());
        replacement
    } else if path == InputPath::HttpPrevent {
        assert!(observations(&est.pool).await.is_empty());
        let proof = pending.wait_and_record().await.unwrap();
        if let Some(proof) = proof {
            assert_eq!(proof.issuance_id(), offer);
            assert_eq!(
                proof.revalidate().await.unwrap(),
                InputObservationCurrency::Current
            );
            assert_eq!(control_for(&est, est.connection), est.control_now);
            assert_eq!(est.session.data_attaches(), 1);
            // После отзыва подготовки за Stored нет новых записей CJ.
            // Границу SJ уже подтвердил сам процесс сопровождения.
            let cj = canterlot_journal::Journal::open_read_only(&est.config.data_dir.join("cj"))
                .unwrap();
            assert_eq!(cj.id().0, est.cj_journal);
            assert!(!cj.incomplete());
            assert_eq!(cj.last_seq(), u64::try_from(stored[0].2).unwrap());
            let expected = json!({
                "command_id": draft.command, "request_id": request,
                "issuance_id": offer, "observation_id": proof.observation_id(),
                "receipt": "exact_handoff", "frame_observed": true,
                "cj_through": cj.last_seq(), "cj_head": cj.last_seq(), "stored_seq": stored[0].2,
                "sj_through": through, "sj_head": through,
            });
            assert_eq!(
                observations(&est.pool).await.as_slice(),
                std::slice::from_ref(&expected)
            );
            recorded = Some((proof, expected));
        } else {
            // До Stop оставляем в отчёте только классы записей и их позиции.
            let screen: Vec<(bool, i64, String, String)> = sqlx::query_as(
                "select command_id=$1, seq, class, outcome from go_native_screened_records
                  order by journal_id, seq",
            )
            .bind(draft.command)
            .fetch_all(&est.pool)
            .await
            .unwrap();
            eprintln!(
                "missing prevention proof at SJ {through}, screen (input, seq, class, outcome): {screen:?}"
            );
        }
        est.connection
    } else {
        let candidate = pending
            .wait()
            .await
            .expect("original provisional observation");
        assert_eq!(candidate.fence, testkit::GrantFence::Attempted);
        assert_eq!(candidate.scope, input.scope);
        assert_eq!(candidate.operation, draft.operation);
        assert_eq!(candidate.conversation, est.conversation);
        assert_eq!(candidate.input, draft.input);
        assert_eq!(candidate.disposition, Disposition::Prevented);
        let reply = candidate.reply;
        assert_eq!(reply.disposition, Disposition::Prevented as i32);
        assert_eq!(reply.receipt, Receipt::ExactHandoff as i32);
        let observed = reply.observation.unwrap();
        assert_eq!(observed.offer_id, offer.to_string());
        assert_eq!(observed.sj_journal_id, est.sj_journal.to_string());
        let probe = observed.correlation.unwrap();
        assert_eq!(probe.request_id, request.to_string());
        assert_eq!(probe.command_id, input.input_command_id);
        assert_eq!(probe.dispatch_attempt, 1);
        assert_eq!(probe.execution_id, est.execution.to_string());
        assert_eq!(probe.execution_generation, 1);
        let cj = reply.cj.unwrap();
        assert_eq!(cj.journal_id, est.cj_journal.to_string());
        assert!(cj.last_seq >= u64::try_from(stored[0].2).unwrap());
        let sj = reply.sj.unwrap();
        assert_eq!(sj.journal_id, est.sj_journal.to_string());
        assert_eq!(sj.through_seq, Some(through));
        assert_eq!(sj.frame_observed, Some(true));
        assert_eq!(sj.intent_seq, None);
        let start = start_evidence(&est.established_facts).unwrap();
        assert_eq!(candidate.cj_hello.journal_id, cj.journal_id);
        assert!(candidate.sj_hello.is_none());
        assert_eq!(
            candidate.cj_lower_bound.last_seq,
            u64::try_from(start.stored.1).unwrap()
        );
        assert_eq!(
            candidate.sj_lower_bound.last_seq,
            u64::try_from(start.running.1).unwrap()
        );
        assert_eq!(control_for(&est, est.connection), est.control_now);
        assert_eq!(est.session.data_attaches(), 1);
        est.connection
    };
    assert!(stale.start(&est.pool, &limits, budget).await.is_none());
    heartbeat(&est, connection).await;
    assert_eq!(est.guard.members(), supervisors);
    assert_eq!(idle_checkpoint(&est).await, through);
    assert_pending(&est, &input, &issue).await;
    assert_eq!(facts(&est.pool, draft.command).await, stored);
    assert_eq!(
        conversation_counts(&est.pool, est.conversation).await,
        counts
    );
    assert_eq!(
        load_poll_state(&est.pool, est.owner, &est.binding).await,
        poll
    );
    let stop = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: est.execution.to_string(),
        execution_generation: 1,
        kind: Some(Kind::StopExecution(StopExecution { force: true })),
    };
    est.hub
        .registry
        .command_sender(est.machine_id)
        .unwrap()
        .try_send(frame(stop))
        .unwrap();
    until(
        "Stop closed original SJ and supervisor exited",
        async || {
            est.guard.members().is_empty() && sqlx::query_scalar::<_, bool>(
            "select exists(select from journal_cursors j join executions e on e.id=j.execution_id
             where e.id=$1 and j.journal_id=$2 and j.closed and e.state='stopped')",
        ).bind(est.execution).bind(est.sj_journal).fetch_one(&est.pool).await.unwrap()
        },
    )
    .await;
    heartbeat(&est, connection).await;
    let was_recorded = recorded.is_some();
    if let Some((proof, expected)) = recorded {
        assert_eq!(
            proof.revalidate().await.unwrap(),
            InputObservationCurrency::Historical
        );
        assert_eq!(observations(&est.pool).await, [expected]);
    } else {
        assert!(observations(&est.pool).await.is_empty());
    }
    assert_eq!(
        input_record_counts(&est.hub, &input.input_command_id),
        (1, 0)
    );
    stop_worker(est.shutdown, est.task).await;
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 1);
    assert!((est.prompts)().is_empty());
    let store = WorkerStore::open(&est.config.data_dir).unwrap();
    assert_eq!(
        store.ownership().get(est.execution).unwrap().phase,
        OwnershipPhase::Released as i32
    );
    let receipt = store
        .command_state(&input.input_command_id)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.class, ReceiptClass::Stored);
    assert_eq!(receipt.attempt, 1);
    assert!(!receipt.transmitted);
    assert_eq!(
        was_recorded,
        path == InputPath::HttpPrevent,
        "only an authenticated Prevented handoff on the original connection must be recorded"
    );
}
