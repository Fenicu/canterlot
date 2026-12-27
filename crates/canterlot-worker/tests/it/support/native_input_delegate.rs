//! Профиль и разрешение выбирает владелец. Родитель знает только публичное имя
//! подписки, а идентификаторы дочернего запуска и ввода назначает хаб.
use super::*;
use canterlot_hub::{
    session_tools::origin,
    testkit::{Method, TestClient},
};
use canterlot_proto::worker::v1::{
    AgentCallRequest, AgentCallResponse, worker_data_client::WorkerDataClient,
};
use serde_json::{Value, json};
use tonic::{
    Request,
    metadata::AsciiMetadataValue,
    transport::{Certificate, Channel, ClientTlsConfig, Endpoint},
};

async fn inventory(owner: &TestClient) -> Value {
    let response = owner
        .send(Method::GET, "/api/v1/go-accounts", None, None)
        .await;
    assert_eq!(response.status.as_u16(), 200);
    response.json()
}

fn pair(view: &Value, pin: &GoNativeExecutionBinding) -> Value {
    let row = view["native_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["profile"] == pin.profile_name)
        .expect("prepared profile");
    assert_eq!(row["harness"], pin.harness);
    assert_eq!(row["usage_source"], pin.usage_source);
    assert_eq!(row["machine_name"], "fixture");
    row.clone()
}

async fn decide(owner: &TestClient, pin: &GoNativeExecutionBinding, action: &str) -> Value {
    let before = pair(&inventory(owner).await, pin);
    let revision = if action == "revoke" {
        "revision"
    } else {
        "live_revision"
    };
    let body =
        json!({"action":action,"revision":before[revision].as_str().expect("pair revision")});
    let response = owner
        .send(
            Method::PUT,
            "/api/v1/go-accounts/native-pair",
            Some(action),
            Some(body),
        )
        .await;
    assert_eq!(response.status.as_u16(), 204, "{action}");
    let after = inventory(owner).await;
    let row = pair(&after, pin);
    assert_eq!(row["approved"], true);
    assert_eq!(row["delegates_allowed"], action == "grant");
    after
}

pub(in crate::native_input) async fn confirm(
    hub: &TestHub,
    pool: &PgPool,
    pin: &GoNativeExecutionBinding,
) -> Uuid {
    let owner = http::owner_client(hub);
    let view = inventory(&owner).await;
    assert_eq!(pair(&view, pin)["approved"], false);
    let confirmed = decide(&owner, pin, "confirm").await;
    assert_eq!(pair(&confirmed, pin)["delegation_revision"], 0);
    sqlx::query_scalar(
        "select request_id from go_native_owner_approvals
        where owner_id=$1 and profile_name=$2 and state='active' and delegation_grant_id is null",
    )
    .bind(hub.installation.owner_id)
    .bind(&pin.profile_name)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub(in crate::native_input) struct Spawn {
    client: WorkerDataClient<Channel>,
    auth: AsciiMetadataValue,
    sender: origin::Sender,
    execution: Uuid,
    args: Value,
    receipt: AgentCallResponse,
}

impl Spawn {
    async fn call(&self, call: Uuid) -> AgentCallResponse {
        let mut request = Request::new(AgentCallRequest {
            call_id: call.to_string(),
            execution_id: self.execution.to_string(),
            generation: 1,
            tool: "sessions.spawn".into(),
            arguments_json: self.args.to_string(),
        });
        request
            .metadata_mut()
            .insert("authorization", self.auth.clone());
        timeout(WAIT, self.client.clone().agent_call(request))
            .await
            .unwrap()
            .unwrap()
            .into_inner()
    }
}

async fn parent(
    pool: &PgPool,
    request: &testkit::NativeStartRequest<'_>,
) -> (origin::Sender, Uuid) {
    let sender = origin::Sender {
        id: Uuid::now_v7(),
        title: "Synthetic parent".into(),
        harness: request.harness.into(),
        model: "synthetic-parent".into(),
    };
    let execution = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("insert into conversations(id,owner_id,machine_id,title,harness,model,workdir,permission_mode,memory_domain)
         values($1,$2,$3,$4,$5,$6,$7,'bypass','personal')")
        .bind(sender.id).bind(request.scope.owner).bind(request.scope.machine).bind(&sender.title)
        .bind(&sender.harness).bind(&sender.model).bind(request.workdir)
        .execute(&mut *tx).await.unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(sender.id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution)
    .bind(sender.id)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (sender, execution)
}

pub(in crate::native_input) async fn spawn(
    hub: &TestHub,
    pool: &PgPool,
    token: &str,
    request: &testkit::NativeStartRequest<'_>,
    binding: &GoNativeExecutionBinding,
) -> (Uuid, Uuid, Uuid, Spawn) {
    let owner = http::owner_client(hub);
    let entries = json!([{"harness": request.harness, "model": request.model}]);
    let response = owner
        .send(
            Method::PUT,
            "/api/v1/spawn-whitelist",
            Some("whitelist"),
            Some(json!({"entries": entries})),
        )
        .await;
    assert_eq!(response.status.as_u16(), 200);
    let saved: Value = response.json();
    assert_eq!(saved["entries"], entries);

    let (sender, execution) = parent(pool, request).await;
    let channel = Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut auth: AsciiMetadataValue = format!("Bearer {token}").parse().unwrap();
    auth.set_sensitive(true);
    let mut agent = Spawn {
        client: WorkerDataClient::new(channel),
        auth,
        sender,
        execution,
        args: json!({
            "harness": request.harness, "model":request.model, "effort":request.effort,
            "permission_mode":request.permission_mode, "brief": NATIVE_INPUT_PROMPT,
            "go_intent":{"kind":"explicit","account":binding.usage_source},
            "queue":false, "subscribe":false,
        }),
        receipt: AgentCallResponse::default(),
    };

    // Подтверждение и обычный белый список ещё не дают права на делегирование.
    assert_eq!(
        agent.call(Uuid::now_v7()).await.error_code,
        "no_executor_available"
    );
    let granted = decide(&owner, binding, "grant").await;
    assert_eq!(pair(&granted, binding)["delegation_revision"], 1);
    let choice = granted["native_choices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["machine_id"] == binding.target_machine_id
                && row["label"] == binding.usage_source
                && row["harness"] == request.harness
                && row["model"] == request.model
                && row["effort"] == request.effort
        })
        .expect("explicit native choice");
    assert_eq!(
        choice["status"],
        if binding.pricing == GoPricing::Paid as i32 {
            "measured"
        } else {
            "known_free"
        }
    );
    let call = request.operation_id;
    agent.receipt = agent.call(call).await;
    assert!(
        agent.receipt.error_code.is_empty(),
        "native spawn: {} ({})",
        agent.receipt.error_code,
        agent.receipt.error_message
    );
    assert_eq!(agent.call(call).await, agent.receipt);
    let answer: Value = serde_json::from_str(&agent.receipt.result_json).unwrap();
    assert_eq!(answer["status"], "pending_start");
    assert!(!agent.receipt.result_json.contains(NATIVE_INPUT_PROMPT));
    assert_eq!(answer["model"], request.model);
    assert_eq!(answer["permission_mode"], request.permission_mode);
    assert_eq!(answer["subscribed"], false);
    assert_eq!(answer["go_account"], binding.usage_source);
    assert_eq!(answer["go_confirmed"], true);
    let child: Uuid = serde_json::from_value(answer["session_id"].clone()).unwrap();
    let (execution, command, intent): (Uuid, Uuid, Value) = sqlx::query_as(
        "select e.id,cmd.id,c.spawn_caller_go_intent from conversations c
         join executions e on e.conversation_id=c.id join commands cmd on cmd.execution_id=e.id
         where c.id=$1 and c.parent_conversation_id=$2 and c.machine_id=$3 and c.spawn_depth=1",
    )
    .bind(child)
    .bind(agent.sender.id)
    .bind(request.scope.machine)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(intent, agent.args["go_intent"]);
    let staged: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_delegate_tasks
          where conversation_id=$1 and start_command_id=$2 and brief=$3
            and state='pending' and input_id is null)",
    )
    .bind(child)
    .bind(command)
    .bind(NATIVE_INPUT_PROMPT)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(staged, "the only durable task is tied to the pending Start");
    let counts = conversation_counts(pool, child).await;
    assert_eq!(
        (counts.commands, counts.reservations, counts.start_intents),
        (1, 1, 1)
    );
    assert_eq!(
        (counts.inputs, counts.intents, counts.assignments),
        (0, 0, 0)
    );
    (child, execution, command, agent)
}

async fn assert_settlement(est: &Established<'_>, agent: &Spawn, draft: &InputDraft) {
    let input = input_row(&est.pool, draft.input).await;
    assert_eq!(input.input_seq, 1);
    assert!(!input.owner_authored && !input.direct_owner_input);
    assert_eq!(input.origin, Some(origin::spawn_origin(&agent.sender, 1)));
    assert_eq!(
        stored_native_command(&est.pool, draft.command).await,
        draft.expected_command(est.conversation, est.execution, &est.binding)
    );
    let moved: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_delegate_tasks
          where conversation_id=$1 and start_command_id=$2 and input_id=$3
            and state='input' and brief is null)",
    )
    .bind(est.conversation)
    .bind(est.start.command_id.parse::<Uuid>().unwrap())
    .bind(draft.input)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert!(moved, "the task was moved to the one settled Input");
    let granted: i64 = sqlx::query_scalar(
        "select count(*) from go_native_reservations r
         join go_native_owner_approvals a on a.delegation_grant_id=r.authority_grant_id
         join go_native_transfer_intents i on i.command_id=r.command_id
         where r.conversation_id=$1 and r.authority_actor='delegate' and r.authority_initiator=$2
           and a.request_id=$3 and i.connection_id=$4 and r.authority_selection='explicit'",
    )
    .bind(est.conversation)
    .bind(agent.sender.id)
    .bind(est.binding.approval_request_id.parse::<Uuid>().unwrap())
    .bind(est.connection)
    .fetch_one(&est.pool)
    .await
    .unwrap();
    assert_eq!(granted, 2, "same grant and Control for Start and Input");
    let paid = est.binding.pricing == GoPricing::Paid as i32;
    let charge = assignment_row(&est.pool, draft.command).await;
    assert_eq!(charge.account, est.binding.usage_source);
    assert_eq!(charge.harness, est.binding.harness);
    assert_eq!(charge.billing, if paid { "paid" } else { "free" });
    assert_eq!(charge.state, "completed");
    assert_eq!(charge.completion_seq, paid.then_some(1));
    if paid {
        assert_eq!(charge.completion_machine_id, Some(est.machine_id));
        assert_eq!(
            charge.completion_profile_id,
            Some(est.binding.source_profile_id.parse().unwrap())
        );
        assert_eq!(
            charge.completion_binding_revision,
            Some(est.binding.source_binding_revision.parse().unwrap())
        );
        reflect_paid(est).await;
    } else {
        let polled: bool = sqlx::query_scalar(
            "select exists(select 1 from go_usage_poll_state where owner_id=$1 and latest_attempt>0)")
            .bind(est.owner).fetch_one(&est.pool).await.unwrap();
        assert!(!polled);
        assert_eq!(
            workload(&est.pool, est.owner, &est.binding)
                .await
                .unobserved_paid(),
            0
        );
    }
}

pub(super) async fn settle(mut est: Established<'_>) {
    let agent = est.delegate.take().unwrap();
    let text = origin::spawn_text(&agent.sender, None, NATIVE_INPUT_PROMPT);
    let (input, command): (Uuid, Uuid) =
        sqlx::query_as("select id,command_id from inputs where conversation_id=$1")
            .bind(est.conversation)
            .fetch_one(&est.pool)
            .await
            .unwrap();
    let draft = InputDraft {
        input,
        command,
        ..InputDraft::new(&text)
    };
    let records = wait_input_completed(&est, &draft, None).await;
    assert_eq!(
        records.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        ["transmission", "accepted", "finished"]
    );
    assert_eq!(input_record_counts(&est.hub, &command.to_string()), (1, 1));
    assert_eq!((est.prompts)(), std::slice::from_ref(&text));
    let settled = agent.call(est.start_operation).await;
    assert!(settled.error_code.is_empty() && settled.error_message.is_empty());
    assert!(!settled.result_json.contains(NATIVE_INPUT_PROMPT));
    let answer: Value = serde_json::from_str(&settled.result_json).unwrap();
    let mut expected: Value = serde_json::from_str(&agent.receipt.result_json).unwrap();
    expected["status"] = json!("started");
    expected["hint"] = json!("The child accepted its initial task.");
    assert_eq!(answer, expected);
    assert_settlement(&est, &agent, &draft).await;

    let owner = http::owner_client(&est.hub);
    let revoked = decide(&owner, &est.binding, "revoke").await;
    assert_eq!(pair(&revoked, &est.binding)["delegation_revision"], 2);
    assert_eq!(
        agent.call(Uuid::now_v7()).await.error_code,
        "no_executor_available"
    );
    assert_eq!(agent.call(est.start_operation).await, settled);
    heartbeat(&est, est.connection).await;
    assert_eq!(est.session.data_attaches(), 1);
    assert_eq!(est.hub.faults.hellos().len(), 1);
    assert_eq!(*est.state.borrow(), SessionState::Live);
    let children: Vec<Uuid> =
        sqlx::query_scalar("select id from conversations where parent_conversation_id=$1")
            .bind(agent.sender.id)
            .fetch_all(&est.pool)
            .await
            .unwrap();
    assert_eq!(children, [est.conversation]);
    let counts = conversation_counts(&est.pool, est.conversation).await;
    assert_eq!(
        (
            counts.commands,
            counts.reservations,
            counts.inputs,
            counts.assignments,
            counts.start_intents,
            counts.intents
        ),
        (2, 2, 1, 1, 1, 1)
    );
    assert_eq!(
        runs_for_conversation(&est.pool, est.conversation)
            .await
            .len(),
        1
    );
    stop_execution(&est).await;
    heartbeat(&est, est.connection).await;
    stop_worker(est.shutdown, est.task).await;
    drop(agent);
    est.hub.shutdown.send(()).unwrap();
    timeout(WAIT, est.hub.join).await.unwrap().unwrap().unwrap();
    assert!(est.guard.members().is_empty());
    assert_eq!((est.launches)(), 1);
    assert_eq!((est.prompts)(), [text]);
    let store = WorkerStore::open(&est.config.data_dir).unwrap();
    assert_eq!(
        store.ownership().get(est.execution).unwrap().phase,
        OwnershipPhase::Released as i32
    );
    let receipt = store.command_state(&command.to_string()).unwrap().unwrap();
    assert_eq!(receipt.class, ReceiptClass::Stored);
    assert!(receipt.transmitted);
}
