//! Ревизии маршрута защищают первую выдачу, а не срок жизни беседы.
use super::*;
use canterlot_hub::{delivery::control::CompactOutcome, session::CAPABILITY_COMPACT_V1};
use native_auto::{allow, assert_pin, auto, change, pair, paired_with, request_auto, sample};

enum Edit {
    Policy,
    Whitelist,
}

impl Edit {
    async fn apply(self, f: &Fixture, owner: &TestClient) {
        let (path, body, expected) = match self {
            Self::Policy => {
                let path = "/api/v1/routing-policy";
                let mut view: Value = owner.send(Method::GET, path, None, None).await.json();
                view["policy"]["task_types"]["other"] = json!({
                    "title":"Other task","candidates":[{"harness":"codex","model":"default"}]
                });
                (
                    path,
                    json!({"revision":view["revision"],"policy":view["policy"]}),
                    (2, 1),
                )
            }
            Self::Whitelist => {
                let path = "/api/v1/spawn-whitelist";
                let mut view: Value = owner.send(Method::GET, path, None, None).await.json();
                view["entries"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"harness":"codex","model":"default"}));
                (path, json!({"entries":view["entries"]}), (1, 2))
            }
        };
        let saved = owner
            .send(Method::PUT, path, Some("edit"), Some(body))
            .await;
        assert_eq!(
            saved.status.as_u16(),
            200,
            "{}",
            String::from_utf8_lossy(&saved.body)
        );
        let revisions: (i64, i64) = sqlx::query_as(
            "select routing_policy_revision,spawn_whitelist_revision from owners where id=$1",
        )
        .bind(f.scope().owner)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(revisions, expected);
    }
}

async fn selected_pair(pool: PgPool, account: &str) -> (GrantFixture, TestClient, Value) {
    let (worker, owner, _, _) =
        paired_with(pool, &[CAPABILITY_INSTRUCTIONS_V1, CAPABILITY_COMPACT_V1]).await;
    for label in [PI.1, MAIN.1] {
        allow(&owner, label).await;
        sample(
            &worker.f,
            label,
            if label == account { [7; 3] } else { [18; 3] },
            false,
        )
        .await;
    }
    let body = request_auto(&worker.f, None);
    (worker, owner, body)
}

async fn established(pool: PgPool, account: &str) -> Chat {
    let (mut worker, owner, body) = selected_pair(pool, account).await;
    let created = auto(&owner, "create", &body).await;
    assert_eq!(created.status.as_u16(), 201);
    let receipt: Value = created.json();
    assert_eq!(receipt["label"], account);
    assert_eq!(receipt["started"], false);
    let id = serde_json::from_value(receipt["conversation_id"].clone()).unwrap();
    let end = marker(&worker.f, id);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut worker.f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(launch)) = &start.kind else {
        unreachable!()
    };
    assert_eq!(launch.binding.as_ref().unwrap().usage_source, account);
    let chat = Chat::establish_chat(worker, owner, id, start, pb::GoPricing::Paid, |execution| {
        let mut launch = launch_body(execution);
        let Some(Body::ExecutionState(running)) = launch.last_mut() else {
            unreachable!()
        };
        running.native_conversation_id = SESSION.into();
        launch
    })
    .await;
    // Другой профиль теперь выгоднее. Подтверждённый пустой Start не занял платный ход.
    let f = &chat.native.worker.f;
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
    sample(
        f,
        if account == MAIN.1 { PI.1 } else { MAIN.1 },
        [1; 3],
        false,
    )
    .await;
    chat
}

async fn compact(chat: &Chat, key: &str) -> TestResponse {
    chat.owner
        .send(Method::POST, &chat.native.url("compact"), Some(key), None)
        .await
}

async fn charged_once(chat: &Chat, command: pb::Command) {
    let Some(pb::command::Kind::GoNativeStart(start)) = &chat.native.start.kind else {
        unreachable!()
    };
    let binding = start.binding.as_ref().unwrap();
    let actual = match command.kind.unwrap() {
        pb::command::Kind::GoNativeInput(input) => input.binding,
        pb::command::Kind::GoNativeCompact(compact) => compact.binding,
        _ => panic!("unexpected command"),
    };
    assert_eq!(actual.as_ref(), Some(binding));
    let f = &chat.native.worker.f;
    assert_eq!(counts(f).await, (1, 1, 1, 2, 2, 1, 0));
    assert_pin(&f.pool, chat.native.conversation, 2).await;
    let assigned: bool = sqlx::query_scalar(
        "select exists(select 1 from quota_turn_assignments
         where turn_id=$1 and conversation_id=$2 and account=$3 and harness=$4
           and billing='paid' and state='assigned')",
    )
    .bind(command.command_id.parse::<Uuid>().unwrap())
    .bind(chat.native.conversation)
    .bind(&binding.usage_source)
    .bind(&binding.harness)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(assigned);
}

async fn input_on_original(mut chat: Chat) {
    let posted = chat.post("input", TEXT).await;
    assert_eq!(
        posted.status.as_u16(),
        201,
        "routed Input: {}",
        String::from_utf8_lossy(&posted.body)
    );
    let command = chat.native.deliver().await.command.unwrap();
    assert_eq!(posted.json::<Value>()["command_id"], command.command_id);
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::GoNativeInput(_))
    ));
    assert_eq!(chat.post("input", TEXT).await.body, posted.body);
    chat.native.assert_no_input_frame().await;
    charged_once(&chat, command).await;
}

async fn compact_on_original(mut chat: Chat) {
    let posted = compact(&chat, "compact").await;
    assert_eq!(
        posted.status.as_u16(),
        200,
        "routed Compact: {}",
        String::from_utf8_lossy(&posted.body)
    );
    let CompactOutcome::Requested { command_id } = posted.json() else {
        panic!("expected Compact")
    };
    assert_eq!(compact(&chat, "compact").await.body, posted.body);
    let f = &mut chat.native.worker.f;
    let end = marker(f, chat.native.execution);
    let [command]: [pb::Command; 1] = drain_until_marker(&mut f.peer, end)
        .await
        .into_iter()
        .filter_map(|frame| match frame.msg {
            Some(pb::control_down::Msg::Command(command))
                if command.command_id != end.to_string() =>
            {
                Some(command)
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    assert_eq!(command.command_id, command_id.to_string());
    assert!(matches!(
        command.kind,
        Some(pb::command::Kind::GoNativeCompact(_))
    ));
    charged_once(&chat, command).await;
}

#[tokio::test]
async fn pi_input_after_policy_edit() {
    let chat = established(testkit::db().await, PI.1).await;
    Edit::Policy.apply(&chat.native.worker.f, &chat.owner).await;
    input_on_original(chat).await;
}

#[tokio::test]
async fn opencode_input_after_whitelist_edit() {
    let chat = established(testkit::db().await, MAIN.1).await;
    Edit::Whitelist
        .apply(&chat.native.worker.f, &chat.owner)
        .await;
    input_on_original(chat).await;
}

#[tokio::test]
async fn pi_compact_after_whitelist_edit() {
    let chat = established(testkit::db().await, PI.1).await;
    Edit::Whitelist
        .apply(&chat.native.worker.f, &chat.owner)
        .await;
    compact_on_original(chat).await;
}

#[tokio::test]
async fn opencode_compact_after_policy_edit() {
    let chat = established(testkit::db().await, MAIN.1).await;
    Edit::Policy.apply(&chat.native.worker.f, &chat.owner).await;
    compact_on_original(chat).await;
}

#[tokio::test]
async fn pi_input_after_leader_change() {
    input_on_original(established(testkit::db().await, PI.1).await).await;
}

#[tokio::test]
async fn opencode_compact_after_leader_change() {
    compact_on_original(established(testkit::db().await, MAIN.1).await).await;
}

#[tokio::test]
async fn resume_after_policy_edit_keeps_paid_profile() {
    let chat = established(testkit::db().await, MAIN.1).await;
    let mut chat = stop_after_first(chat, "user_stop").await;
    Edit::Policy.apply(&chat.native.worker.f, &chat.owner).await;
    let posted = resume(&chat, &chat.owner, "resume").await;
    assert_eq!(
        posted.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&posted.body)
    );
    let f = &mut chat.native.worker.f;
    let end = marker(f, chat.native.execution);
    let [frame]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    assert_eq!(frame.execution_generation, 2);
    let Some(pb::command::Kind::GoNativeStart(body)) = frame.kind else {
        unreachable!()
    };
    assert_eq!(body.start.unwrap().native_conversation_id, SESSION);
    assert_pin(&f.pool, chat.native.conversation, 3).await;
    assert_eq!(counts(f).await, (1, 2, 2, 3, 3, 1, 0));
}

async fn denied(chat: &Chat, key: &str) {
    assert_eq!(
        chat.post(&format!("input-{key}"), TEXT)
            .await
            .status
            .as_u16(),
        409
    );
    assert_eq!(
        compact(chat, &format!("compact-{key}"))
            .await
            .status
            .as_u16(),
        409
    );
    let conversation = chat.native.conversation;
    let pool = &chat.native.worker.f.pool;
    assert_pin(pool, conversation, 1).await;
    let charges: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(conversation)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(charges, 0);
}

#[tokio::test]
async fn revoked_and_regranted_consent_cannot_replace_the_original() {
    let chat = established(testkit::db().await, PI.1).await;
    let owner = &chat.owner;
    assert_eq!(
        change(owner, &pair(owner, PI.1).await, "revoke_owner_auto").await,
        204
    );
    denied(&chat, "revoked").await;
    allow(owner, PI.1).await;
    denied(&chat, "rotated").await;
}

#[tokio::test]
async fn exhaustion_and_parallel_limit_still_refuse_the_original_pair() {
    let chat = established(testkit::db().await, MAIN.1).await;
    let f = &chat.native.worker.f;
    sample(f, MAIN.1, [100; 3], false).await;
    denied(&chat, "quota").await;
    sample(f, MAIN.1, [7; 3], false).await;
    let mut tx = f.pool.begin().await.unwrap();
    register(f, &mut tx, "opencode", f.now().await).await;
    tx.commit().await.unwrap();
    denied(&chat, "parallel").await;
}

#[tokio::test]
async fn missing_live_profile_cannot_move_to_the_new_leader() {
    let mut chat = established(testkit::db().await, PI.1).await;
    let f = &mut chat.native.worker.f;
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::MachineReport(start_report("opencode"))),
        })
        .await
        .unwrap();
    heartbeat_until_ack(&mut f.peer, 1).await;
    wait_synced(&f.hub, f.machine.machine_id, f.peer.connection).await;
    denied(&chat, "missing").await;
}

#[cfg(feature = "fault-injection")]
async fn pending(pool: PgPool, edit: Edit) {
    let (mut worker, owner, body) = selected_pair(pool, MAIN.1).await;
    let f = &mut worker.f;
    let paused = f
        .hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::BeforeNativeStartSend);
    let created = auto(&owner, "pending", &body).await;
    assert_eq!(created.status.as_u16(), 201);
    let release = timeout(WAIT, paused).await.unwrap().unwrap();
    edit.apply(f, &owner).await;
    release.send(()).unwrap();
    assert_eq!(auto(&owner, "pending", &body).await.body, created.body);
    let end = marker(f, Uuid::now_v7());
    assert!(starts(drain_until_marker(&mut f.peer, end).await).is_empty());
    assert_eq!(counts(f).await, (1, 1, 1, 1, 1, 0, 0));
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn policy_edit_before_first_delivery_fences_start() {
    pending(testkit::db().await, Edit::Policy).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn whitelist_edit_before_first_delivery_fences_start() {
    pending(testkit::db().await, Edit::Whitelist).await;
}
