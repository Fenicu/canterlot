use super::http::native_auto as paired;
use super::*;
use canterlot_hub::session::{CAPABILITY_COMPACT_V1, CAPABILITY_SESSION_TOOLS_V1};

const BRIEF: &str = "Synthetic delegate task";

async fn setup(
    pool: PgPool,
    harness: &str,
    model_id: &str,
    enable_grant: bool,
) -> (GrantFixture, Uuid, Uuid, ApprovalReceipt, Option<Uuid>) {
    let extra = [
        CAPABILITY_INSTRUCTIONS_V1,
        CAPABILITY_SESSION_TOOLS_V1,
        CAPABILITY_COMPACT_V1,
    ];
    let mut worker = GrantFixture::new(pool, &extra, None, |_| {}).await;
    let f = &mut worker.f;
    let mut report = start_report(harness);
    report.harnesses.last_mut().unwrap().models = vec![pb::ModelInfo {
        id: "synthetic-ordinary".into(),
        title: "Synthetic ordinary".into(),
        efforts: vec!["low".into()],
        ..Default::default()
    }];
    if model_id != MODEL {
        report.go_native_catalog.as_mut().unwrap().entries[0]
            .models
            .push(model(model_id, &["low"], "low"));
    }
    publish(&f.hub, &f.machine, &mut f.peer, report).await;
    activate(f).await;
    let receipt = f.approve(MAIN.0).await;
    if model_id == MODEL {
        reading_now(f).await;
    }
    let binding = active_binding(f, &receipt).await;
    let grant = if enable_grant {
        Some(set_grant(f, &binding, 0).await)
    } else {
        None
    };
    let (parent, execution) = target(f, &binding).await;
    sqlx::query(
        "update conversations set permission_mode='bypass', memory_domain='personal' where id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update owners set spawn_whitelist=$2 where id=$1")
        .bind(f.scope().owner)
        .bind(json!([
            {"harness":harness,"model":model_id},
            {"harness":harness,"model":"synthetic-ordinary"},
        ]))
        .execute(&f.pool)
        .await
        .unwrap();
    (worker, parent, execution, receipt, grant)
}

async fn agent(f: &Fixture, execution: Uuid, call: Uuid, args: &Value) -> pb::AgentCallResponse {
    agent_call(f, execution, call, "sessions.spawn", args).await
}

pub(super) async fn agent_call(
    f: &Fixture,
    execution: Uuid,
    call: Uuid,
    tool: &str,
    args: &Value,
) -> pb::AgentCallResponse {
    let channel = Endpoint::from_shared(format!("https://{}", f.hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&f.hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut request = Request::new(pb::AgentCallRequest {
        call_id: call.to_string(),
        execution_id: execution.to_string(),
        generation: 1,
        tool: tool.into(),
        arguments_json: args.to_string(),
    });
    let mut token: tonic::metadata::MetadataValue<_> =
        format!("Bearer {}", f.machine.token).parse().unwrap();
    token.set_sensitive(true);
    request.metadata_mut().insert("authorization", token);
    pb::worker_data_client::WorkerDataClient::new(channel)
        .agent_call(request)
        .await
        .unwrap()
        .into_inner()
}

fn args(harness: &str, model: &str) -> Value {
    json!({
        "harness": harness,
        "model": model,
        "effort": "low",
        "brief": BRIEF,
        "permission_mode": "bypass",
        "go_intent": {"kind":"explicit","account":MAIN.1},
        "queue": false,
    })
}

async fn hold_parent_activity_queue(
    f: &Fixture,
    parent: Uuid,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let scope = canterlot_hub::events::Scope::Conversations {
        owner_id: f.scope().owner,
    };
    let mut counter = f.pool.begin().await.unwrap();
    canterlot_hub::events::lock_scope(&mut counter, &scope)
        .await
        .unwrap();
    counter.commit().await.unwrap();

    let mut activity = f.pool.begin().await.unwrap();
    // Обновление проекции уже заняло очередь родителя. Ожидание диагностики
    // длиннее штатного только у этой транзакции, чтобы ошибку получила выдача.
    sqlx::query("set local deadlock_timeout='10s'")
        .execute(&mut *activity)
        .await
        .unwrap();
    sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
        .bind(parent)
        .execute(&mut *activity)
        .await
        .unwrap();
    activity
}

async fn publish_parent_activity(
    f: &Fixture,
    mut activity: sqlx::Transaction<'static, sqlx::Postgres>,
) -> Result<(), sqlx::Error> {
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *activity)
        .await?;
    let mut last = Vec::new();
    let reached = timeout(WAIT, async {
        loop {
            let stages: Vec<String> = sqlx::query_scalar(
                "with recursive chain(pid) as (
                    select $1::integer
                    union
                    select a.pid from pg_stat_activity a join chain b
                      on b.pid=any(pg_blocking_pids(a.pid))
                     where a.datname=current_database() and a.wait_event_type='Lock'
                 )
                 select case
                    when query like '%canterlot:send:%' then 'sender'
                    when query like '%queue_state%' and query like '%for update%' then 'queue'
                    when query like '%scope_counters%' then 'event_counter'
                    when query like '%from machines%' then 'machine'
                    when query like '%from conversations%' then 'conversation'
                    when query like '%canterlot:attributes:%' then 'owner'
                    else 'other'
                  end from chain join pg_stat_activity using(pid) where pid<>$1",
            )
            .bind(holder)
            .fetch_all(&f.pool)
            .await?;
            let first = stages.iter().any(|stage| stage == "queue");
            let duplicate = stages.iter().any(|stage| stage == "sender");
            last = stages;
            if first && duplicate {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    if reached.is_err() {
        println!("blocked stages behind the parent queue: {last:?}");
    }
    reached.expect("first issue queued at the parent and replay queued at the sender")?;
    println!("first issue waits for the parent queue, concurrent replay waits for the sender");
    let owner = canterlot_hub::events::Scope::Conversations {
        owner_id: f.scope().owner,
    };
    canterlot_hub::events::lock_scope(&mut activity, &owner).await?;
    activity.commit().await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    FixedAuto,
    Plain,
    ActivityContends,
    OwnerFollowup,
    StopAfterBriefDelivery,
}

async fn native_delegate_starts(
    pool: PgPool,
    harness: &str,
    model: &str,
    pricing: pb::GoPricing,
    scenario: Scenario,
) {
    let (mut worker, parent, execution, receipt, grant) = setup(pool, harness, model, true).await;
    let f = &mut worker.f;
    let call = Uuid::now_v7();
    let mut args = args(harness, model);
    if scenario == Scenario::FixedAuto {
        let owner = http::client(f, ReleaseGates::tests_with_go_native_execution()).as_owner();
        assert_eq!(
            paired::change(
                &owner,
                &paired::pair(&owner, MAIN.1).await,
                "grant_delegate_auto"
            )
            .await,
            204
        );
        args["go_intent"] = json!({"kind":"native_auto"});
    }
    let queued_activity = if scenario == Scenario::ActivityContends {
        Some(hold_parent_activity_queue(f, parent).await)
    } else {
        None
    };
    let (first, replay, activity) = tokio::join!(
        agent(f, execution, call, &args),
        agent(f, execution, call, &args),
        async {
            match queued_activity {
                Some(queued) => publish_parent_activity(f, queued).await,
                None => Ok(()),
            }
        },
    );
    if scenario == Scenario::ActivityContends {
        let outcome = |response: &pb::AgentCallResponse| {
            if response.error_code.is_empty() {
                "ok".to_owned()
            } else {
                response.error_code.clone()
            }
        };
        println!(
            "concurrent call outcomes: {} / {}",
            outcome(&first),
            outcome(&replay)
        );
    }
    assert!(activity.is_ok(), "parent activity was unable to publish");
    assert!(
        first.error_code.is_empty(),
        "native delegate start refused by hub: {} ({})",
        first.error_code,
        first.error_message,
    );
    assert_eq!(replay, first);
    let reply: Value = serde_json::from_str(&first.result_json).unwrap();
    assert_eq!(reply["status"], "pending_start");
    if scenario == Scenario::FixedAuto {
        assert_eq!(reply["reason"], "fixed_harness");
        assert_eq!(reply["label"], MAIN.1);
    }
    let child: Uuid = serde_json::from_value(reply["session_id"].clone()).unwrap();
    let end = marker(f, child);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .expect("exactly one native Start on authenticated Control");
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        unreachable!()
    };
    let binding = body.binding.as_ref().unwrap();
    assert_eq!(binding.pricing, pricing as i32);
    assert_eq!(binding.approval_request_id, receipt.request_id.to_string());
    assert_eq!(binding.usage_source, MAIN.1);
    let options = body.start.as_ref().unwrap();
    assert_eq!(options.conversation_id, child.to_string());
    assert_eq!(options.harness, harness);
    assert_eq!(options.model, model);
    assert!(options.native_conversation_id.is_empty() && options.worktree.is_none());
    assert_eq!(options.instructions.as_ref().unwrap().mode, "clean");
    assert!(options.isolate_mcp);
    assert!(
        options
            .capabilities
            .iter()
            .any(|cap| cap == CAPABILITY_SESSION_TOOLS_V1)
    );

    let linked: (Uuid, i32, Value) = sqlx::query_as(
        "select parent_conversation_id,spawn_depth,spawn_caller_go_intent
         from conversations where id=$1",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(linked, (parent, 1, args["go_intent"].clone()));
    let authority: (String, Uuid, Uuid) = sqlx::query_as(
        "select authority_actor,authority_initiator,authority_grant_id
         from go_native_reservations where conversation_id=$1 and start_anchor",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(authority, ("delegate".into(), parent, grant.unwrap()));
    assert_eq!(counts(f).await, (2, 2, 1, 1, 1, 0, 0));
    let before: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(child)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        before, 0,
        "Start cannot enqueue the task through ordinary delivery"
    );

    let mut conflict = args.clone();
    conflict["brief"] = json!("Another synthetic task");
    assert_eq!(
        agent(f, execution, call, &conflict).await.error_code,
        "invalid_arguments"
    );
    assert_eq!(counts(f).await, (2, 2, 1, 1, 1, 0, 0));
    let execution_id = start.execution_id.parse().unwrap();
    let start_operation = sqlx::query_scalar(
        "select operation_id from go_native_reservations where conversation_id=$1 and start_anchor",
    )
    .bind(child)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut native = OwnerInput {
        worker,
        conversation: child,
        execution: execution_id,
        start_operation,
        start,
    };
    #[cfg(feature = "fault-injection")]
    if pricing == pb::GoPricing::Free {
        let bus = canterlot_hub::bus::EventBus::local();
        let scope = canterlot_hub::events::Scope::Conversation { id: child }.key();
        for _ in 0..32 {
            bus.drop_next_notice(&scope);
        }
    }
    native.establish().await;
    if scenario == Scenario::OwnerFollowup {
        let response = submit_followup(&native, "before-brief").await;
        assert_eq!(response.status.as_u16(), 409);
        let replay = agent(&native.worker.f, execution, call, &args).await;
        assert!(replay.error_code.is_empty(), "{}", replay.error_message);
        let pending: Value = serde_json::from_str(&replay.result_json).unwrap();
        assert!(matches!(
            pending["status"].as_str(),
            Some("pending_start" | "pending_input")
        ));
    }
    let delivery = native.deliver().await;
    let probe = delivery.correlation.unwrap();
    let input_command = delivery.command.unwrap();
    let Some(pb::command::Kind::GoNativeInput(input)) = &input_command.kind else {
        panic!("native initial Input required");
    };
    let Some(pb::command::Kind::GoNativeStart(start)) = &native.start.kind else {
        unreachable!()
    };
    assert_eq!(input.binding, start.binding);
    let input = input.input.as_ref().unwrap();
    assert!(!input.direct_owner_input);
    assert_eq!(input.conversation_id, child.to_string());
    assert!(matches!(input.content.as_slice(), [block]
        if matches!(&block.block, Some(pb::content_block::Block::Text(text)) if text.text.contains(BRIEF))));
    let command: Uuid = input_command.command_id.parse().unwrap();
    let f = &mut native.worker.f;
    assert_eq!(probe.command_id, input_command.command_id);
    let saved: Value = sqlx::query_scalar(
        "select jsonb_build_array(i.input_seq,i.owner_authored,i.direct_owner_input,i.origin is not null,
                r.authority_actor,r.authority_initiator,r.authority_grant_id,t.connection_id,a.billing)
         from inputs i join go_native_reservations r using(command_id)
         join go_native_transfer_intents t using(command_id)
         join quota_turn_assignments a on a.turn_id=i.command_id
         where i.conversation_id=$1 and i.command_id=$2",
    )
    .bind(child)
    .bind(command)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let billing = if pricing == pb::GoPricing::Paid {
        "paid"
    } else {
        "free"
    };
    assert_eq!(
        saved,
        json!([
            1,
            false,
            false,
            true,
            "delegate",
            parent,
            grant,
            f.scope().control,
            billing
        ])
    );

    if scenario == Scenario::StopAfterBriefDelivery {
        assert!(matches!(
            request_stop_execution(
                &f.pool,
                f.scope().owner,
                parent,
                false,
                "stop-after-brief",
                Uuid::now_v7(),
            )
            .await
            .unwrap(),
            canterlot_hub::delivery::control::StopExecutionOutcome::Requested { .. }
        ));
    }
    finish_input(&mut native, &input_command.command_id, 2, 3).await;
    let f = &native.worker.f;
    let settled: (String, String, Option<i64>, String) = sqlx::query_as(
        "select i.state,a.state,a.completion_seq,q.run_slot from inputs i
         join quota_turn_assignments a on a.turn_id=i.command_id
         join queue_state q on q.conversation_id=i.conversation_id
         where i.conversation_id=$1 and i.command_id=$2",
    )
    .bind(child)
    .bind(command)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        settled,
        (
            "accepted".into(),
            "completed".into(),
            (pricing == pb::GoPricing::Paid).then_some(1),
            "free".into()
        )
    );
    let replay = agent(f, execution, call, &args).await;
    assert!(replay.error_code.is_empty(), "{}", replay.error_message);
    let completed: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(completed["session_id"], reply["session_id"]);
    assert_eq!(completed["status"], "started");
    assert!(!replay.result_json.contains(BRIEF));
    assert_eq!(counts(f).await, (2, 2, 1, 2, 2, 1, 0));
    assert_eq!(native.counts().await, (1, 1, 1, 1, 1));
    native.assert_no_input_frame().await;
    if scenario == Scenario::OwnerFollowup {
        let response = submit_followup(&native, "after-brief").await;
        assert_eq!(
            response.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        let submitted: Value = response.json();
        assert_eq!(submitted["input_seq"], 2);
        let delivered = native.deliver().await.command.unwrap();
        assert_eq!(delivered.execution_id, execution_id.to_string());
        assert_eq!(
            delivered.command_id,
            submitted["command_id"].as_str().unwrap()
        );
        let Some(pb::command::Kind::GoNativeInput(body)) = delivered.kind else {
            panic!("native owner Input required");
        };
        let Some(pb::command::Kind::GoNativeStart(start)) = &native.start.kind else {
            unreachable!()
        };
        assert_eq!(body.binding, start.binding);
        assert!(!body.input.unwrap().direct_owner_input);
        let f = &native.worker.f;
        let saved: Value = sqlx::query_scalar(
            "select jsonb_build_array(i.owner_authored,i.direct_owner_input,i.origin is null,
                         r.authority_actor,r.authority_initiator,r.authority_grant_id)
             from inputs i join go_native_reservations r using(command_id)
             where i.conversation_id=$1 and i.input_seq=2",
        )
        .bind(child)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            saved,
            json!([true, true, true, "owner", f.scope().owner, null])
        );
        // Уже выданный ввод закрывается по журналу после отзыва исходного разрешения.
        let mut tx = f.pool.begin().await.unwrap();
        testkit::revoke_native_delegation_in_tx(
            &mut tx,
            testkit::DelegationChange {
                owner: f.scope().owner,
                approval_id: receipt.request_id,
                expected_revision: 1,
            },
        )
        .await
        .unwrap()
        .unwrap();
        tx.commit().await.unwrap();
        finish_input(&mut native, &delivered.command_id, 3, 6).await;
        let f = &native.worker.f;
        let settled: (String, String, i64) = sqlx::query_as(
            "select i.state,a.state,a.completion_seq from inputs i
               join quota_turn_assignments a on a.turn_id=i.command_id
              where i.conversation_id=$1 and i.input_seq=2",
        )
        .bind(child)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(settled, ("accepted".into(), "completed".into(), 2));
        let response = submit_followup(&native, "after-revocation").await;
        assert_eq!(response.status.as_u16(), 409);
        assert_eq!(
            response.json::<Value>()["error"]["details"]["reason"],
            "go_policy_refused"
        );
        native.assert_no_input_frame().await;
    }
}

pub(super) async fn finish_input(
    native: &mut OwnerInput,
    command: &str,
    cj_seq: u64,
    after_sj: u64,
) {
    let f = &mut native.worker.f;
    let mut stored = batch(
        f.peer.journal.parse().unwrap(),
        vec![stored_body(command, 1)],
    );
    stored.records[0].seq = cj_seq;
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::CjRecords(stored)),
        })
        .await
        .unwrap();
    loop {
        let frame = next_down(&mut f.peer).await;
        assert!(!is_input_frame(frame.msg.as_ref()));
        if matches!(frame.msg, Some(pb::control_down::Msg::CjAck(ack)) if ack.up_to_seq == cj_seq) {
            break;
        }
    }
    let sj = sqlx::query_scalar(
        "select journal_id from go_native_journal_facts where seq=3 and fact='running'
         and command_id=(select command_id from go_native_reservations where conversation_id=$1 and start_anchor)",
    )
    .bind(native.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let mut records = batch(
        sj,
        vec![
            Body::TransmissionStarted(pb::InputTransmissionStarted {
                command_id: command.to_owned(),
                dispatch_attempt: 1,
                ..Default::default()
            }),
            Body::InputAccepted(pb::InputAccepted {
                command_id: command.to_owned(),
                dispatch_attempt: 1,
                ..Default::default()
            }),
            Body::RunFinished(pb::RunFinished {
                execution_id: native.execution.to_string(),
                input_command_id: command.to_owned(),
                end: pb::RunEnd::Completed as i32,
                duration_ms: 1000,
                ..Default::default()
            }),
        ],
    );
    for record in &mut records.records {
        record.seq += after_sj;
    }
    native
        .worker
        .data_tx
        .as_ref()
        .unwrap()
        .send(pb::DataUp {
            msg: Some(pb::data_up::Msg::SjRecords(records)),
        })
        .await
        .unwrap();
    let ack = timeout(WAIT, native.worker._data_down.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(ack.msg, Some(pb::data_down::Msg::SjAck(ack))
        if ack.journal_id == sj.to_string() && ack.up_to_seq == after_sj + 3));
}

async fn submit_followup(native: &OwnerInput, key: &str) -> testkit::TestResponse {
    native
        .client(ReleaseGates::tests_with_native_input_and_catalog())
        .as_owner()
        .send(
            Method::POST,
            &native.url("inputs"),
            Some(key),
            Some(body("Synthetic owner follow-up")),
        )
        .await
}

#[tokio::test]
async fn explicit_native_delegate_accepts_owner_followup_after_brief() {
    native_delegate_starts(
        testkit::db().await,
        "opencode",
        MODEL,
        pb::GoPricing::Paid,
        Scenario::OwnerFollowup,
    )
    .await;
}

#[tokio::test]
async fn explicit_native_delegate_starts_paid_opencode_once() {
    native_delegate_starts(
        testkit::db().await,
        "opencode",
        MODEL,
        pb::GoPricing::Paid,
        Scenario::Plain,
    )
    .await;
}

#[tokio::test]
async fn explicit_native_delegate_delivered_brief_settles_after_exact_parent_stop() {
    native_delegate_starts(
        testkit::db().await,
        "opencode",
        MODEL,
        pb::GoPricing::Paid,
        Scenario::StopAfterBriefDelivery,
    )
    .await;
}

#[tokio::test]
async fn explicit_native_delegate_starts_free_pi_once() {
    native_delegate_starts(
        testkit::db().await,
        "pi",
        http::FREE_MODEL,
        pb::GoPricing::Free,
        Scenario::Plain,
    )
    .await;
}

#[tokio::test]
async fn explicit_native_delegate_concurrent_replay_respects_activity_lock_order() {
    use tracing_subscriber::{filter::filter_fn, prelude::*};

    let errors = tracing_subscriber::fmt::layer()
        .with_test_writer()
        .without_time()
        .with_filter(filter_fn(|metadata| {
            metadata.target() == "canterlot_hub::session_tools"
                && *metadata.level() == tracing::Level::ERROR
        }));
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(errors));
    native_delegate_starts(
        testkit::db().await,
        "opencode",
        MODEL,
        pb::GoPricing::Paid,
        Scenario::ActivityContends,
    )
    .await;
}

#[tokio::test]
async fn explicit_native_delegate_requires_grant_and_preserves_ordinary_spawn() {
    let (worker, parent, execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, false).await;
    let f = &worker.f;
    let mut args = args("opencode", MODEL);
    let refused = agent(f, execution, Uuid::now_v7(), &args).await;
    assert!(!refused.error_code.is_empty());
    assert_eq!(counts(f).await, (1, 1, 0, 0, 0, 0, 0));

    args.as_object_mut().unwrap().remove("go_intent");
    args["model"] = json!("synthetic-ordinary");
    let ordinary = agent(f, execution, Uuid::now_v7(), &args).await;
    assert!(
        ordinary.error_code.is_empty(),
        "{}: {}",
        ordinary.error_code,
        ordinary.error_message
    );
    let reply: Value = serde_json::from_str(&ordinary.result_json).unwrap();
    assert_eq!(reply["status"], "started");
    let child: Uuid = serde_json::from_value(reply["session_id"].clone()).unwrap();
    let ordinary_count: i64 = sqlx::query_scalar(
        "select count(*) from inputs i join conversations c on c.id=i.conversation_id
         where i.conversation_id=$1 and c.parent_conversation_id=$2 and i.content::text like $3",
    )
    .bind(child)
    .bind(parent)
    .bind(format!("%{BRIEF}%"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(ordinary_count, 1);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_native_delegate_drops_dequeued_input_after_grant_replacement() {
    use canterlot_hub::fault_injection::Point;

    let (mut worker, _, parent_execution, receipt, old_grant) =
        setup(testkit::db().await, "pi", MODEL, true).await;
    let f = &mut worker.f;
    let call = Uuid::now_v7();
    let args = args("pi", MODEL);
    let response = agent(f, parent_execution, call, &args).await;
    assert!(response.error_code.is_empty(), "{}", response.error_message);
    let reply: Value = serde_json::from_str(&response.result_json).unwrap();
    let conversation = serde_json::from_value(reply["session_id"].clone()).unwrap();
    let end = marker(f, conversation);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .expect("one Start");
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        unreachable!()
    };
    let binding = body.binding.clone().unwrap();
    let execution = start.execution_id.parse().unwrap();
    let mut native = OwnerInput {
        worker,
        conversation,
        execution,
        start_operation: call,
        start,
    };
    native.establish().await;
    let probe = native.probe().await;
    let paused = native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    native.ready(&probe).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();

    let f = &native.worker.f;
    let mut tx = f.pool.begin().await.unwrap();
    let change = testkit::DelegationChange {
        owner: f.scope().owner,
        approval_id: receipt.request_id,
        expected_revision: 1,
    };
    let revoked = testkit::revoke_native_delegation_in_tx(&mut tx, change)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(revoked.revision, 2);
    tx.commit().await.unwrap();
    let replacement = set_grant(f, &binding, 2).await;
    assert_ne!(Some(replacement), old_grant);
    let end = marker(f, execution);
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut native.worker.f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    let f = &native.worker.f;
    let replay = agent(f, parent_execution, call, &args).await;
    assert!(replay.error_code.is_empty(), "{}", replay.error_message);
    let held: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(held["session_id"], reply["session_id"]);
    assert_eq!(held["status"], "held");
    assert_eq!(counts(f).await, (2, 2, 1, 2, 2, 1, 0));
    let state: (String, Uuid) = sqlx::query_as(
        "select a.state,r.authority_grant_id from quota_turn_assignments a
           join go_native_reservations r on r.command_id=a.turn_id where r.conversation_id=$1",
    )
    .bind(conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, ("assigned".into(), old_grant.unwrap()));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn explicit_native_delegate_holds_durable_brief_after_losing_original_link() {
    let (mut worker, _, execution, _, _) = setup(testkit::db().await, "pi", MODEL, true).await;
    let call = Uuid::now_v7();
    let args = args("pi", MODEL);
    let first = agent(&worker.f, execution, call, &args).await;
    assert!(first.error_code.is_empty(), "{}", first.error_message);
    let reply: Value = serde_json::from_str(&first.result_json).unwrap();
    let child: Uuid = serde_json::from_value(reply["session_id"].clone()).unwrap();
    let end = marker(&worker.f, child);
    let frames = drain_until_marker(&mut worker.f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert_eq!(starts(frames).len(), 1);
    let pending: (String, String) =
        sqlx::query_as("select state,brief from go_native_delegate_tasks where conversation_id=$1")
            .bind(child)
            .fetch_one(&worker.f.pool)
            .await
            .unwrap();
    assert_eq!(pending, ("pending".into(), BRIEF.into()));
    // Воркера заменили после кадра Start и до подтверждения любого журнала.
    worker.attach_replacement_data().await;

    let replay = agent(&worker.f, execution, call, &args).await;
    assert!(replay.error_code.is_empty(), "{}", replay.error_message);
    let held: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(held["session_id"], reply["session_id"]);
    assert_eq!(
        held["status"], "held",
        "replay falsely reported success after the original launch connection was lost"
    );
    assert_eq!(reply["status"], "pending_start");
    assert!(!replay.result_json.contains(BRIEF));
    let f = &worker.f;
    let task: Value = sqlx::query_scalar(
        "select content from inputs where conversation_id=$1 and service_note
           and content::text like $2",
    )
    .bind(child)
    .bind(format!("%{BRIEF}%"))
    .fetch_one(&f.pool)
    .await
    .expect("held task is durable and visible in the child's conversation");
    assert!(task.to_string().contains(BRIEF));
    let turns: i64 =
        sqlx::query_scalar("select count(*) from quota_turn_assignments where conversation_id=$1")
            .bind(child)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(turns, 0);
    let receipts: Vec<Value> =
        sqlx::query_scalar("select response from idempotency_keys where owner_id=$1")
            .bind(f.scope().owner)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert!(
        receipts
            .iter()
            .all(|value| !value.to_string().contains(BRIEF))
    );
}

#[tokio::test]
async fn explicit_native_delegate_restart_holds_and_purge_removes_brief() {
    use canterlot_hub::{
        deletion, dispatcher::Dispatcher, scheduler::Scheduler, session::Registry,
    };

    let (mut worker, _, execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let call = Uuid::now_v7();
    let args = args("opencode", MODEL);
    let f = &mut worker.f;
    let response = agent(f, execution, call, &args).await;
    assert!(response.error_code.is_empty(), "{}", response.error_message);
    let answer: Value = serde_json::from_str(&response.result_json).unwrap();
    assert_eq!(answer["status"], "pending_start");
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let end = marker(f, child);
    assert_eq!(starts(drain_until_marker(&mut f.peer, end).await).len(), 1);

    // У нового хаба та же база и своя пустая карта доверенных соединений.
    let (dispatcher, _rx) = Dispatcher::channel();
    let restarted = Scheduler::new(f.pool.clone(), dispatcher, Default::default())
        .with_limits(Registry::new(Default::default()), LimitsConfig::default());
    restarted.maintenance().await.unwrap();
    let held: (String, Option<String>, i64) = sqlx::query_as(
        "select t.state,t.brief,
                (select count(*) from inputs where conversation_id=$1 and service_note
                   and content::text like $2)
           from go_native_delegate_tasks t where t.conversation_id=$1",
    )
    .bind(child)
    .bind(format!("%{BRIEF}%"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(held, ("held".into(), None, 1));
    let end = marker(f, child);
    let frames = drain_until_marker(&mut f.peer, end).await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref()))
    );
    assert!(starts(frames).is_empty());
    assert_eq!(counts(f).await, (2, 2, 1, 1, 1, 0, 0));

    sqlx::query(
        "update executions set state='stopped',outcome='user_stop' where conversation_id=$1",
    )
    .bind(child)
    .execute(&f.pool)
    .await
    .unwrap();
    deletion::trash(
        &f.pool,
        f.scope().owner,
        child,
        "trash-synthetic-held-delegate",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    deletion::purge(
        &f.pool,
        f.hub.app().blobs.as_ref(),
        f.scope().owner,
        child,
        f.now().await,
        "purge-synthetic-held-delegate",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let remains: (i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from go_native_delegate_tasks where conversation_id=$1),
                (select count(*) from inputs where conversation_id=$1),
                (select count(*) from events where conversation_id=$1 and payload::text like $2)",
    )
    .bind(child)
    .bind(format!("%{BRIEF}%"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(remains, (0, 0, 0));
    let replay = agent(f, execution, call, &args).await;
    assert_eq!(replay.error_code, "session_not_found");
    assert_eq!(counts(f).await, (1, 1, 0, 0, 0, 0, 0));
}

async fn start_child(mut worker: GrantFixture, parent_execution: Uuid, call: Uuid) -> OwnerInput {
    let f = &mut worker.f;
    let answer = agent(f, parent_execution, call, &args("opencode", MODEL)).await;
    assert!(answer.error_code.is_empty(), "{}", answer.error_message);
    let response: Value = serde_json::from_str(&answer.result_json).unwrap();
    assert_eq!(response["status"], "pending_start");
    let child: Uuid = serde_json::from_value(response["session_id"].clone()).unwrap();
    let end = marker(f, child);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .expect("one Start");
    OwnerInput {
        worker,
        conversation: child,
        execution: start.execution_id.parse().unwrap(),
        start_operation: call,
        start,
    }
}

async fn wait_for_input_or_held(pool: &PgPool, child: Uuid) -> (String, String, String, bool) {
    observe_backend(async || {
        sqlx::query_as(
            "select t.state,i.state,a.state,exists(
                 select 1 from go_native_transfer_intents where command_id=i.command_id)
               from go_native_delegate_tasks t join inputs i on i.id=t.input_id
               join quota_turn_assignments a on a.turn_id=i.command_id
              where t.conversation_id=$1 and (t.state='held' or i.state='dispatched')",
        )
        .bind(child)
        .fetch_optional(pool)
        .await
        .unwrap()
    })
    .await
    .expect("the exact delegate Input was held or issued")
}

#[tokio::test]
async fn explicit_native_delegate_cancels_exact_unissued_brief_after_readiness_refusal() {
    let (worker, _, parent_execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let call = Uuid::now_v7();
    let mut native = start_child(worker, parent_execution, call).await;
    native.establish().await;
    let probe = native.probe().await;
    let f = &native.worker.f;
    let call_args = args("opencode", MODEL);
    let replay = agent(f, parent_execution, call, &call_args).await;
    let pending: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(pending["status"], "pending_input");
    f.peer
        .tx
        .send(pb::ControlUp {
            msg: Some(Up::GoNativeInputReadinessReply(
                pb::GoNativeInputReadinessReply {
                    go_native_input_reconcile_v1: None,
                    correlation: Some(probe.clone()),
                    status: pb::GoNativeInputReadinessStatus::ProbeBusy as i32,
                    offer_id: String::new(),
                },
            )),
        })
        .await
        .unwrap();
    let state = wait_for_input_or_held(&f.pool, native.conversation).await;
    assert_eq!(
        state,
        ("held".into(), "cancelled".into(), "cancelled".into(), false)
    );

    // Запоздалый положительный ответ сохраняет отмену и не выдаёт кадр.
    native.ready(&probe).await;
    native.assert_no_input_frame().await;
    let f = &native.worker.f;
    let replay = agent(f, parent_execution, call, &call_args).await;
    let again = agent(f, parent_execution, call, &call_args).await;
    assert_eq!(replay, again);
    let held: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(held["status"], "held");
    assert_eq!(held["session_id"], json!(native.conversation));
    assert!(!replay.result_json.contains(BRIEF));
    let history: (Value, bool, i64, String) = sqlx::query_as(
        "select i.content,i.origin is not null,
                (select count(*) from inputs h where h.conversation_id=i.conversation_id
                    and h.service_note),
                q.run_slot
           from inputs i join go_native_delegate_tasks t on t.input_id=i.id
           join queue_state q on q.conversation_id=i.conversation_id
          where i.command_id=$1 and i.conversation_id=$2",
    )
    .bind(probe.command_id.parse::<Uuid>().unwrap())
    .bind(native.conversation)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(history.0.to_string().contains(BRIEF));
    assert_eq!((history.1, history.2, history.3), (true, 1, "free".into()));
    let refused = submit_followup(&native, "after-unissued-brief").await;
    assert_eq!(refused.status.as_u16(), 409);
    let compact = native
        .client(ReleaseGates::tests_with_go_native_execution())
        .as_owner()
        .send(
            Method::POST,
            &native.url("compact"),
            Some("compact-held-brief"),
            None,
        )
        .await;
    assert!(
        (200..300).contains(&compact.status.as_u16()),
        "{}",
        String::from_utf8_lossy(&compact.body)
    );
    assert!(matches!(
        request_stop_execution(
            &f.pool,
            f.scope().owner,
            native.conversation,
            false,
            "stop-held-brief",
            Uuid::now_v7(),
        )
        .await
        .unwrap(),
        canterlot_hub::delivery::control::StopExecutionOutcome::Requested { .. }
    ));
}

#[cfg(feature = "fault-injection")]
async fn stop_during<T>(
    pool: &PgPool,
    owner: Uuid,
    parent: Uuid,
    boundary: impl AsyncFnOnce() -> T,
) -> T {
    // Stop занял строку исполнения, но ещё не записал флаг. Чтение
    // без замка увидит прежнее работающее исполнение.
    sqlx::raw_sql(
        "create function test_stop_parent() returns trigger language plpgsql as $$
           begin perform pg_advisory_xact_lock(741656); return new; end $$;
         create trigger test_stop_parent before update of owner_stop_requested on executions
           for each row when (new.owner_stop_requested and not old.owner_stop_requested)
           execute function test_stop_parent();",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut blocker = pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    sqlx::query("select pg_advisory_xact_lock(741656)")
        .execute(&mut *blocker)
        .await
        .unwrap();
    let stop = request_stop_execution(
        pool,
        owner,
        parent,
        false,
        "stop-delegate-parent",
        Uuid::now_v7(),
    );
    let mut stop = Box::pin(stop);
    tokio::select! {
        _ = wait_blocking_query(pool, holder, "update executions e set owner_stop_requested%") => {}
        outcome = &mut stop => panic!("Stop completed before the parent boundary: {outcome:?}"),
    }
    let observation = boundary().await;
    blocker.commit().await.unwrap();
    assert!(matches!(
        timeout(WAIT, stop).await.unwrap().unwrap(),
        canterlot_hub::delivery::control::StopExecutionOutcome::Requested { .. }
    ));
    observation
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_native_delegate_dequeues_start_during_parent_activity_projection() {
    use canterlot_hub::fault_injection::Point;

    let (mut worker, parent, execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let f = &mut worker.f;
    let paused = f.hub.faults.pause_next(Point::BeforeCommandSend);
    let response = agent(f, execution, Uuid::now_v7(), &args("opencode", MODEL)).await;
    assert!(response.error_code.is_empty(), "{}", response.error_message);
    let answer: Value = serde_json::from_str(&response.result_json).unwrap();
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let activity = hold_parent_activity_queue(f, parent).await;
    let end = marker(f, child);
    resume.send(()).unwrap();
    let frames = drain_until_marker(&mut f.peer, end).await;
    activity.commit().await.unwrap();
    assert_eq!(starts(frames).len(), 1);
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_native_delegate_serializes_start_with_exact_parent_stop() {
    use canterlot_hub::fault_injection::Point;

    let (mut worker, parent, execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let f = &mut worker.f;
    let call = Uuid::now_v7();
    let paused = f.hub.faults.pause_next(Point::BeforeCommandSend);
    let response = agent(f, execution, call, &args("opencode", MODEL)).await;
    assert!(response.error_code.is_empty(), "{}", response.error_message);
    let answer: Value = serde_json::from_str(&response.result_json).unwrap();
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let end = marker(f, child);
    let pool = f.pool.clone();
    let owner = f.scope().owner;
    let frames = stop_during(&pool, owner, parent, async || {
        resume.send(()).unwrap();
        drain_until_marker(&mut f.peer, end).await
    })
    .await;
    assert!(
        starts(frames).is_empty(),
        "Start passed the exact caller's in-flight Stop"
    );
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_native_delegate_serializes_brief_issue_with_exact_parent_stop() {
    let (worker, parent, parent_execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let mut native = start_child(worker, parent_execution, Uuid::now_v7()).await;
    native.establish().await;
    let probe = native.probe().await;
    let pool = native.worker.f.pool.clone();
    let owner = native.worker.f.scope().owner;
    let state = stop_during(&pool, owner, parent, async || {
        native.ready(&probe).await;
        wait_for_input_or_held(&pool, native.conversation).await
    })
    .await;
    assert_eq!(state.0, "held");
    assert!(
        !state.3,
        "the brief acquired a transfer intent while the exact caller was stopping"
    );
    native.assert_no_input_frame().await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn explicit_native_delegate_serializes_brief_dequeue_with_exact_parent_stop() {
    use canterlot_hub::fault_injection::Point;

    let (worker, parent, parent_execution, _, _) =
        setup(testkit::db().await, "opencode", MODEL, true).await;
    let mut native = start_child(worker, parent_execution, Uuid::now_v7()).await;
    native.establish().await;
    let probe = native.probe().await;
    let paused = native
        .worker
        .f
        .hub
        .faults
        .pause_next(Point::BeforeCommandSend);
    native.ready(&probe).await;
    let resume = timeout(WAIT, paused).await.unwrap().unwrap();
    let f = &mut native.worker.f;
    let end = marker(f, native.execution);
    let pool = f.pool.clone();
    let owner = f.scope().owner;
    let frames = stop_during(&pool, owner, parent, async || {
        resume.send(()).unwrap();
        drain_until_marker(&mut f.peer, end).await
    })
    .await;
    assert!(
        frames
            .iter()
            .all(|frame| !is_input_frame(frame.msg.as_ref())),
        "the brief passed dequeue during the exact caller's Stop"
    );
    let issued: (String, String, bool) = sqlx::query_as(
        "select i.state,a.state,exists(
             select 1 from go_native_transfer_intents where command_id=i.command_id)
           from inputs i join quota_turn_assignments a on a.turn_id=i.command_id
          where i.conversation_id=$1 and i.command_id=$2",
    )
    .bind(native.conversation)
    .bind(probe.command_id.parse::<Uuid>().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(issued, ("dispatched".into(), "assigned".into(), true));
}

#[tokio::test]
async fn native_auto_spawn_fixed_free_pi_delivers_once() {
    let pool = testkit::db().await;
    native_delegate_starts(
        pool,
        "pi",
        http::FREE_MODEL,
        pb::GoPricing::Free,
        Scenario::FixedAuto,
    )
    .await;
}

async fn routed_parent(pool: PgPool) -> (GrantFixture, TestClient, Uuid, Uuid) {
    let (worker, owner, main, _) = paired::paired_with(
        pool,
        &[
            CAPABILITY_INSTRUCTIONS_V1,
            CAPABILITY_SESSION_TOOLS_V1,
            CAPABILITY_COMPACT_V1,
        ],
    )
    .await;
    let f = &worker.f;
    let (parent, execution) = target(f, &active_binding(f, &main).await).await;
    sqlx::query(
        "update conversations set permission_mode='bypass', memory_domain='personal' where id=$1",
    )
    .bind(parent)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&f.pool)
        .await
        .unwrap();
    for account in [MAIN.1, PI.1] {
        for action in ["grant", "grant_delegate_auto"] {
            assert_eq!(
                paired::change(&owner, &paired::pair(&owner, account).await, action).await,
                204
            );
        }
    }
    paired::sample(f, MAIN.1, [7; 3], false).await;
    paired::sample(f, PI.1, [18; 3], false).await;
    (worker, owner, parent, execution)
}

fn routed_auto() -> Value {
    json!({"route":"shared","permission_mode":"bypass","queue":false,"brief":BRIEF,
           "go_intent":{"kind":"native_auto"}})
}

fn decision(response: pb::AgentCallResponse) -> Value {
    assert!(
        response.error_code.is_empty(),
        "{} {}",
        response.error_code,
        response.error_message
    );
    serde_json::from_str(&response.result_json).unwrap()
}

#[tokio::test]
async fn native_auto_spawn_routed_preview_is_advisory() {
    let pool = testkit::db().await;
    let (worker, _, _, execution) = routed_parent(pool).await;
    let f = &worker.f;
    let request =
        json!({"task_type":"shared","go_intent":{"kind":"native_auto"},"permission_mode":"bypass"});
    let choice =
        decision(agent_call(f, execution, Uuid::now_v7(), "routing.preview", &request).await);
    assert_eq!(choice["label"], MAIN.1);
    assert_eq!(choice["candidate_index"], 1);
    assert_eq!(choice["reason"], "highest_headroom");
    assert_eq!(counts(f).await.2, 0);
    paired::sample(f, PI.1, [1; 3], false).await;
    let actual = decision(agent(f, execution, Uuid::now_v7(), &routed_auto()).await);
    assert_eq!(actual["label"], PI.1);
    assert_eq!(actual["candidate_index"], 0);
}

#[tokio::test]
async fn native_auto_spawn_routed_pins_original_delegate_and_replay() {
    let pool = testkit::db().await;
    let (mut worker, owner, parent, execution) = routed_parent(pool).await;
    let f = &mut worker.f;
    let args = routed_auto();
    let call = Uuid::now_v7();
    let result = decision(agent(f, execution, call, &args).await);
    assert_eq!(result["label"], MAIN.1);
    assert_eq!(result["candidate_index"], 1);
    assert_eq!(result["harness"], "opencode");
    assert_eq!(result["reason"], "highest_headroom");
    let child: Uuid = serde_json::from_value(result["session_id"].clone()).unwrap();
    let end = marker(f, child);
    let [start]: [pb::Command; 1] = starts(drain_until_marker(&mut f.peer, end).await)
        .try_into()
        .unwrap();
    let Some(pb::command::Kind::GoNativeStart(body)) = &start.kind else {
        panic!("native Start required")
    };
    assert_eq!(body.binding.as_ref().unwrap().usage_source, MAIN.1);
    assert_eq!(body.start.as_ref().unwrap().effort, "low");
    let pinned: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations r join go_native_owner_approvals a
         on a.request_id=$3 where r.conversation_id=$1 and r.start_anchor
         and r.authority_actor='delegate' and r.authority_initiator=$2
         and r.authority_selection='auto' and r.authority_grant_id=a.delegation_grant_id
         and (r.provenance #>> '{auto_selection,grant}')::uuid=a.delegate_auto_grant_id
         and r.provenance #>> '{auto_selection,expected_minutes}'='35')",
    )
    .bind(child)
    .bind(parent)
    .bind(
        body.binding
            .as_ref()
            .unwrap()
            .approval_request_id
            .parse::<Uuid>()
            .unwrap(),
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(pinned);
    assert_eq!(counts(f).await, (2, 2, 1, 1, 1, 0, 0));
    paired::sample(f, PI.1, [1; 3], false).await;
    assert_eq!(
        decision(agent(f, execution, call, &args).await)["session_id"],
        result["session_id"]
    );
    let mut native = OwnerInput {
        worker,
        conversation: child,
        execution: start.execution_id.parse().unwrap(),
        start_operation: call,
        start,
    };
    native.establish().await;
    let input = native.deliver().await.command.unwrap();
    let Some(pb::command::Kind::GoNativeInput(body)) = &input.kind else {
        panic!("native Input required")
    };
    assert_eq!(body.binding.as_ref().unwrap().usage_source, MAIN.1);
    finish_input(&mut native, &input.command_id, 2, 3).await;
    let f = &native.worker.f;
    for label in [MAIN.1, PI.1] {
        assert_eq!(
            paired::change(
                &owner,
                &paired::pair(&owner, label).await,
                "revoke_delegate_auto"
            )
            .await,
            204
        );
    }
    assert_eq!(
        decision(agent(f, execution, call, &args).await)["label"],
        MAIN.1
    );
    let denied = agent(f, execution, Uuid::now_v7(), &args).await;
    assert!(
        denied
            .error_message
            .contains("native_auto_consent_required"),
        "{}",
        denied.error_message
    );
    assert_eq!(counts(f).await, (2, 2, 1, 2, 2, 1, 0));
    native.assert_no_input_frame().await;
}

#[tokio::test]
async fn native_auto_spawn_refuses_unsupported_options_before_creating_a_child() {
    let pool = testkit::db().await;
    let (worker, _, _, execution) = routed_parent(pool).await;
    let f = &worker.f;
    for (field, value) in [
        ("queue", json!(true)),
        ("nudge", json!(true)),
        ("isolated", json!(true)),
        ("watchdog_minutes", json!(10)),
        ("plan_task", json!(1)),
        ("preset", json!("custom")),
        ("go_intent", json!({"kind":"native_auto","account":MAIN.1})),
        ("go_intent", json!({"kind":"native_auto","account":null})),
    ] {
        let mut args = routed_auto();
        args[field] = value;
        let denied = agent(f, execution, Uuid::now_v7(), &args).await;
        assert_eq!(denied.error_code, "invalid_arguments", "{field}");
    }
    assert_eq!(counts(f).await, (1, 1, 0, 0, 0, 0, 0));
}

#[tokio::test]
async fn explicit_native_delegate_accepts_owner_followup_after_late_brief() {
    let (worker, _, parent, _, _) = setup(testkit::db().await, "opencode", MODEL, true).await;
    let call = Uuid::now_v7();
    let mut native = start_child(worker, parent, call).await;
    native.establish().await;
    let original = native.deliver().await.command.unwrap();
    let child = native.conversation;
    let f = &native.worker.f;

    // Истекает только срок наблюдения за уже выданным брифом. Разрешение
    // и исполнение не меняются, состояние удержания выставляет сам хаб.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    let command: Uuid = observe_backend(async || {
        sqlx::query_scalar(
            "select i.command_id from go_native_delegate_tasks t join inputs i on i.id=t.input_id
             join go_native_transfer_intents x on x.command_id=i.command_id
             where t.conversation_id=$1 and t.state='held' and i.state='dispatched'",
        )
        .bind(child)
        .fetch_optional(&f.pool)
        .await
        .unwrap()
    })
    .await
    .expect("issued brief held after observation expired");
    assert_eq!(command.to_string(), original.command_id);
    let args = args("opencode", MODEL);
    let replay = agent(f, parent, call, &args).await;
    let held: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(held["status"], "held");
    assert_eq!(held["session_id"], json!(child));
    let refused = submit_followup(&native, "while-held").await;
    assert_eq!(refused.status.as_u16(), 409);
    native.assert_no_input_frame().await;

    finish_input(&mut native, &original.command_id, 2, 3).await;
    let f = &native.worker.f;
    let settled: (String, String, i64, bool) = sqlx::query_as(
        "select i.state,a.state,a.completion_seq,n.finished_at is not null
           from inputs i join quota_turn_assignments a on a.turn_id=i.command_id
           join runs n on n.input_command_id=i.command_id
          where i.command_id=$1 and n.execution_id=$2 and a.billing='paid'",
    )
    .bind(command)
    .bind(native.execution)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(settled, ("accepted".into(), "completed".into(), 1, true));
    let replay = agent(f, parent, call, &args).await;
    let completed: Value = serde_json::from_str(&replay.result_json).unwrap();
    assert_eq!(completed["status"], "started");
    assert_eq!(completed["session_id"], json!(child));
    assert_eq!(native.counts().await, (2, 1, 1, 1, 2));
    native.assert_no_input_frame().await;

    let response = submit_followup(&native, "after-late-brief").await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    let submitted: Value = response.json();
    // Второе место в ленте уже занято служебной записью об удержании.
    assert_eq!(submitted["input_seq"], 3);
    let followup = native.deliver().await.command.unwrap();
    assert_eq!(followup.execution_id, original.execution_id);
    assert_eq!(
        followup.command_id,
        submitted["command_id"].as_str().unwrap()
    );
    assert_ne!(followup.command_id, original.command_id);
    finish_input(&mut native, &followup.command_id, 3, 6).await;
    assert_eq!(native.counts().await, (3, 2, 2, 2, 3));
    native.assert_no_input_frame().await;
}
