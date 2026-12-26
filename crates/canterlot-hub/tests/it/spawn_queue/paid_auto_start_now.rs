use super::*;
use canterlot_hub::{
    delivery::dispatch::{DispatchOutcome, GateInputs, dispatch_next_with_named_context},
    executions,
    go_accounts::{GoRouteQuery, PinnedAssessment, assess_pinned_go_in_tx},
    go_named::{AuthorizedGoChoice, GoPricing, NamedValidationContext},
    model::ExecutionState,
    outbox::{self, CommandRow, HandOff},
    session_tools::{
        go_selection::{AccountIntent, Actor, Refusal, ScoreFacts, SelectionBasis},
        origin::{Sender, spawn_origin, spawn_text},
    },
};

const TASK: &str = "paid_auto_queue";
const BRIEF: &str = "Run the synthetic paid Auto task.";
// M = 100 - 91, K = 5, один ранее назначенный платный ход.
const LOW_USAGE: u32 = 91;

struct Queued {
    f: Fx,
    connection: Uuid,
    restore: Uuid,
    id: Uuid,
    pin: Value,
    choice: AuthorizedGoChoice,
}

impl Queued {
    async fn new(pool: PgPool) -> Self {
        let (f, connection, restore) =
            named_go_fx(pool, staggered(), (100, 100, 100), (20, 20, 20)).await;
        let mut tx = f.pool.begin().await.unwrap();
        go_policy::save_turn_cost_in_tx(&mut tx, f.owner, 5, 0, Utc::now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        set_go_policy(
            &f,
            TASK,
            vec![
                go_candidate(
                    "opencode",
                    Some(GoIntentInput::explicit(GO_ACC_A)),
                    None,
                    &[],
                ),
                go_candidate("pi", Some(GoIntentInput::auto()), None, &[]),
            ],
        )
        .await;
        let mut responses = Vec::new();
        for brief in ["Occupy the stagger window.", BRIEF] {
            responses.push(
                session_tools::call(
                    &f.context,
                    &f.caller_with(Uuid::now_v7()),
                    "sessions.spawn",
                    json!({"route":{"task_type":TASK},"brief":brief}),
                )
                .await
                .unwrap(),
            );
        }
        let [first, queued] = responses.as_slice() else {
            unreachable!();
        };
        assert_eq!(first["status"], "started", "{first}");
        assert_eq!(first["go_account"], GO_ACC_B, "{first}");
        assert_eq!(queued["status"], "queued", "{queued}");
        assert_eq!(queued["reason"], "stagger", "{queued}");
        assert_eq!(queued["go_account"], GO_ACC_B, "{queued}");
        let id = serde_json::from_value(queued["queue_id"].clone()).unwrap();
        let pin = Self::read_pin(&f.pool, id).await;
        let choice: AuthorizedGoChoice = serde_json::from_value(pin["choice"].clone()).unwrap();
        assert_eq!(choice.pricing, GoPricing::Paid);
        assert_eq!(choice.account, GO_ACC_B);
        assert_eq!(choice.harness, "pi");
        assert_eq!(choice.model, GO_MODEL);
        assert_eq!(pin["intent"], json!({"kind":"auto"}));
        assert_eq!(pin["turn_cost"], 5);
        assert_eq!(
            serde_json::from_value::<SelectionBasis>(pin["basis"].clone()).unwrap(),
            SelectionBasis::AutoPaid(score(80.0, 70.0))
        );
        Self {
            f,
            connection,
            restore,
            id,
            pin,
            choice,
        }
    }

    async fn read_pin(pool: &PgPool, id: Uuid) -> Value {
        sqlx::query_scalar("select spec->'resolved_go' from spawn_queue where id=$1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn named_context(&self) -> NamedValidationContext {
        NamedValidationContext::with_authority(
            self.connection,
            self.restore,
            self.f.context.limits.stale_after,
            Arc::new(PolicyNamedAuthority::new(PriceBook::default())),
        )
    }

    async fn lower_forecast(&self) {
        let f = &self.f;
        publish_named_go_snapshot(
            &f.pool,
            f.owner,
            f.machine,
            self.connection,
            self.restore,
            GO_ACC_B,
            (LOW_USAGE, LOW_USAGE, LOW_USAGE),
        )
        .await;
        let assigned: i64 = sqlx::query_scalar(
            "select count(*) from quota_turn_assignments
              where owner_id=$1 and subscription='opencode' and account=$2
                and billing='paid' and state='assigned'",
        )
        .bind(f.owner)
        .bind(GO_ACC_B)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(assigned, 1);
        assert_eq!(Self::read_pin(&f.pool, self.id).await, self.pin);

        let query = GoRouteQuery {
            owner_id: f.owner,
            machine_id: f.machine,
            request: routing::RouteRequest {
                task_type: TASK.into(),
                level: None,
                parent_harness: "opencode".into(),
                parent_mode: "bypass".into(),
                explicit_mode: None,
                workdir: "/tmp/w".into(),
                remote: false,
            },
            intents: Vec::new(),
            actor: Actor::Delegate {
                can_request_approval: false,
            },
            now: Utc::now(),
            stale: f.context.routing_stale,
            force_busy: Vec::new(),
            schedule_rules: None,
        };
        let mut tx = f.pool.begin().await.unwrap();
        for manual in [false, true] {
            let preview = assess_pinned_go_in_tx(
                &mut tx,
                PinnedAssessment {
                    query: &query,
                    choice: &self.choice,
                    intent: &AccountIntent::Auto,
                    effort: self.pin["effort"].as_str().unwrap(),
                    approval: None,
                    bypass_soft_threshold: manual,
                    context: &self.named_context(),
                },
            )
            .await
            .unwrap();
            let account = preview
                .candidate("pi", GO_MODEL)
                .unwrap()
                .accounts
                .iter()
                .find(|a| a.account == GO_ACC_B)
                .unwrap();
            assert_eq!(preview.turn_cost, 5);
            assert_eq!(account.score, Some(score(9.0, -1.0)), "{account:?}");
            if manual {
                assert_eq!(account.refusal, None);
                assert_eq!(preview.selected_choice.as_ref(), Some(&self.choice));
                assert!(preview.decision.is_ok(), "{preview:?}");
            } else {
                assert_eq!(account.refusal, Some(Refusal::ScoreNotPositive));
                assert!(preview.decision.is_err(), "{preview:?}");
            }
        }
        tx.commit().await.unwrap();
    }

    async fn dequeue(&self) {
        let outcome = self
            .f
            .run_dequeue(self.id, Utc::now() + TimeDelta::seconds(30))
            .await;
        assert!(matches!(outcome, JobOutcome::Done(_)), "{outcome:?}");
    }

    async fn start_now(&self) -> (u16, Value) {
        post_start_now(&self.f, self.id).await
    }

    async fn counts(&self) -> (i64, i64, i64, i64, i64, i64) {
        named_work_counts(&self.f.pool, self.f.parent, self.f.owner).await
    }

    async fn assert_pin_unchanged(&self) {
        assert_eq!(Self::read_pin(&self.f.pool, self.id).await, self.pin);
    }

    async fn launch_rows(&self, child: Uuid) -> (Uuid, Uuid) {
        let f = &self.f;
        let (state, _, _, child_id, _) = queue_row(&f.pool, self.id).await;
        assert_eq!(state, "started");
        assert_eq!(child_id, Some(child));
        self.assert_pin_unchanged().await;
        assert_named_pair(&f.pool, child, "pi", GO_ACC_B).await;

        let sender = Sender {
            id: f.parent,
            title: "Родитель".into(),
            harness: "opencode".into(),
            model: GO_MODEL.into(),
        };
        let content = json!([{"type":"text","text":spawn_text(&sender, None, BRIEF)}]);
        let rows: Vec<(Uuid, Uuid, Value)> = sqlx::query_as(
            "select i.id, c.id, jsonb_build_object(
                'input_seq',i.input_seq,'revision',i.revision,'key',i.idempotency_key,
                'content',i.content,'origin',i.origin,'input_state',i.state,
                'owner_authored',i.owner_authored,'direct_owner_input',i.direct_owner_input,
                'kind',c.kind,'state',c.delivery_state,'attempt',c.dispatch_attempt,
                'payload',c.payload,'actor',p.actor,'policy_origin',p.origin,'intent',p.intent,
                'approval_id',p.approval_id,'auto_epoch',p.auto_epoch,'delegate_epoch',p.delegate_epoch,
                'assignment_state',a.state,'billing',a.billing)
             from inputs i join commands c on c.id=i.command_id and c.conversation_id=i.conversation_id
             join go_command_policies p on p.command_id=c.id and p.conversation_id=i.conversation_id
                                        and p.owner_id=i.owner_id
             join quota_turn_assignments a on a.turn_id=c.id and a.conversation_id=i.conversation_id
             where i.conversation_id=$1 and i.owner_id=$2",
        )
        .bind(child)
        .bind(f.owner)
        .fetch_all(&f.pool)
        .await
        .unwrap();
        let [(input, command, facts)] = rows.as_slice() else {
            panic!("expected exactly one initial named input: {rows:?}");
        };
        let expected = json!({
            "input_seq":1,"revision":1,"key":format!("spawnq:{}", self.id),
            "content":content,"origin":spawn_origin(&sender, 1),"input_state":"queued",
            "owner_authored":false,"direct_owner_input":false,
            "kind":"go_input","state":"held","attempt":0,
            "actor":"delegate","policy_origin":"new_chat","intent":"auto","approval_id":null,
            "auto_epoch":self.pin["permission_pin"]["auto_epoch"],
            "delegate_epoch":self.pin["permission_pin"]["delegate_epoch"],
            "assignment_state":"assigned","billing":"paid",
        });
        for (field, value) in expected.as_object().unwrap() {
            assert_eq!(&facts[field], value, "{field}");
        }
        let payload = &facts["payload"];
        assert_eq!(payload["input_id"], json!(input));
        assert_eq!(payload["conversation_id"], json!(child));
        assert_eq!(payload["content"], content);
        for (field, value) in self.choice.binding_json().as_object().unwrap() {
            assert_eq!(&payload["go_binding"][field], value, "binding {field}");
        }
        (*input, *command)
    }
}

async fn post_start_now(f: &Fx, queue_id: Uuid) -> (u16, Value) {
    let (mut deps, _dir) =
        testkit::test_app_deps(f.pool.clone(), testkit::test_http_config(), None).await;
    assert_eq!(deps.installation.owner_id, f.owner);
    deps.registry = f.context.registry.clone();
    let client = TestClient::in_process(http::router(http::AppState::new(deps))).as_owner();
    let response = client
        .send(
            Method::POST,
            &format!(
                "/api/v1/conversations/{}/spawn-queue/{queue_id}/start-now",
                f.parent
            ),
            Some("paid-auto-start-now"),
            None,
        )
        .await;
    (response.status.as_u16(), response.json())
}

fn score(margin: f64, score: f64) -> ScoreFacts {
    ScoreFacts {
        margin,
        k: 5,
        active_paid: 1,
        awaiting_reflection_paid: 0,
        historical_paid: 0,
        unobserved: 1,
        score,
    }
}

#[tokio::test]
async fn nonpositive_pinned_paid_auto_cannot_dequeue() {
    let q = Queued::new(testkit::db().await).await;
    q.lower_forecast().await;
    let before = q.counts().await;
    q.dequeue().await;
    assert_eq!(queue_row(&q.f.pool, q.id).await.3, None);
    assert_eq!(q.counts().await, before);
    q.assert_pin_unchanged().await;
}

#[tokio::test]
async fn positive_pinned_paid_auto_dequeues_with_delegate_policy() {
    let q = Queued::new(testkit::db().await).await;
    q.dequeue().await;
    let child = queue_row(&q.f.pool, q.id).await.3.expect("automatic child");
    q.launch_rows(child).await;
}

#[tokio::test]
async fn revoked_pinned_paid_auto_refuses_http_start_now() {
    let q = Queued::new(testkit::db().await).await;
    q.lower_forecast().await;
    set_go_permissions(&q.f.pool, q.f.owner, GO_ACC_B, false, false).await;
    let before = q.counts().await;
    let (status, body) = q.start_now().await;
    assert_eq!(status, 409, "{body}");
    assert_structured_refusal(&body, "no_executor_available", "failed");
    assert_eq!(
        body["error"]["details"]["spawn_refusal"]["message"],
        "go permission was revoked"
    );
    assert_eq!(queue_row(&q.f.pool, q.id).await.3, None);
    assert_eq!(q.counts().await, before);
    q.assert_pin_unchanged().await;
}

#[tokio::test]
async fn nonpositive_pinned_paid_auto_http_start_now_dispatches_and_reclaims() {
    let q = Queued::new(testkit::db().await).await;
    q.lower_forecast().await;
    let (status, body) = q.start_now().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "started", "{body}");
    assert_eq!(body["go_account"], GO_ACC_B);
    let child = serde_json::from_value(body["session_id"].clone()).unwrap();
    let (input, command) = q.launch_rows(child).await;
    check_manual_delivery(&q, child, input, command).await;
}

async fn check_manual_delivery(q: &Queued, child: Uuid, input: Uuid, command: Uuid) {
    let pool = &q.f.pool;
    let (execution, generation): (Uuid, i64) = sqlx::query_as(
        "select execution_id,execution_generation from go_execution_bindings where conversation_id=$1",
    )
    .bind(child)
    .fetch_one(pool)
    .await
    .unwrap();
    // Воркер синтетический. Ввод выдаётся только после перехода исполнения в running.
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=now(),
                result='{\"started\":true}' where execution_id=$1 and kind='go_start'",
    )
    .bind(execution)
    .execute(pool)
    .await
    .unwrap();

    let capabilities = q.f.context.registry.capabilities(q.f.machine);
    let outcome = dispatch_next_with_named_context(
        pool,
        child,
        GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: capabilities.clone(),
        },
        Some(q.named_context()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched {
            input_id, command_id, attempt: 1, execution_id, generation: dispatched_generation, machine_id
        } if (input_id, command_id, execution_id, dispatched_generation, machine_id)
            == (input, command, execution, generation, q.f.machine)),
        "{outcome:?}"
    );
    let row: CommandRow = sqlx::query_as(
        "select id,machine_id,conversation_id,execution_id,execution_generation,
                kind,payload,dispatch_attempt from commands where id=$1",
    )
    .bind(command)
    .fetch_one(pool)
    .await
    .unwrap();
    // Ручное решение не отменяет исчерпание, пришедшее до захвата.
    for usage in [
        (100, LOW_USAGE, LOW_USAGE),
        (LOW_USAGE, LOW_USAGE, LOW_USAGE),
    ] {
        publish_named_go_snapshot(
            pool,
            q.f.owner,
            q.f.machine,
            q.connection,
            q.restore,
            GO_ACC_B,
            usage,
        )
        .await;
        if usage.0 == 100 {
            assert!(
                outbox::claim_for_send_for_named_context(
                    pool,
                    &row,
                    &capabilities,
                    q.named_context()
                )
                .await
                .unwrap()
                .is_none()
            );
        }
    }
    let claim =
        outbox::claim_for_send_for_named_context(pool, &row, &capabilities, q.named_context())
            .await
            .unwrap()
            .expect("first claim for the manual launch");
    assert!(claim.newly_claimed);
    assert_eq!(claim.row.id, command);
    assert_eq!(claim.row.dispatch_attempt, 1);
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    drop(receiver);
    let wire = outbox::to_proto_for_session(&claim.row, &q.f.context.registry).unwrap();
    assert_eq!(
        outbox::hand_off(pool, &claim.row, wire, &sender, claim.newly_claimed).await,
        HandOff::Closed
    );
    let proof: (bool, i32, String) = sqlx::query_as(
        "select dispatch_claimed_at is null, proven_unsent_through, delivery_state
           from commands where id=$1",
    )
    .bind(command)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(proof, (true, 1, "pending".into()));
    let retry =
        outbox::claim_for_send_for_named_context(pool, &row, &capabilities, q.named_context())
            .await
            .unwrap()
            .expect("same command and attempt after the closed channel");
    assert!(retry.newly_claimed);
    assert_eq!(retry.row.id, command);
    assert_eq!(retry.row.dispatch_attempt, 1);
    assert_eq!(retry.row.execution_id, Some(execution));
    assert_eq!(retry.row.execution_generation, Some(generation));
    assert_eq!(retry.row.payload, claim.row.payload);
}

async fn set_pi_parallel_cap(f: &Fx, cap: i64) {
    let mut tx = f.pool.begin().await.unwrap();
    let (mut policy, revision) = routing::load_policy(&mut tx, f.owner).await.unwrap();
    policy.max_parallel.insert(format!("pi/{GO_MODEL}"), cap);
    routing::save_policy(&mut tx, f.owner, Some(&policy), Some(revision))
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

struct Unpinned {
    f: Fx,
    id: Uuid,
    connection: Uuid,
    restore: Uuid,
}

impl Unpinned {
    async fn enqueue() -> Self {
        let (f, connection, restore) = named_go_fx(
            testkit::db().await,
            no_stagger(),
            (100, 100, 100),
            (20, 20, 20),
        )
        .await;
        set_go_policy(
            &f,
            TASK,
            vec![go_candidate("pi", Some(GoIntentInput::auto()), None, &[])],
        )
        .await;
        set_pi_parallel_cap(&f, 1).await;
        let first = f
            .call(
                "sessions.spawn",
                json!({"route":{"task_type":TASK},"brief":"Fill the Pi parallel slot."}),
            )
            .await
            .unwrap();
        assert_eq!(first["status"], "started", "{first}");
        assert_eq!(first["go_account"], GO_ACC_B, "{first}");
        let queued = f
            .call(
                "sessions.spawn",
                json!({"route":{"task_type":TASK},"brief":BRIEF}),
            )
            .await
            .unwrap();
        assert_eq!(queued["status"], "queued", "{queued}");
        assert_eq!(queued["reason"], "concurrency", "{queued}");
        let id = serde_json::from_value(queued["queue_id"].clone()).unwrap();
        let pin: Option<Value> =
            sqlx::query_scalar("select spec->'resolved_go' from spawn_queue where id=$1")
                .bind(id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert!(pin.is_none_or(|v| v.is_null()), "{queued}");
        set_pi_parallel_cap(&f, 2).await;
        Self {
            f,
            id,
            connection,
            restore,
        }
    }

    async fn publish_usage(&self, usage: (u32, u32, u32)) {
        publish_named_go_snapshot(
            &self.f.pool,
            self.f.owner,
            self.f.machine,
            self.connection,
            self.restore,
            GO_ACC_B,
            usage,
        )
        .await;
    }

    async fn preview(&self, manual: bool) -> canterlot_hub::go_accounts::GoRoutePreview {
        let f = &self.f;
        let context = NamedValidationContext::with_authority(
            self.connection,
            self.restore,
            f.context.limits.stale_after,
            Arc::new(PolicyNamedAuthority::new(PriceBook::default())),
        );
        let mut tx = f.pool.begin().await.unwrap();
        let result = canterlot_hub::go_accounts::preview_go_route_with_bypass_in_tx(
            &mut tx,
            &GoRouteQuery {
                owner_id: f.owner,
                machine_id: f.machine,
                request: routing::RouteRequest {
                    task_type: TASK.into(),
                    level: None,
                    parent_harness: "opencode".into(),
                    parent_mode: "bypass".into(),
                    explicit_mode: None,
                    workdir: "/tmp/w".into(),
                    remote: false,
                },
                intents: vec![AccountIntent::Auto],
                actor: Actor::Delegate {
                    can_request_approval: true,
                },
                now: Utc::now(),
                stale: f.context.routing_stale,
                force_busy: Vec::new(),
                schedule_rules: None,
            },
            &context,
            manual,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        result
    }
}

#[tokio::test]
async fn positive_unpinned_paid_auto_http_start_now_launches_after_parallel_cap_clears() {
    let q = Unpinned::enqueue().await;
    let preview = q.preview(false).await;
    assert_eq!(preview.chosen_account(), Some(GO_ACC_B), "{preview:?}");
    assert_eq!(
        preview.selected_basis,
        Some(SelectionBasis::AutoPaid(score(80.0, 70.0)))
    );
    let (status, body) = post_start_now(&q.f, q.id).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "started", "{body}");
    assert_eq!(body["go_account"], GO_ACC_B);
    let child = serde_json::from_value(body["session_id"].clone()).unwrap();
    assert_eq!(queue_row(&q.f.pool, q.id).await.3, Some(child));
    assert_named_pair(&q.f.pool, child, "pi", GO_ACC_B).await;
}

#[tokio::test]
async fn nonpositive_unpinned_paid_auto_http_start_now_places_exactly_once() {
    let q = Unpinned::enqueue().await;
    let f = &q.f;
    let positive = q.preview(false).await;
    let choice = positive
        .selected_choice
        .expect("executor after the cap clears");
    assert_eq!(choice.account, GO_ACC_B);
    assert_eq!(choice.pricing, GoPricing::Paid);
    assert_eq!(
        positive.selected_basis,
        Some(SelectionBasis::AutoPaid(score(80.0, 70.0)))
    );
    q.publish_usage((LOW_USAGE, LOW_USAGE, LOW_USAGE)).await;
    let ordinary = q.preview(false).await;
    let trace = ordinary
        .candidate("pi", GO_MODEL)
        .unwrap()
        .accounts
        .iter()
        .find(|a| a.account == GO_ACC_B)
        .unwrap();
    assert_eq!(trace.refusal, Some(Refusal::ScoreNotPositive));
    assert_eq!(trace.score, Some(score(9.0, -1.0)));
    let manual = q.preview(true).await;
    assert_eq!(manual.selected_choice.as_ref(), Some(&choice), "{manual:?}");
    let basis = SelectionBasis::AutoPaid(score(9.0, -1.0));
    assert_eq!(manual.selected_basis, Some(basis.clone()));

    let before = named_work_counts(&f.pool, f.parent, f.owner).await;
    let (status, body) = post_start_now(f, q.id).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "started", "{body}");
    assert_eq!(body["go_account"], GO_ACC_B);
    let child = serde_json::from_value(body["session_id"].clone()).unwrap();
    let pin = Queued::read_pin(&f.pool, q.id).await;
    assert_eq!(pin["choice"], serde_json::to_value(&choice).unwrap());
    assert_eq!(pin["basis"], serde_json::to_value(basis).unwrap());
    assert_eq!(pin["bypass_soft_threshold"], false);
    let (children, requests, queue, inputs, commands, assignments) = before;
    let after = named_work_counts(&f.pool, f.parent, f.owner).await;
    assert_eq!(
        after,
        (
            children + 1,
            requests,
            queue,
            inputs + 1,
            commands + 2,
            assignments + 1
        )
    );
    let (repeat_status, repeat_body) = post_start_now(f, q.id).await;
    assert_eq!(repeat_status, 200, "{repeat_body}");
    assert_eq!(repeat_body["session_id"], json!(child));
    assert_eq!(named_work_counts(&f.pool, f.parent, f.owner).await, after);
    let queued = Queued {
        f: q.f,
        connection: q.connection,
        restore: q.restore,
        id: q.id,
        pin,
        choice,
    };
    let (input, command) = queued.launch_rows(child).await;
    check_manual_delivery(&queued, child, input, command).await;
}

#[tokio::test]
async fn nonpositive_unpinned_paid_auto_cannot_dequeue() {
    let q = Unpinned::enqueue().await;
    q.publish_usage((LOW_USAGE, LOW_USAGE, LOW_USAGE)).await;
    let preview = q.preview(false).await;
    let account = preview
        .candidate("pi", GO_MODEL)
        .unwrap()
        .accounts
        .iter()
        .find(|a| a.account == GO_ACC_B)
        .unwrap();
    assert_eq!(account.refusal, Some(Refusal::ScoreNotPositive));
    assert_eq!(account.score, Some(score(9.0, -1.0)));
    let before = named_work_counts(&q.f.pool, q.f.parent, q.f.owner).await;
    make_due(&q.f.pool, q.id).await;
    let due = queue_row(&q.f.pool, q.id).await.4;
    let outcome = q.f.run_dequeue(q.id, Utc::now()).await;
    assert!(
        matches!(outcome, JobOutcome::Done(ref result) if result["started"] == false),
        "{outcome:?}"
    );
    let (state, _, _, child, not_before) = queue_row(&q.f.pool, q.id).await;
    assert!(state == "failed" || (state == "queued" && not_before > due));
    assert_eq!(child, None);
    assert_eq!(
        named_work_counts(&q.f.pool, q.f.parent, q.f.owner).await,
        before
    );
}

#[tokio::test]
async fn exhausted_unpinned_paid_auto_refuses_http_start_now() {
    let q = Unpinned::enqueue().await;
    q.publish_usage((100, LOW_USAGE, LOW_USAGE)).await;
    let mut tx = q.f.pool.begin().await.unwrap();
    let snapshot = go_usage::load_latest_snapshot_in_tx(&mut tx, q.f.owner, GO_ACC_B)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(snapshot.rolling.percent, 100);
    let preview = q.preview(true).await;
    let account = preview
        .candidate("pi", GO_MODEL)
        .unwrap()
        .accounts
        .iter()
        .find(|a| a.account == GO_ACC_B)
        .unwrap();
    assert!(
        matches!(account.refusal, Some(Refusal::StaleWindow(_))),
        "{account:?}"
    );
    let before = named_work_counts(&q.f.pool, q.f.parent, q.f.owner).await;
    let (status, body) = post_start_now(&q.f, q.id).await;
    assert_eq!(status, 409, "{body}");
    assert_structured_refusal(&body, "no_executor_available", "failed");
    assert_eq!(queue_row(&q.f.pool, q.id).await.3, None);
    assert_eq!(
        named_work_counts(&q.f.pool, q.f.parent, q.f.owner).await,
        before
    );
}

#[tokio::test]
async fn edited_manual_and_automatic_children_have_no_forecast_exception() {
    for manual in [true, false] {
        let q = Queued::new(testkit::db().await).await;
        if manual {
            q.lower_forecast().await;
            assert_eq!(q.start_now().await.0, 200);
        } else {
            q.dequeue().await;
        }
        let child = queue_row(&q.f.pool, q.id).await.3.unwrap();
        let (input, _) = q.launch_rows(child).await;
        if manual {
            use canterlot_hub::delivery::control::{EditInput, request_edit_input};
            request_edit_input(
                &q.f.pool,
                EditInput {
                    owner_id: q.f.owner,
                    conversation_id: child,
                    input_id: input,
                    text: "Edited task".into(),
                    attachment_ids: vec![],
                    expected_revision: 1,
                    idempotency_key: "edit-auto".into(),
                    correlation_id: Uuid::now_v7(),
                },
            )
            .await
            .unwrap();
        } else {
            publish_named_go_snapshot(
                &q.f.pool,
                q.f.owner,
                q.f.machine,
                q.connection,
                q.restore,
                GO_ACC_B,
                (LOW_USAGE, LOW_USAGE, LOW_USAGE),
            )
            .await;
        }
        let execution: Uuid = sqlx::query_scalar(
            "select execution_id from go_execution_bindings where conversation_id=$1",
        )
        .bind(child)
        .fetch_one(&q.f.pool)
        .await
        .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&q.f.pool, execution, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        let result = dispatch_next_with_named_context(
            &q.f.pool,
            child,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: q.f.context.registry.capabilities(q.f.machine),
            },
            Some(q.named_context()),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            DispatchOutcome::Blocked(vec![
                canterlot_hub::delivery::dispatch::BlockReason::NamedBinding("score_not_positive")
            ])
        );
    }
}
