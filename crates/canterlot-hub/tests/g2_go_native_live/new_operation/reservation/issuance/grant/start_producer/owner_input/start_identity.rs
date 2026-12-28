use super::*;

const KEY_INPUT: &str = "first-paid-input";

#[derive(Clone, Copy)]
enum Stream {
    Cj,
    Sj,
}

impl Chat {
    fn cj(&self) -> Uuid {
        self.native.worker.f.peer.journal.parse().unwrap()
    }

    fn start_id(&self) -> Uuid {
        self.native.start.command_id.parse().unwrap()
    }

    pub(super) async fn cj_record(&mut self, seq: u64, body: Body, head: u64) {
        let peer = &mut self.native.worker.f.peer;
        let records = single_record(peer.journal.parse().unwrap(), seq, body);
        peer.tx
            .send(pb::ControlUp {
                msg: Some(Up::CjRecords(records)),
            })
            .await
            .unwrap();
        loop {
            let frame = next_down(peer).await;
            assert!(!is_input_frame(frame.msg.as_ref()));
            if let Some(pb::control_down::Msg::CjAck(ack)) = frame.msg
                && ack.journal_id == peer.journal
            {
                assert_eq!(ack.up_to_seq, head);
                break;
            }
        }
    }

    async fn advance_start_journal(&mut self, stream: Stream) {
        match stream {
            Stream::Cj => {
                let unrelated = Uuid::now_v7().to_string();
                self.cj_record(2, stored_body(&unrelated, 1), 2).await;
            }
            Stream::Sj => {
                self.journal(
                    4,
                    vec![Body::AdapterDiagnostic(pb::AdapterDiagnostic {
                        execution_id: self.native.execution.to_string(),
                        ..Default::default()
                    })],
                )
                .await;
            }
        }
    }

    async fn replay_start(&mut self, stream: Stream, exact: bool) {
        match stream {
            Stream::Cj => {
                let attempt = if exact { 1 } else { 2 };
                self.cj_record(1, stored_body(&self.native.start.command_id, attempt), 2)
                    .await;
            }
            Stream::Sj => {
                let mut running = launch_body(self.native.execution).pop().unwrap();
                if let Body::ExecutionState(fact) = &mut running
                    && !exact
                {
                    fact.state = "starting".into();
                }
                self.send_sj(single_record(self.sj, 3, running), 4).await;
            }
        }
    }

    async fn assert_start_evidence(&self) {
        let f = &self.native.worker.f;
        let facts: Vec<(String, Uuid, i64)> = sqlx::query_as(
            "select fact,journal_id,seq from go_native_journal_facts
              where command_id=$1 and fact in ('opened','running','starting','stored')
              order by fact",
        )
        .bind(self.start_id())
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            facts,
            [
                ("opened".into(), self.sj, 1),
                ("running".into(), self.sj, 3),
                ("starting".into(), self.sj, 2),
                ("stored".into(), self.cj(), 1),
            ],
            "the prior positive facts must survive the authenticated replay"
        );
        let applied: Vec<(Uuid, i64, String, String, bool)> = sqlx::query_as(
            "select journal_id,seq,class,outcome,equality_tag is not null
               from go_native_screened_records where command_id=$1 and not dispute
              order by journal_id,seq",
        )
        .bind(self.start_id())
        .fetch_all(&f.pool)
        .await
        .unwrap();
        let mut expected = vec![
            (self.cj(), 1, "stored".into(), "applied".into(), true),
            (self.sj, 1, "opened".into(), "applied".into(), true),
            (self.sj, 2, "state".into(), "applied".into(), true),
            (self.sj, 3, "state".into(), "applied".into(), true),
        ];
        expected.sort();
        assert_eq!(applied, expected);
    }

    async fn disputes(&self) -> Vec<(Uuid, Uuid, i64, String, bool)> {
        let f = &self.native.worker.f;
        sqlx::query_as(
            "select s.command_id,s.journal_id,s.seq,s.class,s.equality_tag is null
               from go_native_screened_records s join go_native_reservations r using(command_id)
              where r.machine_id=$1 and s.dispute order by s.command_id,s.journal_id,s.seq",
        )
        .bind(f.scope().machine)
        .fetch_all(&f.pool)
        .await
        .unwrap()
    }

    async fn assert_start_dispute(&self, stream: Stream) {
        let (journal, seq, class, head) = match stream {
            Stream::Cj => (self.cj(), 1, "stored", 2),
            Stream::Sj => (self.sj, 3, "state", 4),
        };
        assert_eq!(
            self.disputes().await,
            [(self.start_id(), journal, seq, class.into(), true)],
            "the replay must commit a dispute for this exact Start anchor"
        );
        let f = &self.native.worker.f;
        let cursor: (i64, Option<i64>, bool, bool) = sqlx::query_as(
            "select committed_seq,native_screen_head,closed,discarded
               from journal_cursors where journal_id=$1 and machine_id=$2",
        )
        .bind(journal)
        .bind(f.scope().machine)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(cursor, (head, Some(head), false, false));
    }

    async fn assert_refused(&mut self) {
        assert_eq!(self.native.counts().await, (0, 0, 0, 0, 0));
        let posted = self.post(KEY_INPUT, TEXT).await;
        let status = posted.status.as_u16();
        let mut delivered = false;
        if status == 201 {
            let wrapper = self.native.deliver().await;
            assert_eq!(
                wrapper.command.unwrap().command_id,
                posted.json::<Value>()["command_id"]
            );
            delivered = true;
        }
        let counts = self.native.counts().await;
        assert_eq!(
            (status, counts, delivered),
            (409, (0, 0, 0, 0, 0), false),
            "paid Input touched the queue, reservation, assignment or wire: {}",
            String::from_utf8_lossy(&posted.body)
        );
        self.native.assert_no_input_frame().await;
        let f = &self.native.worker.f;
        let (free, used_key, commands, probes): (bool, bool, i64, i64) = sqlx::query_as(
            "select run_slot='free' and run_slot_input_id is null and next_input_seq=1,
                    exists(select 1 from idempotency_keys where owner_id=$2 and key=$3),
                    (select count(*) from commands where conversation_id=$1),
                    (select count(*) from go_native_input_probes p
                       join go_native_transfer_intents i using(issuance_id)
                       join commands c on c.id=i.command_id where c.conversation_id=$1)
               from queue_state where conversation_id=$1",
        )
        .bind(self.native.conversation)
        .bind(f.scope().owner)
        .bind(KEY_INPUT)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!((free, used_key, commands, probes), (true, false, 1, 0));
    }

    async fn replace_data(&mut self) {
        let worker = &mut self.native.worker;
        let original_control = control(&worker.f);
        drop(worker.data_tx.take().unwrap());
        assert!(
            timeout(WAIT, worker._data_down.message())
                .await
                .unwrap()
                .unwrap()
                .is_none(),
            "original Data A must end while Control stays live"
        );
        worker.data_hello.cursors = [(worker.f.peer.journal.clone(), 1), (self.sj.to_string(), 3)]
            .into_iter()
            .map(|(journal_id, last_seq)| pb::JournalCursor {
                journal_id,
                first_stored_seq: 1,
                last_seq,
                acked_seq_known_to_worker: last_seq,
            })
            .collect();
        worker.attach_replacement_data().await;
        let running = launch_body(self.native.execution).pop().unwrap();
        self.send_sj(single_record(self.sj, 3, running), 3).await;
        self.advance_start_journal(Stream::Sj).await;
        let f = &self.native.worker.f;
        assert_eq!(
            control(f),
            original_control,
            "Control and catalog must be the same"
        );
        assert!(matches!(f.eligible(MAIN.0).await, Eligibility::Fresh(_)));
    }
}

fn single_record(journal: Uuid, seq: u64, body: Body) -> pb::JournalRecords {
    let mut records = batch(journal, vec![body]);
    records.records[0].seq = seq;
    records
}

async fn disputed_start(pool: PgPool, harness: &'static str, stream: Stream) {
    let mut chat = Chat::create(pool, harness).await;
    chat.assert_start_evidence().await;
    chat.advance_start_journal(stream).await;
    chat.replay_start(stream, false).await;
    chat.assert_start_dispute(stream).await;
    chat.assert_start_evidence().await;
    chat.assert_refused().await;
}

#[tokio::test]
async fn owner_input_http_refuses_cj_start_dispute_below_head() {
    disputed_start(testkit::db().await, "pi", Stream::Cj).await;
}

#[tokio::test]
async fn owner_input_http_refuses_sj_start_dispute_below_head() {
    disputed_start(testkit::db().await, "opencode", Stream::Sj).await;
}

#[tokio::test]
async fn owner_input_http_delivers_after_exact_start_replays_below_head() {
    let mut chat = Chat::create(testkit::db().await, "opencode").await;
    chat.assert_start_evidence().await;
    for stream in [Stream::Cj, Stream::Sj] {
        chat.advance_start_journal(stream).await;
        chat.replay_start(stream, true).await;
    }
    assert!(chat.disputes().await.is_empty());
    chat.assert_start_evidence().await;
    chat.issue(1, KEY_INPUT, TEXT).await;
}

fn supervisor_launch(execution: Uuid, harness: &str) -> Vec<Body> {
    let mut launch = launch_body(execution);
    let Body::ExecutionState(running) = &mut launch[2] else {
        unreachable!()
    };
    running.native_conversation_id = match harness {
        "pi" => "/srv/fixture/sessions/2026-01-01T00-00-00Z_synthetic.jsonl",
        "opencode" => "ses_synthetic",
        _ => unreachable!(),
    }
    .into();
    running.canonical_workdir = "/srv/fixture/project".into();
    // Сопровождение сразу после running пишет фазу ожидания ввода.
    launch.push(Body::PhaseChanged(pb::PhaseChanged {
        execution_id: execution.to_string(),
        phase: "awaiting_input".into(),
        ..Default::default()
    }));
    launch
}

async fn supervisor_chat(pool: PgPool, harness: &'static str) -> Chat {
    Chat::create_with_launch(pool, harness, pb::GoPricing::Paid, |execution| {
        supervisor_launch(execution, harness)
    })
    .await
}

async fn exact_supervisor_launch(pool: PgPool, harness: &'static str) {
    let mut chat = supervisor_chat(pool, harness).await;
    let launch = supervisor_launch(chat.native.execution, harness);
    let Body::ExecutionState(running) = &launch[2] else {
        unreachable!()
    };
    let expected_native = running.native_conversation_id.clone();
    let actual_native: String = sqlx::query_scalar(
        "select native_conversation_id from executions where id=$1 and state='running'",
    )
    .bind(chat.native.execution)
    .fetch_one(&chat.native.worker.f.pool)
    .await
    .unwrap();
    assert_eq!(actual_native, expected_native);

    // Первый ACK служит барьером фиксации. Воркер не учитывает его и посылает
    // ту же пачку снова, когда running уже лежит ниже головы журнала.
    chat.send_sj(batch(chat.sj, launch), 4).await;
    let posted = chat.post(KEY_INPUT, TEXT).await;
    assert_eq!(
        (posted.status.as_u16(), chat.disputes().await.len()),
        (201, 0),
        "exact supervisor running replay blocked owner Input or disputed Start"
    );
    chat.assert_start_evidence().await;
    let turn = chat.issue(1, KEY_INPUT, TEXT).await;
    assert_eq!(turn.receipt, posted.json::<Value>());
    assert_eq!(chat.native.counts().await, (1, 1, 1, 1, 1));
    chat.native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_pi_delivers_after_exact_supervisor_launch_replay() {
    exact_supervisor_launch(testkit::db().await, "pi").await;
}

#[tokio::test]
async fn owner_input_http_opencode_delivers_after_exact_supervisor_launch_replay() {
    exact_supervisor_launch(testkit::db().await, "opencode").await;
}

#[tokio::test]
async fn owner_input_http_refuses_changed_supervisor_source_and_keeps_dispute() {
    let mut chat = supervisor_chat(testkit::db().await, "pi").await;
    let launch = supervisor_launch(chat.native.execution, "pi");
    let Body::ExecutionState(mut changed) = launch[2].clone() else {
        unreachable!()
    };
    changed.canonical_source = "/srv/fixture/source".into();
    chat.send_sj(single_record(chat.sj, 3, Body::ExecutionState(changed)), 4)
        .await;
    chat.assert_start_dispute(Stream::Sj).await;
    chat.send_sj(batch(chat.sj, launch), 4).await;
    chat.assert_start_dispute(Stream::Sj).await;
    chat.assert_refused().await;
}

#[tokio::test]
async fn owner_input_http_refuses_supervisor_launch_at_wrong_position() {
    let mut chat = supervisor_chat(testkit::db().await, "opencode").await;
    let running = supervisor_launch(chat.native.execution, "opencode").remove(2);
    chat.send_sj(single_record(chat.sj, 2, running), 4).await;
    assert_eq!(
        chat.disputes().await,
        [(chat.start_id(), chat.sj, 2, "state".into(), true)]
    );
    chat.assert_refused().await;
}

#[tokio::test]
async fn owner_input_http_refuses_supervisor_launch_with_wrong_execution() {
    let mut chat = supervisor_chat(testkit::db().await, "pi").await;
    let running = supervisor_launch(Uuid::now_v7(), "pi").remove(2);
    chat.send_sj(single_record(chat.sj, 3, running), 4).await;
    chat.assert_start_dispute(Stream::Sj).await;
    chat.assert_refused().await;
}

#[tokio::test]
async fn owner_input_http_refuses_supervisor_launch_without_original_equality_tag() {
    let mut chat = supervisor_chat(testkit::db().await, "opencode").await;
    let f = &chat.native.worker.f;
    // Воспроизводим старый снимок, где факт запуска есть, а тега на позиции нет.
    let mut tx = f.pool.begin().await.unwrap();
    let removed = sqlx::query(
        "delete from go_native_screened_records
          where command_id=$1 and journal_id=$2 and seq=3 and outcome='applied'",
    )
    .bind(chat.start_id())
    .bind(chat.sj)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(removed.rows_affected(), 1);
    sqlx::query(
        "insert into go_native_screened_records(command_id,journal_id,seq,class,outcome)
         values ($1,$2,3,'state','applied')",
    )
    .bind(chat.start_id())
    .bind(chat.sj)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let launch = supervisor_launch(chat.native.execution, "opencode");
    chat.send_sj(batch(chat.sj, launch), 4).await;
    chat.assert_start_dispute(Stream::Sj).await;
    chat.assert_refused().await;
}

#[tokio::test]
async fn owner_input_http_delivers_after_unrelated_start_dispute_on_same_cj() {
    let mut chat = Chat::create(testkit::db().await, "pi").await;
    chat.assert_start_evidence().await;
    let Some(pb::command::Kind::GoNativeStart(start)) = &chat.native.start.kind else {
        unreachable!()
    };
    let approval = start
        .binding
        .as_ref()
        .unwrap()
        .approval_request_id
        .parse()
        .unwrap();
    let (other_chat, other) = Chat::launch(
        &mut chat.native.worker.f,
        &chat.owner,
        "pi",
        approval,
        "other-start",
    )
    .await;
    assert_ne!(other_chat, chat.native.conversation);
    assert_ne!(other.execution_id, chat.native.start.execution_id);
    chat.cj_record(2, stored_body(&other.command_id, 1), 2)
        .await;
    chat.cj_record(3, stored_body(&Uuid::now_v7().to_string(), 1), 3)
        .await;
    chat.cj_record(2, stored_body(&other.command_id, 2), 3)
        .await;
    assert_eq!(
        chat.disputes().await,
        [(
            other.command_id.parse().unwrap(),
            chat.cj(),
            2,
            "stored".into(),
            true
        )]
    );
    chat.assert_start_evidence().await;

    let posted = chat.post(KEY_INPUT, TEXT).await;
    assert_eq!(posted.status.as_u16(), 201);
    let command = chat.native.deliver().await.command.unwrap();
    assert_eq!(command.command_id, posted.json::<Value>()["command_id"]);
    assert_eq!(command.execution_id, chat.native.execution.to_string());
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::GoNativeInput(_))
    ));
    assert_eq!(chat.native.counts().await, (1, 1, 1, 1, 1));
    chat.native.assert_no_input_frame().await;
}

#[tokio::test]
async fn owner_input_http_delivers_on_original_start_data() {
    let mut chat = Chat::create(testkit::db().await, "pi").await;
    chat.advance_start_journal(Stream::Sj).await;
    chat.assert_start_evidence().await;
    assert!(chat.disputes().await.is_empty());
    chat.issue(1, KEY_INPUT, TEXT).await;
}

#[tokio::test]
async fn owner_input_http_refuses_replacement_start_data_on_same_control() {
    let mut chat = Chat::create(testkit::db().await, "pi").await;
    chat.assert_start_evidence().await;
    chat.replace_data().await;
    assert!(chat.disputes().await.is_empty());
    chat.assert_start_evidence().await;
    chat.assert_refused().await;
}

#[cfg(feature = "fault-injection")]
async fn change_before_dequeue(pool: PgPool, replace_data: bool) {
    use canterlot_hub::fault_injection::Point;

    let mut chat = Chat::create(pool, "pi").await;
    chat.assert_start_evidence().await;
    if !replace_data {
        chat.advance_start_journal(Stream::Sj).await;
    }
    let posted = chat.post(KEY_INPUT, TEXT).await;
    assert_eq!(posted.status.as_u16(), 201);
    let probe = chat.native.probe().await;
    assert_eq!(probe.command_id, posted.json::<Value>()["command_id"]);
    let paused = chat
        .native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    chat.native.ready(&probe).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let issued = chat.native.counts().await;
    assert_eq!(issued, (1, 1, 1, 1, 1), "issuance must precede dequeue");

    // Control остановлен перед выдачей кадра. Независимый Data ещё принимает SJ.
    if replace_data {
        chat.replace_data().await;
        assert!(chat.disputes().await.is_empty());
    } else {
        chat.replay_start(Stream::Sj, false).await;
        chat.assert_start_dispute(Stream::Sj).await;
    }
    chat.assert_start_evidence().await;
    let end = marker(&chat.native.worker.f, chat.native.execution);
    resume.send(()).unwrap();
    let sent: Vec<_> = drain_until_marker(&mut chat.native.worker.f.peer, end)
        .await
        .into_iter()
        .filter(|frame| is_input_frame(frame.msg.as_ref()))
        .collect();
    assert!(
        sent.is_empty(),
        "the already-issued Input reached Control after its Start evidence changed: {sent:?}"
    );
    assert_eq!(chat.native.counts().await, issued);
    assert_eq!(
        chat.post(KEY_INPUT, TEXT).await.json::<Value>(),
        posted.json::<Value>()
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_input_http_blocks_at_dequeue_after_sj_start_dispute() {
    change_before_dequeue(testkit::db().await, false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_input_http_blocks_at_dequeue_after_data_replacement() {
    change_before_dequeue(testkit::db().await, true).await;
}
