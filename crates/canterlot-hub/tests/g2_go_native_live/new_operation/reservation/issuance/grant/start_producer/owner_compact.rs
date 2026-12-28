use super::{
    http::{FREE_MODEL, inventory, model_choice, start_body},
    *,
};
use axum::http::Method;
use canterlot_hub::{
    delivery::control::CompactOutcome,
    http::router,
    session::CAPABILITY_COMPACT_V1,
    testkit::{TestClient, TestResponse},
};
use serde_json::Value;

struct Chat {
    worker: GrantFixture,
    conversation: Uuid,
    start: pb::Command,
    sj: Uuid,
}

fn records(journal: Uuid, first: u64, bodies: Vec<Body>) -> pb::JournalRecords {
    pb::JournalRecords {
        journal_id: journal.to_string(),
        records: (first..)
            .zip(bodies)
            .map(|(seq, body)| pb::JournalRecord {
                seq,
                body: Some(pb::RecordBody { body: Some(body) }),
            })
            .collect(),
    }
}

impl Chat {
    async fn create(pool: PgPool, harness: &str, free: bool, supports: bool) -> Self {
        Self::launch(pool, harness, free, supports, true).await
    }

    async fn launch(
        pool: PgPool,
        harness: &str,
        free: bool,
        supports: bool,
        store_start: bool,
    ) -> Self {
        let mut caps = vec![CAPABILITY_INSTRUCTIONS_V1];
        if supports {
            caps.push(CAPABILITY_COMPACT_V1);
        }
        let mut worker = GrantFixture::new(pool, &caps, None, |_| {}).await;
        let f = &mut worker.f;
        let mut report = start_report(harness);
        let target = if free { FREE_MODEL } else { MODEL };
        if free {
            report.go_native_catalog.as_mut().unwrap().entries[0]
                .models
                .push(model(target, &["low"], "low"));
        }
        publish(&f.hub, &f.machine, &mut f.peer, report).await;
        activate(f).await;
        let approval = f.approve(MAIN.0).await;
        if !free {
            reading_now(f).await;
        }
        let mut app = f.hub.app().clone();
        app.release = ReleaseGates::tests_with_go_native_execution();
        let owner = TestClient::in_process(router(app)).as_owner();
        let rows = inventory(&owner).await;
        let choice = model_choice(&rows, target);
        let start = owner
            .send(
                Method::POST,
                "/api/v1/conversations/go-native",
                Some("create"),
                Some(start_body(f, choice)),
            )
            .await;
        assert_eq!(start.status.as_u16(), 201);
        let conversation =
            serde_json::from_value(start.json::<Value>()["conversation_id"].clone()).unwrap();
        let end = marker(f, conversation);
        let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
            .try_into()
            .expect("exactly one original Start");
        let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
            unreachable!()
        };
        assert_eq!(
            body.binding.as_ref().unwrap().approval_request_id,
            approval.request_id.to_string()
        );
        assert_eq!(
            body.start
                .as_ref()
                .unwrap()
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_COMPACT_V1),
            supports
        );
        let mut chat = Self {
            worker,
            conversation,
            start,
            sj: Uuid::now_v7(),
        };
        if store_start {
            chat.cj(1, stored_body(&chat.start.command_id, 1)).await;
        }
        let execution = chat.start.execution_id.parse().unwrap();
        chat.sj(1, launch_body(execution)).await;
        chat
    }

    fn client(&self, gates: ReleaseGates) -> TestClient {
        let mut app = self.worker.f.hub.app().clone();
        app.release = gates;
        TestClient::in_process(router(app))
    }

    async fn compact(&self, client: &TestClient, key: &str) -> TestResponse {
        client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{}/compact", self.conversation),
                Some(key),
                None,
            )
            .await
    }

    async fn cj(&mut self, seq: u64, body: Body) {
        let peer = &mut self.worker.f.peer;
        let cj = peer.journal.parse().unwrap();
        peer.tx
            .send(pb::ControlUp {
                msg: Some(Up::CjRecords(records(cj, seq, vec![body]))),
            })
            .await
            .unwrap();
        loop {
            if matches!(next_down(peer).await.msg,
                Some(pb::control_down::Msg::CjAck(ack)) if ack.up_to_seq == seq)
            {
                break;
            }
        }
    }

    async fn sj(&mut self, first: u64, bodies: Vec<Body>) {
        let last = first + bodies.len() as u64 - 1;
        self.worker
            .data_tx
            .as_ref()
            .unwrap()
            .send(pb::DataUp {
                msg: Some(pb::data_up::Msg::SjRecords(records(self.sj, first, bodies))),
            })
            .await
            .unwrap();
        let ack = timeout(WAIT, self.worker._data_down.message())
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("SJ records {first}..={last}: {error}"))
            .unwrap();
        assert!(matches!(ack.msg,
            Some(pb::data_down::Msg::SjAck(ack)) if ack.up_to_seq == last));
    }

    async fn drain_commands(&mut self) -> Vec<pb::Command> {
        let f = &mut self.worker.f;
        let end = marker(f, self.conversation);
        drain_until_marker(&mut f.peer, end)
            .await
            .into_iter()
            .filter_map(|frame| match frame.msg {
                Some(pb::control_down::Msg::Command(command))
                    if matches!(
                        command.kind,
                        Some(
                            pb::command::Kind::GoNativeCompact(_)
                                | pb::command::Kind::CompactSession(_)
                        )
                    ) =>
                {
                    Some(command)
                }
                _ => None,
            })
            .collect()
    }

    async fn accounting(&self, command: Uuid) -> (String, String, Option<i64>) {
        sqlx::query_as(
            "select billing,state,completion_seq from quota_turn_assignments where turn_id=$1",
        )
        .bind(command)
        .fetch_one(&self.worker.f.pool)
        .await
        .unwrap()
    }

    async fn purge(&self, owner: &TestClient) {
        sqlx::query("update executions set state='stopped' where id::text=$1")
            .bind(&self.start.execution_id)
            .execute(&self.worker.f.pool)
            .await
            .unwrap();
        let url = format!("/api/v1/conversations/{}", self.conversation);
        for (path, key) in [
            (url.clone(), "compact-trash"),
            (format!("{url}/trash"), "compact-purge"),
        ] {
            let response = owner.send(Method::DELETE, &path, Some(key), None).await;
            assert_eq!(response.status.as_u16(), 204, "{:?}", response.body);
        }
    }

    #[cfg(feature = "fault-injection")]
    async fn pauses(&self) -> Value {
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(self.conversation)
            .fetch_one(&self.worker.f.pool)
            .await
            .unwrap()
    }
}

fn requested(response: &TestResponse) -> Uuid {
    let CompactOutcome::Requested { command_id } = response.json() else {
        panic!("expected a new Compact request");
    };
    command_id
}

async fn completes(pool: PgPool, harness: &str, free: bool) {
    let mut chat = Chat::create(pool, harness, free, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(chat.conversation)
        .bind(serde_json::json!([{"reason": "session_stuck"}]))
        .execute(&chat.worker.f.pool)
        .await
        .unwrap();
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    let [command]: [pb::Command; 1] = chat.drain_commands().await.try_into().expect("one Compact");
    assert_eq!(command.command_id, id.to_string());
    assert_eq!(command.execution_id, chat.start.execution_id);
    assert_eq!(
        command.execution_generation,
        chat.start.execution_generation
    );
    assert_eq!(command.dispatch_attempt, 1);
    let Some(pb::command::Kind::GoNativeCompact(compact)) = &command.kind else {
        panic!("native chat must use native Compact");
    };
    let Some(pb::command::Kind::GoNativeStart(start)) = &chat.start.kind else {
        unreachable!()
    };
    assert_eq!(compact.binding, start.binding);
    assert!(compact.compact.is_some());

    let billing = if free { "free" } else { "paid" };
    assert_eq!(
        chat.accounting(id).await,
        (billing.into(), "assigned".into(), None)
    );
    let f = &mut chat.worker.f;
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::NativeGoCommandOutcome(pb::NativeGoCommandOutcome {
                command_id: command.command_id.clone(),
                dispatch_attempt: 1,
                connection_id: f.peer.connection.to_string(),
                restore_generation: f.scope().restore.to_string(),
                kind: pb::NativeGoCommandOutcomeKind::Admitted as i32,
                reason: String::new(),
            })),
        })
        .await
        .unwrap();
    chat.cj(2, stored_body(&command.command_id, 1)).await;
    assert_eq!(
        chat.accounting(id).await,
        (billing.into(), "assigned".into(), None)
    );
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    let competing = chat.compact(&owner, "before-terminal").await;
    assert_eq!(competing.status.as_u16(), 409);
    assert!(chat.drain_commands().await.is_empty());

    let status = |attempt, state: pb::CompactionState| {
        Body::CompactionStatus(pb::CompactionStatus {
            command_id: command.command_id.clone(),
            dispatch_attempt: attempt,
            state: state as i32,
        })
    };
    chat.sj(4, vec![status(2, pb::CompactionState::Completed)])
        .await;
    assert_eq!(
        chat.accounting(id).await,
        (billing.into(), "assigned".into(), None)
    );
    chat.sj(5, vec![status(1, pb::CompactionState::SentToAgent)])
        .await;
    assert_eq!(
        chat.accounting(id).await,
        (billing.into(), "active".into(), None)
    );
    chat.sj(6, vec![status(1, pb::CompactionState::Completed)])
        .await;
    chat.sj(6, vec![status(1, pb::CompactionState::Completed)])
        .await;
    assert_eq!(
        chat.accounting(id).await,
        (
            billing.into(),
            "completed".into(),
            if free { None } else { Some(1) }
        )
    );
    let f = &chat.worker.f;
    let status: (String, Uuid, i64, String) = sqlx::query_as(
        "select c.delivery_state,f.journal_id,f.seq,h.outcome
           from commands c join go_native_input_facts f on f.command_id=c.id
           join go_native_screened_records h on h.command_id=f.command_id
              and h.journal_id=f.journal_id and h.seq=f.seq
          where c.id=$1 and f.fact='finished' and not h.dispute",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        status,
        ("native_reserved".into(), chat.sj, 6, "applied".into())
    );
    let pauses: Value =
        sqlx::query_scalar("select pause_reasons from queue_state where conversation_id=$1")
            .bind(chat.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(pauses, serde_json::json!([]));
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    assert!(chat.drain_commands().await.is_empty());
}

#[tokio::test]
async fn owner_compact_http_pi_paid() {
    completes(testkit::db().await, "pi", false).await;
}

#[tokio::test]
async fn owner_compact_http_opencode_paid() {
    completes(testkit::db().await, "opencode", false).await;
}

#[tokio::test]
async fn owner_compact_http_opencode_free_without_paid_sample() {
    completes(testkit::db().await, "opencode", true).await;
}

#[tokio::test]
async fn owner_compact_http_release_off_and_unauthenticated() {
    let mut chat = Chat::create(testkit::db().await, "pi", false, true).await;
    let disabled = chat
        .client(ReleaseGates::tests_without_go_native_execution())
        .as_owner();
    let denied = chat.compact(&disabled, "compact").await;
    assert_eq!(denied.status.as_u16(), 409);
    assert_eq!(
        denied.json::<Value>()["error"]["details"]["reason"],
        "named_conversation"
    );
    let anonymous = chat.client(ReleaseGates::tests_with_go_native_execution());
    assert_eq!(
        chat.compact(&anonymous, "compact").await.status.as_u16(),
        403
    );
    assert!(chat.drain_commands().await.is_empty());
}

#[tokio::test]
async fn owner_compact_http_without_capability_is_refused() {
    let mut chat = Chat::create(testkit::db().await, "opencode", false, false).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    assert_eq!(
        chat.compact(&owner, "no-capability").await.status.as_u16(),
        409
    );
    assert!(chat.drain_commands().await.is_empty());
}

#[derive(Clone, Copy)]
enum Change {
    Revoked,
    Replacement,
    Depleted,
    Stale,
}

impl Change {
    async fn apply(self, chat: &mut Chat) {
        let sql = match self {
            Self::Revoked => {
                "update go_native_owner_approvals set state='revoked', revoked_at=clock_timestamp()
                 where owner_id=$1 and state='active'"
            }
            Self::Depleted => "update go_usage_snapshots set weekly_percent=100 where owner_id=$1",
            Self::Stale => {
                "update go_usage_snapshots
                    set hub_started_at=clock_timestamp()-interval '6 minutes' where owner_id=$1"
            }
            Self::Replacement => {
                chat.worker.attach_replacement_data().await;
                return;
            }
        };
        let f = &chat.worker.f;
        assert_eq!(
            sqlx::query(sql)
                .bind(f.scope().owner)
                .execute(&f.pool)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
    }
}

async fn before_issuance(pool: PgPool, change: Change) {
    let mut chat = Chat::create(pool, "pi", false, true).await;
    change.apply(&mut chat).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    let refused = chat.compact(&owner, "compact").await;
    assert_eq!(refused.status.as_u16(), 409, "{:?}", refused.body);
    assert!(chat.drain_commands().await.is_empty());
    assert_eq!(counts(&chat.worker.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
async fn before_send(pool: PgPool, change: Change) {
    let mut chat = Chat::create(pool, "opencode", false, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    let wait = chat
        .worker
        .f
        .hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    let refused = chat
        .worker
        .f
        .hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::AfterNativeCompactRefusal);
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    let resume = timeout(WAIT, wait).await.unwrap().unwrap();
    change.apply(&mut chat).await;
    resume.send(()).unwrap();
    assert!(chat.drain_commands().await.is_empty());
    timeout(WAIT, refused)
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    if matches!(change, Change::Depleted) {
        reading_now(&chat.worker.f).await;
        let next = chat.compact(&owner, "next-compact").await;
        assert_eq!(
            next.status.as_u16(),
            200,
            "fresh sample, same chat: {:?}",
            next.body
        );
        let new_id = requested(&next);
        assert_ne!(new_id, id);
        let [command]: [pb::Command; 1] = chat.drain_commands().await.try_into().unwrap();
        assert_eq!(command.command_id, new_id.to_string());
        assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
        assert!(chat.drain_commands().await.is_empty());
    }
    let expected = if matches!(change, Change::Replacement) {
        "assigned"
    } else {
        "cancelled"
    };
    assert_eq!(
        chat.accounting(id).await,
        ("paid".into(), expected.into(), None)
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_compact_http_disable_reapprove_while_paused_releases_paid_slot_and_purge() {
    use canterlot_hub::fault_injection::Point;

    let mut chat = Chat::create(testkit::db().await, "opencode", false, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(chat.conversation)
        .bind(serde_json::json!([{"reason": "session_stuck"}]))
        .execute(&chat.worker.f.pool)
        .await
        .unwrap();
    let faults = &chat.worker.f.hub.faults;
    let dequeue = faults.pause_next(Point::BeforeCommandSend);
    let refused = faults.pause_next(Point::AfterNativeCompactRefusal);
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    let resume = timeout(WAIT, dequeue).await.unwrap().unwrap();
    let pair = || async {
        let response = owner
            .send(Method::GET, "/api/v1/go-accounts", None, None)
            .await;
        assert_eq!(response.status.as_u16(), 200);
        response.json::<Value>()["native_pairs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["profile"] == MAIN.0)
            .unwrap()
            .clone()
    };
    for (action, field) in [("disable", "revision"), ("confirm", "live_revision")] {
        let current = pair().await;
        let response = owner.send(Method::PUT, "/api/v1/go-accounts/native-pair", Some(action),
            Some(serde_json::json!({"action":action,"revision":current[field].as_str().unwrap()})),
        ).await;
        assert_eq!(response.status.as_u16(), 204, "{:?}", response.body);
        assert_eq!(pair().await["approved"], action == "confirm");
    }
    reading_now(&chat.worker.f).await;
    resume.send(()).unwrap();
    assert!(chat.drain_commands().await.is_empty());
    timeout(WAIT, refused)
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    assert!(chat.drain_commands().await.is_empty());
    let refused_again = chat.compact(&owner, "old-execution").await;
    assert_eq!(
        refused_again.status.as_u16(),
        409,
        "{:?}",
        refused_again.body
    );
    let before = workload(&chat.worker.f).await;
    let assignment = chat.accounting(id).await;
    let pauses = chat.pauses().await;
    chat.purge(&owner).await;
    let after = workload(&chat.worker.f).await;
    assert_eq!(
        (
            before.active_paid,
            after.active_paid,
            after.awaiting_reflection_paid
        ),
        (0, 0, 0)
    );
    assert_eq!(assignment, ("paid".into(), "cancelled".into(), None));
    assert_eq!(
        pauses,
        serde_json::json!([{"reason":"session_stuck","compaction":"failed"}])
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_compact_http_full_insertion_releases_slot_for_same_chat_input() {
    use canterlot_hub::fault_injection::Point;

    let mut chat = Chat::create(testkit::db().await, "opencode", true, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner();
    let f = &mut chat.worker.f;
    let paused = f.hub.faults.pause_next(Point::BeforeCommandSend);
    marker(f, chat.conversation);
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let sender = f.hub.registry.command_sender(f.machine.machine_id).unwrap();
    let mut end = Uuid::nil();
    for _ in 0..sender.max_capacity() {
        end = marker(f, chat.conversation);
    }
    assert_eq!(sender.capacity(), 0);
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut chat.worker.f.peer, end).await;
    assert!(!frames.iter().any(|frame| matches!(&frame.msg,
        Some(pb::control_down::Msg::Command(command))
            if command.command_id == id.to_string())));
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    assert!(chat.drain_commands().await.is_empty());
    let input = owner.send(
        Method::POST, &format!("/api/v1/conversations/{}/inputs", chat.conversation),
        Some("next-input"), Some(serde_json::json!({"content":[{"type":"text","text":"Synthetic next turn"}],"device_id":"phone"})),
    ).await;
    assert_eq!(
        input.status.as_u16(),
        201,
        "same chat after full insertion: {:?}",
        input.body
    );
    assert_eq!(
        chat.accounting(id).await,
        ("free".into(), "cancelled".into(), None)
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn owner_compact_http_conflicting_journal_evidence_keeps_reservation_at_refusal() {
    use canterlot_hub::fault_injection::Point;

    let mut chat = Chat::create(testkit::db().await, "opencode", false, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    let faults = &chat.worker.f.hub.faults;
    let dequeue = faults.pause_next(Point::BeforeCommandSend);
    let refused = faults.pause_next(Point::AfterNativeCompactRefusal);
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    let resume = timeout(WAIT, dequeue).await.unwrap().unwrap();
    // Сохранившееся свидетельство нельзя переопределять по отсутствию
    // выдачи в текущем обработчике.
    sqlx::query(
        "insert into go_native_screened_records(command_id,journal_id,seq,class,outcome)
         values($1,$2,4,'status','disputed')",
    )
    .bind(id)
    .bind(chat.sj)
    .execute(&chat.worker.f.pool)
    .await
    .unwrap();
    Change::Depleted.apply(&mut chat).await;
    resume.send(()).unwrap();
    assert!(chat.drain_commands().await.is_empty());
    timeout(WAIT, refused)
        .await
        .unwrap()
        .unwrap()
        .send(())
        .unwrap();
    assert_eq!(
        chat.accounting(id).await,
        ("paid".into(), "assigned".into(), None)
    );
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
}

macro_rules! boundaries {
    ($change:ident, $admit:ident, $send:ident) => {
        #[tokio::test]
        async fn $admit() {
            let pool = testkit::db().await;
            before_issuance(pool, Change::$change).await;
        }

        #[cfg(feature = "fault-injection")]
        #[tokio::test]
        async fn $send() {
            let pool = testkit::db().await;
            before_send(pool, Change::$change).await;
        }
    };
}

boundaries!(
    Revoked,
    owner_compact_http_revoked_before_issuance,
    owner_compact_http_revoked_at_send
);
boundaries!(
    Replacement,
    owner_compact_http_replacement_before_issuance,
    owner_compact_http_replacement_at_send
);
boundaries!(
    Depleted,
    owner_compact_http_depleted_before_issuance,
    owner_compact_http_depleted_at_send
);
boundaries!(
    Stale,
    owner_compact_http_stale_before_issuance,
    owner_compact_http_stale_at_send
);

#[tokio::test]
async fn owner_compact_http_unknown_delivery_keeps_charge_and_blocks_model_work() {
    let mut chat = Chat::create(testkit::db().await, "pi", false, true).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200, "{:?}", posted.body);
    let id = requested(&posted);
    assert_eq!(chat.drain_commands().await.len(), 1);
    chat.cj(2, stored_body(&id.to_string(), 1)).await;
    let status = |state: pb::CompactionState| {
        Body::CompactionStatus(pb::CompactionStatus {
            command_id: id.to_string(),
            dispatch_attempt: 1,
            state: state as i32,
        })
    };
    chat.cj(3, status(pb::CompactionState::Completed)).await;
    assert_eq!(
        chat.accounting(id).await,
        ("paid".into(), "assigned".into(), None)
    );
    chat.cj(4, status(pb::CompactionState::Failed)).await;
    assert_eq!(
        chat.accounting(id).await,
        ("paid".into(), "uncertain".into(), None)
    );
    reading_now(&chat.worker.f).await;
    let load = workload(&chat.worker.f).await;
    assert_eq!((load.active_paid, load.awaiting_reflection_paid), (1, 0));
    assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
    assert_eq!(
        chat.compact(&owner, "another-compact")
            .await
            .status
            .as_u16(),
        409
    );
    let input = owner.send(
        Method::POST, &format!("/api/v1/conversations/{}/inputs", chat.conversation),
        Some("competing-input"), Some(serde_json::json!({"content":[{"type":"text","text":"Synthetic competing turn"}],"device_id":"phone"})),
    ).await;
    assert_eq!(input.status.as_u16(), 409, "{:?}", input.body);
    assert!(chat.drain_commands().await.is_empty());
    let stop = owner
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/stop", chat.conversation),
            Some("stop"),
            Some(serde_json::json!({"force":false})),
        )
        .await;
    assert_eq!(stop.status.as_u16(), 200, "{:?}", stop.body);
    let history = owner
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{}/history", chat.conversation),
            None,
            None,
        )
        .await;
    assert_eq!(history.status.as_u16(), 200, "{:?}", history.body);
    chat.purge(&owner).await;
    let archived = workload(&chat.worker.f).await;
    assert_eq!(
        (archived.active_paid, archived.awaiting_reflection_paid),
        (1, 0)
    );
}

#[tokio::test]
async fn owner_compact_http_pi_free_without_paid_sample() {
    completes(testkit::db().await, "pi", true).await;
}

#[tokio::test]
async fn owner_compact_http_requires_durable_start_storage() {
    let mut chat = Chat::launch(testkit::db().await, "pi", false, true, false).await;
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    assert_eq!(
        chat.compact(&owner, "no-start-cj").await.status.as_u16(),
        409
    );
    assert!(chat.drain_commands().await.is_empty());
    assert_eq!(counts(&chat.worker.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn owner_compact_http_refuses_rewind_fence() {
    let mut chat = Chat::create(testkit::db().await, "opencode", false, true).await;
    sqlx::query("update executions set retired_reason='rewound' where id::text=$1")
        .bind(&chat.start.execution_id)
        .execute(&chat.worker.f.pool)
        .await
        .unwrap();
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    assert_eq!(
        chat.compact(&owner, "rewind-fenced").await.status.as_u16(),
        409
    );
    assert!(chat.drain_commands().await.is_empty());
    assert_eq!(counts(&chat.worker.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn owner_compact_http_rejects_repriced_free_binding() {
    use canterlot_hub::{config::PriceConfig, go_policy::PolicyNamedAuthority, pricing::PriceBook};
    use std::{collections::BTreeMap, sync::Arc};

    let mut chat = Chat::create(testkit::db().await, "opencode", true, true).await;
    let f = &chat.worker.f;
    reading_now(f).await;
    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_with_go_native_execution();
    app.registry = app
        .registry
        .with_named_authority(Arc::new(PolicyNamedAuthority::new(
            PriceBook::with_overrides(&BTreeMap::from([(
                FREE_MODEL.into(),
                PriceConfig {
                    input: 1.0,
                    output: 1.0,
                    cache_read: None,
                    cache_write: None,
                },
            )])),
        )));
    let owner = TestClient::in_process(router(app)).as_owner();
    let denied = chat.compact(&owner, "repriced").await;
    assert_eq!(denied.status.as_u16(), 409, "{:?}", denied.body);
    assert!(chat.drain_commands().await.is_empty());
    assert_eq!(counts(&chat.worker.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn owner_compact_http_waits_for_stored_delegate_brief() {
    let mut chat = Chat::create(testkit::db().await, "opencode", false, true).await;
    let f = &chat.worker.f;
    sqlx::query(
        "insert into go_native_delegate_tasks
            (conversation_id,start_command_id,data_key,deadline,chain_depth,brief)
         values($1,$2,$3,clock_timestamp()+interval '1 minute',1,$4)",
    )
    .bind(chat.conversation)
    .bind(chat.start.command_id.parse::<Uuid>().unwrap())
    .bind(Uuid::now_v7())
    .bind("Synthetic task waiting for native Input")
    .execute(&f.pool)
    .await
    .unwrap();
    let owner = chat
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner();
    let refused = chat.compact(&owner, "pending-task").await;
    assert_eq!(refused.status.as_u16(), 409, "{:?}", refused.body);
    let task: (String, Option<String>) =
        sqlx::query_as("select state,brief from go_native_delegate_tasks where conversation_id=$1")
            .bind(chat.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        task,
        (
            "pending".into(),
            Some("Synthetic task waiting for native Input".into())
        )
    );
    assert!(chat.drain_commands().await.is_empty());
    assert_eq!(counts(&chat.worker.f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[tokio::test]
async fn native_auto_paid_compact_uses_original_selection() {
    let pool = testkit::db().await;
    let mut worker = GrantFixture::new(
        pool.clone(),
        &[CAPABILITY_INSTRUCTIONS_V1, CAPABILITY_COMPACT_V1],
        None,
        |_| {},
    )
    .await;
    let f = &mut worker.f;
    publish(&f.hub, &f.machine, &mut f.peer, start_report("pi")).await;
    activate(f).await;
    f.approve(MAIN.0).await;
    reading_now(f).await;
    let mut app = f.hub.app().clone();
    app.release = ReleaseGates::tests_with_go_native_execution();
    let owner = TestClient::in_process(router(app)).as_owner();
    let (conversation, start) = http::native_auto::launch_auto(f, &owner, "pi", MODEL).await;
    let mut chat = Chat {
        worker,
        conversation,
        start,
        sj: Uuid::now_v7(),
    };
    chat.cj(1, stored_body(&chat.start.command_id, 1)).await;
    chat.sj(1, launch_body(chat.start.execution_id.parse().unwrap()))
        .await;
    let posted = chat.compact(&owner, "compact").await;
    assert_eq!(posted.status.as_u16(), 200);
    let [frame]: [pb::Command; 1] = chat.drain_commands().await.try_into().unwrap();
    assert!(matches!(
        frame.kind,
        Some(pb::command::Kind::GoNativeCompact(_))
    ));
    assert_eq!(
        chat.accounting(requested(&posted)).await,
        ("paid".into(), "assigned".into(), None)
    );
    http::native_auto::assert_pin(&pool, conversation, 2).await;
}

#[cfg(feature = "fault-injection")]
mod contention {
    use super::*;
    use canterlot_hub::fault_injection::Point;

    const SHARED: &str = "select pg_advisory_xact_lock_shared(hashtextextended('canterlot:attributes:'||$1::text,0))";

    async fn through_first_timeout(pool: &PgPool, owner: Uuid, holder: i32) {
        wait_blocking_query(pool, holder, "select pg_advisory_xact_lock(%").await;
        // Второй читатель совместим с первым, но встаёт за ожидающей
        // исключительной блокировкой. Его пропустят после её таймаута.
        timeout(WAIT, sqlx::query(SHARED).bind(owner).execute(pool))
            .await
            .unwrap()
            .unwrap();
    }

    async fn contend_at_settlement<T>(
        pool: &PgPool,
        owner: Uuid,
        action: impl std::future::Future<Output = T>,
    ) -> T {
        // И назначение, и проверка перед отправкой сначала берут advisory-замок
        // владельца, затем строку owners. Встаём за ними до освобождения строки,
        // чтобы таймаут пришёлся именно на отмену после доказанного отказа.
        let mut row = pool.begin().await.unwrap();
        let row_pid: i32 =
            sqlx::query_scalar("select pg_backend_pid() from owners where id=$1 for update")
                .bind(owner)
                .fetch_one(&mut *row)
                .await
                .unwrap();
        let mut blocker = pool.begin().await.unwrap();
        let holder = locks::pid(&mut blocker).await;
        let (result, ()) = tokio::join!(action, async {
            let writer = wait_blocking_query(
                pool,
                row_pid,
                "select id from owners where id=$1 for no key update",
            )
            .await;
            let (locked, ()) = tokio::join!(
                sqlx::query(SHARED).bind(owner).execute(&mut *blocker),
                async {
                    assert_eq!(wait_blocking_query(pool, writer, SHARED).await, holder);
                    row.commit().await.unwrap();
                }
            );
            locked.unwrap();
            through_first_timeout(pool, owner, holder).await;
            blocker.commit().await.unwrap();
        });
        result
    }

    async fn chat(pool: PgPool) -> (Chat, TestClient) {
        let chat = Chat::create(pool, "opencode", false, true).await;
        sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
            .bind(chat.conversation)
            .bind(serde_json::json!([{"reason": "session_stuck"}]))
            .execute(&chat.worker.f.pool)
            .await
            .unwrap();
        let owner = chat
            .client(ReleaseGates::tests_with_go_native_execution())
            .as_owner();
        (chat, owner)
    }

    async fn check_released(mut chat: Chat, owner: TestClient, posted: TestResponse) {
        let id = requested(&posted);
        assert_eq!(
            chat.accounting(id).await,
            ("paid".into(), "cancelled".into(), None)
        );
        assert_eq!(workload(&chat.worker.f).await.active_paid, 0);
        assert_eq!(
            chat.pauses().await,
            serde_json::json!([{"reason":"session_stuck","compaction":"failed"}])
        );
        assert_eq!(chat.compact(&owner, "compact").await.body, posted.body);
        reading_now(&chat.worker.f).await;
        let next = chat.compact(&owner, "next-compact").await;
        assert_eq!(next.status.as_u16(), 200, "{:?}", next.body);
        let fresh = requested(&next);
        assert_ne!(fresh, id);
        let [sent]: [pb::Command; 1] = chat.drain_commands().await.try_into().unwrap();
        assert_eq!(sent.command_id, fresh.to_string());
        assert_eq!(
            chat.accounting(fresh).await,
            ("paid".into(), "assigned".into(), None)
        );
    }

    #[tokio::test]
    async fn owner_compact_paid_dequeue_refusal_survives_owner_lock() {
        let (mut chat, owner) = chat(testkit::db().await).await;
        let faults = &chat.worker.f.hub.faults;
        let dequeue = faults.pause_next(Point::BeforeCommandSend);
        let refused = faults.pause_next(Point::AfterNativeCompactRefusal);
        let posted = chat.compact(&owner, "compact").await;
        assert_eq!(posted.status.as_u16(), 200);
        let resume = timeout(WAIT, dequeue).await.unwrap().unwrap();
        Change::Depleted.apply(&mut chat).await;
        let pool = chat.worker.f.pool.clone();
        let owner_id = chat.worker.f.scope().owner;
        contend_at_settlement(&pool, owner_id, async {
            resume.send(()).unwrap();
            // Посторонняя команда проходит по Control даже при занятом владельце.
            assert!(chat.drain_commands().await.is_empty());
        })
        .await;
        timeout(WAIT, refused)
            .await
            .unwrap()
            .unwrap()
            .send(())
            .unwrap();
        check_released(chat, owner, posted).await;
    }

    #[tokio::test]
    async fn owner_compact_paid_authorization_timeout_keeps_reservation() {
        let (mut chat, owner) = chat(testkit::db().await).await;
        let faults = &chat.worker.f.hub.faults;
        let dequeue = faults.pause_next(Point::BeforeCommandSend);
        let refused = faults.pause_next(Point::AfterNativeCompactRefusal);
        let posted = chat.compact(&owner, "compact").await;
        assert_eq!(posted.status.as_u16(), 200);
        let resume = timeout(WAIT, dequeue).await.unwrap().unwrap();
        // Здесь занят уже первый замок. Таймаут самой проверки не доказывает отказ.
        let f = &chat.worker.f;
        let mut blocker = f.pool.begin().await.unwrap();
        let holder = locks::pid(&mut blocker).await;
        sqlx::query(SHARED)
            .bind(f.scope().owner)
            .execute(&mut *blocker)
            .await
            .unwrap();
        resume.send(()).unwrap();
        through_first_timeout(&f.pool, f.scope().owner, holder).await;
        blocker.commit().await.unwrap();
        assert!(chat.drain_commands().await.is_empty());
        timeout(WAIT, refused)
            .await
            .unwrap()
            .unwrap()
            .send(())
            .unwrap();
        assert_eq!(
            chat.accounting(requested(&posted)).await,
            ("paid".into(), "assigned".into(), None)
        );
        assert_eq!(workload(&chat.worker.f).await.active_paid, 1);
    }

    #[tokio::test]
    async fn owner_compact_paid_enqueue_refusal_survives_owner_lock() {
        let (mut chat, owner) = chat(testkit::db().await).await;
        let f = &chat.worker.f;
        let paused = f.hub.faults.pause_next(Point::BeforeCommandSend);
        marker(f, chat.conversation);
        let resume = timeout(WAIT, paused).await.unwrap().unwrap();
        let sender = f.hub.registry.command_sender(f.machine.machine_id).unwrap();
        let mut end = Uuid::nil();
        for _ in 0..sender.max_capacity() {
            end = marker(f, chat.conversation);
        }
        assert_eq!(sender.capacity(), 0);

        let posted =
            contend_at_settlement(&f.pool, f.scope().owner, chat.compact(&owner, "compact")).await;
        assert_eq!(posted.status.as_u16(), 200);
        resume.send(()).unwrap();
        let frames = drain_until_marker(&mut chat.worker.f.peer, end).await;
        assert!(!frames.iter().any(|frame| matches!(&frame.msg,
            Some(pb::control_down::Msg::Command(command))
                if command.command_id == requested(&posted).to_string())));
        check_released(chat, owner, posted).await;
    }
}
