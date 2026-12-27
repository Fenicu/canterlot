use super::*;
use canterlot_hub::testkit::TestResponse;

#[path = "start_identity.rs"]
mod start_identity;

const NEXT: &str = "Synthetic second turn";

struct Chat {
    native: OwnerInput,
    owner: TestClient,
    sj: Uuid,
}

struct Turn {
    receipt: Value,
    command: Uuid,
    input: Uuid,
    request: Uuid,
    offer: Uuid,
    key: &'static str,
    text: &'static str,
}

impl Chat {
    async fn create(pool: PgPool, harness: &'static str) -> Self {
        let (mut worker, approval) = ready(pool, harness).await;
        let f = &mut worker.f;
        let mut app = f.hub.app().clone();
        app.release = ReleaseGates::tests_with_native_input_and_catalog();
        let owner = TestClient::in_process(router(app)).as_owner();
        let (conversation, start) =
            Self::launch(f, &owner, harness, approval.request_id, "create").await;
        let execution = start.execution_id.parse().unwrap();
        let start_id: Uuid = start.command_id.parse().unwrap();
        let start_operation = sqlx::query_scalar(
            "select operation_id from go_native_reservations where command_id=$1 and start_anchor",
        )
        .bind(start_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
        let mut native = OwnerInput {
            worker,
            conversation,
            execution,
            start_operation,
            start,
        };
        native.establish().await;
        // Продолжаем тот же журнал, который подтвердил запуск на исходном Data.
        let sj = sqlx::query_scalar(
            "select journal_id from go_native_journal_facts
              where command_id=$1 and fact='running' and seq=3",
        )
        .bind(start_id)
        .fetch_one(&native.worker.f.pool)
        .await
        .unwrap();
        Self { native, owner, sj }
    }

    async fn launch(
        f: &mut Fixture,
        owner: &TestClient,
        harness: &str,
        approval_id: Uuid,
        key: &str,
    ) -> (Uuid, pb::Command) {
        let inventory = owner
            .send(Method::GET, "/api/v1/go-accounts", None, None)
            .await;
        assert_eq!(inventory.status.as_u16(), 200);
        let inventory: Value = inventory.json();
        let choice = inventory["native_choices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["label"] == MAIN.1 && c["harness"] == harness && c["effort"] == "low")
            .expect("selected profile");
        assert_eq!(choice["status"], "measured");
        let selection = json!({
            "machine_id": f.scope().machine, "label": choice["label"], "revision": choice["revision"],
            "harness": harness, "model": MODEL, "effort": "low",
            "workdir": "/tmp/synthetic", "permission_mode": "bypass"
        });
        let created = owner
            .send(
                Method::POST,
                "/api/v1/conversations/go-native",
                Some(key),
                Some(selection),
            )
            .await;
        assert_eq!(
            created.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&created.body)
        );
        let conversation =
            serde_json::from_value(created.json::<Value>()["conversation_id"].clone()).unwrap();
        let end = marker(f, conversation);
        let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
            .try_into()
            .expect("single HTTP Start");
        let Some(pb::command::Kind::GoNativeStart(launch)) = &start.kind else {
            unreachable!()
        };
        let binding = launch.binding.as_ref().unwrap();
        assert_eq!(binding.approval_request_id, approval_id.to_string());
        assert_eq!(binding.harness, harness);
        assert_eq!(binding.profile_name, MAIN.0);
        assert_eq!(binding.usage_source, MAIN.1);
        assert_eq!(binding.pricing, pb::GoPricing::Paid as i32);
        (conversation, start)
    }

    async fn post(&self, key: &str, text: &str) -> TestResponse {
        self.owner
            .send(
                Method::POST,
                &self.native.url("inputs"),
                Some(key),
                Some(body(text)),
            )
            .await
    }

    async fn issue(&mut self, seq: i64, key: &'static str, text: &'static str) -> Turn {
        let posted = self.post(key, text).await;
        assert_eq!(
            posted.status.as_u16(),
            201,
            "turn {seq}: {}",
            String::from_utf8_lossy(&posted.body)
        );
        let receipt: Value = posted.json();
        assert_eq!(receipt["input_seq"], seq);
        assert_eq!(receipt["state"], "queued");
        assert_eq!(receipt["go_account"], MAIN.1);
        assert_eq!(receipt["go_confirmed"], true);
        let delivery = self.native.deliver().await;
        let probe = delivery.correlation.unwrap();
        let command = delivery.command.unwrap();
        assert_eq!(probe.command_id, command.command_id);
        assert_eq!(probe.execution_id, self.native.execution.to_string());
        assert_eq!(probe.execution_generation, 1);
        assert_eq!(probe.dispatch_attempt, 1);
        assert_eq!(command.execution_id, probe.execution_id);
        assert_eq!(command.execution_generation, probe.execution_generation);
        assert_eq!(command.dispatch_attempt, probe.dispatch_attempt);
        assert_eq!(receipt["command_id"], command.command_id);
        let Some(pb::command::Kind::GoNativeInput(wrapper)) = command.kind else {
            panic!("native paid Input required")
        };
        let Some(pb::command::Kind::GoNativeStart(start)) = &self.native.start.kind else {
            unreachable!()
        };
        assert_eq!(wrapper.binding, start.binding);
        let input = wrapper.input.unwrap();
        assert_eq!(receipt["input_id"], input.input_id);
        assert_eq!(input.conversation_id, self.native.conversation.to_string());
        assert_eq!(
            input.content,
            vec![ContentBlock::Text { text: text.into() }.to_proto()]
        );
        let turn = Turn {
            receipt,
            key,
            text,
            command: command.command_id.parse().unwrap(),
            input: input.input_id.parse().unwrap(),
            request: probe.request_id.parse().unwrap(),
            offer: delivery.offer_id.parse().unwrap(),
        };
        self.check_turn(&turn, "dispatched", "assigned", None).await;
        self.check_slot("dispatching", Some(turn.input), seq).await;
        turn
    }

    async fn check_turn(&self, turn: &Turn, state: &str, charge: &str, completion: Option<i64>) {
        let f = &self.native.worker.f;
        let Some(pb::command::Kind::GoNativeStart(start)) = &self.native.start.kind else {
            unreachable!()
        };
        let binding = start.binding.as_ref().unwrap();
        let actual: Value = sqlx::query_scalar(
            "select jsonb_build_array(i.owner_response,i.client_idempotency_key,i.state,
                     t.connection_id,t.issuance_id,p.request_id,a.account,a.harness,a.billing,a.state,a.completion_seq)
             from inputs i join go_native_reservations r using(command_id)
             join go_native_transfer_intents t using(command_id)
             join go_native_input_probes p using(issuance_id)
             join quota_turn_assignments a on a.turn_id=i.command_id
             where i.conversation_id=$1 and i.command_id=$2 and i.id=$3
               and r.execution_id=$4 and r.binding=$5 and r.input_id=i.id and not r.start_anchor",
        )
        .bind(self.native.conversation)
        .bind(turn.command)
        .bind(turn.input)
        .bind(self.native.execution)
        .bind(binding.encode_to_vec())
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            actual,
            json!([
                turn.receipt,
                turn.key,
                state,
                f.scope().control,
                turn.offer,
                turn.request,
                MAIN.1,
                binding.harness,
                "paid",
                charge,
                completion
            ])
        );
    }

    async fn check_slot(&mut self, slot: &str, input: Option<Uuid>, n: i64) {
        let f = &self.native.worker.f;
        assert_eq!(self.native.counts().await, (n, n, n, n, n));
        assert_eq!(counts(f).await, (1, 1, 1, n + 1, n + 1, n, 0));
        let queue: (String, Option<Uuid>, i64, i64) = sqlx::query_as(
            "select run_slot,run_slot_input_id,next_input_seq,
                    (select count(*) from commands where conversation_id=$1)
             from queue_state where conversation_id=$1",
        )
        .bind(self.native.conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(queue, (slot.into(), input, n + 1, n + 1));
        assert_eq!(workload(f).await.active_paid, u64::from(input.is_some()));
        let end = marker(f, self.native.execution);
        for frame in drain_until_marker(&mut self.native.worker.f.peer, end).await {
            assert!(!is_input_frame(frame.msg.as_ref()));
            if let Some(pb::control_down::Msg::Command(command)) = frame.msg {
                assert_eq!(
                    command.command_id,
                    end.to_string(),
                    "unexpected fallback command"
                );
            }
        }
    }

    async fn replay(&self, turn: &Turn) {
        let replay = self.post(turn.key, turn.text).await;
        assert_eq!(replay.status.as_u16(), 201);
        assert_eq!(replay.json::<Value>(), turn.receipt);
    }

    async fn competing(&mut self, turn: &Turn, key: &str, running: bool) {
        self.native.put_draft(&self.owner, NEXT).await;
        let fresh = self.post(key, NEXT).await;
        self.replay(turn).await;
        self.check_slot(
            if running { "running" } else { "dispatching" },
            Some(turn.input),
            1,
        )
        .await;
        if running {
            self.check_turn(turn, "accepted", "active", None).await;
        } else {
            self.check_turn(turn, "dispatched", "assigned", None).await;
        }
        let draft = self
            .owner
            .send(Method::GET, &self.native.url("draft"), None, None)
            .await;
        assert_eq!(draft.json::<Value>()["text"], NEXT);
        let f = &self.native.worker.f;
        let consumed: bool = sqlx::query_scalar(
            "select exists(select 1 from idempotency_keys where owner_id=$1 and key=$2)",
        )
        .bind(f.scope().owner)
        .bind(key)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert!(!consumed, "busy submission consumed the new key");
        assert_eq!(fresh.status.as_u16(), 409);
        assert_eq!(
            fresh.json::<Value>()["error"]["details"]["reason"],
            "run_in_progress"
        );
    }

    async fn journal(&mut self, first: u64, bodies: Vec<Body>) {
        let mut records = batch(self.sj, bodies);
        for record in &mut records.records {
            record.seq += first - 1;
        }
        let last = records.records.last().unwrap().seq;
        self.send_sj(records, last).await;
    }

    async fn send_sj(&mut self, records: pb::JournalRecords, head: u64) {
        let worker = &mut self.native.worker;
        worker
            .data_tx
            .as_ref()
            .unwrap()
            .send(pb::DataUp {
                msg: Some(pb::data_up::Msg::SjRecords(records)),
            })
            .await
            .unwrap();
        let ack = timeout(WAIT, worker._data_down.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(ack.msg, Some(pb::data_down::Msg::SjAck(ack))
            if ack.journal_id == self.sj.to_string() && ack.up_to_seq == head));
    }

    async fn accept(&mut self, turn: &Turn) {
        let peer = &mut self.native.worker.f.peer;
        let id = turn.command.to_string();
        let mut records = batch(peer.journal.parse().unwrap(), vec![stored_body(&id, 1)]);
        records.records[0].seq = 2;
        peer.tx
            .send(pb::ControlUp {
                msg: Some(Up::CjRecords(records)),
            })
            .await
            .unwrap();
        loop {
            let frame = next_down(peer).await;
            assert!(!is_input_frame(frame.msg.as_ref()));
            if matches!(frame.msg, Some(pb::control_down::Msg::CjAck(ack))
                if ack.journal_id == peer.journal && ack.up_to_seq == 2)
            {
                break;
            }
        }
        self.check_turn(turn, "on_machine", "assigned", None).await;
        self.journal(
            4,
            vec![
                Body::TransmissionStarted(pb::InputTransmissionStarted {
                    command_id: id.clone(),
                    dispatch_attempt: 1,
                    ..Default::default()
                }),
                Body::InputAccepted(pb::InputAccepted {
                    command_id: id,
                    dispatch_attempt: 1,
                    ..Default::default()
                }),
            ],
        )
        .await;
        self.check_turn(turn, "accepted", "active", None).await;
        self.check_slot("running", Some(turn.input), 1).await;
        self.check_run(turn, false).await;
    }

    async fn check_run(&self, turn: &Turn, finished: bool) {
        let runs: Vec<(Uuid, bool, Option<String>)> = sqlx::query_as(
            "select input_command_id,finished_at is not null,outcome
               from runs where conversation_id=$1",
        )
        .bind(self.native.conversation)
        .fetch_all(&self.native.worker.f.pool)
        .await
        .unwrap();
        assert_eq!(
            runs,
            vec![(turn.command, finished, finished.then(|| "completed".into()))]
        );
    }

    async fn finish(&mut self, turn: &Turn) {
        self.journal(
            6,
            vec![Body::RunFinished(pb::RunFinished {
                execution_id: self.native.execution.to_string(),
                input_command_id: turn.command.to_string(),
                end: pb::RunEnd::Completed as i32,
                duration_ms: 1000,
                ..Default::default()
            })],
        )
        .await;
        self.check_run(turn, true).await;
        self.check_turn(turn, "accepted", "completed", Some(1))
            .await;
        self.check_slot("free", None, 1).await;
        assert_eq!(
            workload(&self.native.worker.f)
                .await
                .awaiting_reflection_paid,
            1
        );
    }
}

async fn mid_turn(pool: PgPool, harness: &'static str) {
    let mut chat = Chat::create(pool, harness).await;
    let first = chat.issue(1, "first", TEXT).await;
    chat.competing(&first, "during-dispatch", false).await;
    chat.accept(&first).await;
    chat.competing(&first, "during-run", true).await;
    chat.check_run(&first, false).await;
    chat.finish(&first).await;
}

async fn next_turn(pool: PgPool, harness: &'static str, exhausted: bool) {
    let mut chat = Chat::create(pool, harness).await;
    let first = chat.issue(1, "first", TEXT).await;
    chat.accept(&first).await;
    chat.finish(&first).await;
    let f = &chat.native.worker.f;
    // Одинаковый опрос после завершения. В отрицательном случае исчерпано только недельное окно.
    let now = f.now().await;
    let poll = f.begin_at(MAIN.1, now, now + TimeDelta::minutes(1)).await;
    let mut reply = success(&poll, now);
    if exhausted {
        reply
            .success
            .as_mut()
            .unwrap()
            .weekly
            .as_mut()
            .unwrap()
            .percent = Some(100);
    }
    let RecordedPollReply::Published { snapshot, .. } = f.record(&reply, now).await else {
        panic!("post-completion reading must publish")
    };
    assert_eq!(snapshot.attempt, poll.request.attempt);
    assert_eq!(
        u32::from(snapshot.weekly.percent),
        if exhausted { 100 } else { PERCENTS[1] }
    );
    assert_eq!(workload(f).await.unobserved_paid(), 0);
    if exhausted {
        assert!(matches!(
            f.eligible(MAIN.0).await,
            Eligibility::AwaitingFreshPoll(_)
        ));
        let refused = chat.post("second", NEXT).await;
        chat.check_slot("free", None, 1).await;
        assert_eq!(refused.status.as_u16(), 409);
        assert_eq!(
            refused.json::<Value>()["error"]["details"]["reason"],
            "go_policy_refused"
        );
    } else {
        assert!(matches!(f.eligible(MAIN.0).await, Eligibility::Fresh(_)));
        let second = chat.issue(2, "second", NEXT).await;
        assert_ne!(second.input, first.input);
        assert_ne!(second.command, first.command);
        assert_ne!(second.request, first.request);
        assert_ne!(second.offer, first.offer);
        chat.replay(&second).await;
        chat.check_turn(&second, "dispatched", "assigned", None)
            .await;
        chat.check_slot("dispatching", Some(second.input), 2).await;
    }
    chat.check_turn(&first, "accepted", "completed", Some(1))
        .await;
    chat.check_run(&first, true).await;
}

#[tokio::test]
async fn owner_input_http_pi_mid_turn() {
    mid_turn(testkit::db().await, "pi").await;
}

#[tokio::test]
async fn owner_input_http_opencode_mid_turn() {
    mid_turn(testkit::db().await, "opencode").await;
}

#[tokio::test]
async fn owner_input_http_pi_next_turn() {
    next_turn(testkit::db().await, "pi", false).await;
}

#[tokio::test]
async fn owner_input_http_opencode_next_turn() {
    next_turn(testkit::db().await, "opencode", false).await;
}

#[tokio::test]
async fn owner_input_http_pi_exhausted_next_turn() {
    next_turn(testkit::db().await, "pi", true).await;
}

#[tokio::test]
async fn owner_input_http_opencode_exhausted_next_turn() {
    next_turn(testkit::db().await, "opencode", true).await;
}
