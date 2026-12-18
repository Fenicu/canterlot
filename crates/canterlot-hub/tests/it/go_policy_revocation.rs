//! Регрессии §5: повторное включение Авто или делегатов не оживляет старые
//! неисполненные автоматические назначения, карточки и очередь запусков.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use canterlot_hub::{
    activity::Thresholds,
    config::{HubTimers, LimitsConfig, SessionToolsConfig},
    delivery::{
        ContentBlock, SubmitInput,
        control::SendNowOutcome,
        dispatch::{BlockReason, DispatchOutcome, GateInputs, dispatch_next_with_named_context},
        receipts::{InputReceipt, apply_input_receipt},
    },
    executions,
    go_accounts::{self, GoRouteQuery, InitialGoInput, PlaceGoChatRequest},
    go_declarations::{self, DeclarationOutcome},
    go_named::{AuthorizedGoChoice, GoPricing, NamedValidationContext},
    go_owner::{self, OwnerCallContext},
    go_policy::{
        self, ExplicitApprovalRequest, ExplicitApprovalUse, NamedPolicyOrigin, PolicyNamedAuthority,
    },
    go_usage::{
        self, AuthenticatedConnection, PollReplyTrust, PollSource, PollStart, PollStartRequest,
        RecordedPollReply,
    },
    model::ExecutionState,
    outbox,
    pricing::PriceBook,
    requests::{self, DecisionResult},
    scheduler::{ClaimedJob, JobKind},
    session::Registry,
    session_tools::{
        self, Caller, ToolContext,
        go_selection::{AccountIntent, Actor},
        jobs,
        routing::{self, Candidate, Policy, ProviderThresholds, TaskType, UnknownLimits},
        settle::SettleConfig,
        spawn_queue,
    },
    testkit::{self, FakeSession},
};
use canterlot_proto::{
    go_declarations::SCHEMA_VERSION,
    requests::{DecisionPayload, PermissionBehavior},
    worker::v1::{
        GoCatalogState, GoDeclarations, GoLaunchDeclaration, GoLaunchModel, GoSourceDeclaration,
        GoSourceState, GoUsagePollResult, GoUsagePollSuccess, GoUsagePollWindow,
        GoUsageWindowStatus,
    },
};
use chrono::{DateTime, Duration as TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const ACC_A: &str = "go-a";
const ACC_B: &str = "go-b";
const MODEL: &str = "opencode-go/review-paid";
const TASK: &str = "go_review_task";
const RESTORE: Uuid = Uuid::from_u128(0x4840_0000_0000_7000_8000_0000_0000_0002);
const STALE: Duration = Duration::from_secs(300);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn profile_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4840_0000_0000_7000_8000_0000_0000_1011),
        ACC_B => Uuid::from_u128(0x4840_0000_0000_7000_8000_0000_0000_1012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn revision_for(account: &str) -> Uuid {
    match account {
        ACC_A => Uuid::from_u128(0x4840_0000_0000_7000_8000_0000_0000_2011),
        ACC_B => Uuid::from_u128(0x4840_0000_0000_7000_8000_0000_0000_2012),
        other => panic!("unknown synthetic account {other}"),
    }
}

fn price_book() -> PriceBook {
    PriceBook::with_overrides(&BTreeMap::new())
}

struct Fx {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    parent: Uuid,
    parent_execution: Uuid,
    registry: Registry,
    connection: Uuid,
    validation: NamedValidationContext,
    context: ToolContext,
    _session: FakeSession,
}

impl Fx {
    async fn new(pool: PgPool) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let seed = testkit::seed(&pool).await;
        let owner = seed.owner_id;
        let machine = seed.machine_id;
        let parent = seed.conversation_id;
        let existing: Option<(Uuid, Uuid)> =
            sqlx::query_as("select restore_generation, owner_id from installation")
                .fetch_optional(&pool)
                .await?;
        match existing {
            Some((restore, existing_owner)) => {
                assert_eq!(existing_owner, owner);
                assert_eq!(restore, RESTORE);
            }
            None => {
                sqlx::query(
                    "insert into installation(installation_id, restore_generation, owner_id)
                     values($1,$2,$3)",
                )
                .bind(Uuid::now_v7())
                .bind(RESTORE)
                .bind(owner)
                .execute(&pool)
                .await?;
            }
        }
        sqlx::query(
            "update machines
                set capabilities=array['pilot_v1','instructions_v1','session_tools_v1',
                                       'go_execution_v1','memory_scope_v1','send_now_v1'],
                    allowed_roots='[\"/tmp\"]', memory_work_roots='[]'::jsonb,
                    availability='available', limits_ok=true, worktree_root='/data/worktrees'
              where id=$1",
        )
        .bind(machine)
        .execute(&pool)
        .await?;
        let catalog = json!([{
            "id": MODEL,
            "title": MODEL,
            "efforts": ["medium", "high"],
            "images": false,
            "context_window": 100000,
            "free": false
        }]);
        for harness in ["opencode", "pi"] {
            let provider = if harness == "opencode" {
                "opencode"
            } else {
                "pi"
            };
            sqlx::query(
                "insert into machine_harnesses
                   (machine_id,harness,provider,title,settings_midsession,permission_modes,
                    models,settings_midsession_effort,account)
                 values($1,$2,$3,$2,true,$4,$5,true,'owner')
                 on conflict (machine_id,harness) do update set
                   provider=excluded.provider, permission_modes=excluded.permission_modes,
                   models=excluded.models, account='owner'",
            )
            .bind(machine)
            .bind(harness)
            .bind(provider)
            .bind(json!(["owner", "ask", "bypass", "read_only"]))
            .bind(&catalog)
            .execute(&pool)
            .await?;
        }
        sqlx::query(
            "update conversations
                set title='Parent', harness='opencode', model=$2, effort='medium',
                    permission_mode='bypass', workdir='/tmp/w', memory_domain='personal',
                    parent_conversation_id=null, spawn_depth=0
              where id=$1",
        )
        .bind(parent)
        .bind(MODEL)
        .execute(&pool)
        .await?;
        sqlx::query(
            "update owners set spawn_whitelist=$2::jsonb, spawn_whitelist_revision=1 where id=$1",
        )
        .bind(owner)
        .bind(
            json!([
                {"harness":"opencode","model":MODEL},
                {"harness":"pi","model":MODEL},
            ])
            .to_string(),
        )
        .execute(&pool)
        .await?;
        let authority = Arc::new(PolicyNamedAuthority::new(price_book()));
        let registry = Registry::new(HubTimers::default()).with_named_authority(authority.clone());
        let session = testkit::fake_session(
            &registry,
            machine,
            &[
                "pilot_v1",
                "instructions_v1",
                "session_tools_v1",
                "go_execution_v1",
                "memory_scope_v1",
                "send_now_v1",
            ],
            true,
        );
        let connection = registry
            .connection_id(machine)
            .ok_or("missing connection")?;
        let validation =
            NamedValidationContext::with_authority(connection, RESTORE, STALE, authority);
        apply_declarations(&pool, owner, machine, connection).await?;
        for account in [ACC_A, ACC_B] {
            mark_named(&pool, owner, machine, account).await?;
            publish_snapshot(&pool, owner, machine, connection, account).await?;
        }
        let parent_execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state)
             values($1,$2,1,'running')",
        )
        .bind(parent_execution)
        .bind(parent)
        .execute(&pool)
        .await?;
        let default_candidate = Candidate {
            go_intent: None,
            harness: "opencode".into(),
            model: MODEL.into(),
            effort: Some("medium".into()),
            levels: None,
            preset: None,
            nudge: None,
            exclude_workdirs: Vec::new(),
            watchdog_minutes: None,
        };
        let policy = Policy {
            task_types: BTreeMap::from([(
                TASK.to_owned(),
                TaskType {
                    title: "Synthetic Go review task".into(),
                    candidates: vec![default_candidate],
                    preset: None,
                    isolated: Some(false),
                    expected_minutes: 60,
                },
            )]),
            providers: BTreeMap::from([(
                "opencode".to_owned(),
                ProviderThresholds {
                    max_weekly_percent: Some(100.0),
                    max_five_hour_percent: Some(100.0),
                    max_monthly_percent: Some(100.0),
                    max_weekly_fable_percent: None,
                },
            )]),
            unlimited_models: Vec::new(),
            max_parallel: BTreeMap::new(),
            unknown_limits: UnknownLimits::Allow,
        };
        let mut tx = canterlot_hub::db::begin(&pool).await?;
        routing::save_policy(&mut tx, owner, Some(&policy), None).await?;
        tx.commit().await?;
        let context = ToolContext {
            pool: pool.clone(),
            config: Arc::new(SessionToolsConfig {
                spawn_stagger: Duration::ZERO,
                ..Default::default()
            }),
            memory: Default::default(),
            limits: Arc::new(LimitsConfig::default()),
            settle: SettleConfig::default(),
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry: registry.clone(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        Ok(Self {
            pool,
            owner,
            machine,
            parent,
            parent_execution,
            registry,
            connection,
            validation,
            context,
            _session: session,
        })
    }

    fn caller(&self) -> Caller {
        Caller {
            owner_id: self.owner,
            conversation_id: self.parent,
            execution_id: self.parent_execution,
            machine_id: self.machine,
            call_id: Uuid::now_v7(),
        }
    }

    async fn save_permissions(&self, account: &str, auto: bool, delegates: bool) -> TestResult {
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let current =
            go_policy::load_account_permissions_in_tx(&mut tx, self.owner, account).await?;
        go_policy::save_account_permissions_in_tx(
            &mut tx,
            self.owner,
            account,
            auto,
            delegates,
            current.revision,
            Utc::now(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn place(
        &self,
        intents: &[AccountIntent],
        actor: Actor,
        approval: Option<ExplicitApprovalUse>,
    ) -> Result<go_accounts::PlacedGoChat, go_accounts::GoAccountError> {
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let initial = InitialGoInput {
            idempotency_key: format!("go-{}", Uuid::now_v7()),
            content: vec![ContentBlock::Text {
                text: "hello".into(),
            }],
            received_at: Utc::now(),
            origin: None,
        };
        let mut template = template(self.owner, self.machine);
        if approval.is_some() {
            template.parent = Some(canterlot_hub::conversations::ParentLink {
                id: self.parent,
                spawn_depth: 1,
            });
        }
        let result = go_accounts::place_new_chat_in_tx(
            &mut tx,
            PlaceGoChatRequest {
                query: GoRouteQuery {
                    owner_id: self.owner,
                    machine_id: self.machine,
                    request: routing::RouteRequest {
                        task_type: TASK.to_owned(),
                        level: None,
                        parent_harness: String::new(),
                        parent_mode: "bypass".into(),
                        explicit_mode: Some("bypass".into()),
                        workdir: "/tmp/w".into(),
                        remote: false,
                    },
                    intents: intents.to_vec(),
                    actor,
                    now: Utc::now(),
                    stale: STALE,
                    force_busy: Vec::new(),
                    schedule_rules: None,
                },
                origin: NamedPolicyOrigin::NewChat,
                approval,
                template,
                initial,
                limits: LimitsConfig::default(),
                registry: &self.registry,
                correlation_id: Uuid::now_v7(),
                context: &self.validation,
            },
        )
        .await;
        match result {
            Ok(placed) => {
                tx.commit().await?;
                Ok(placed)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }

    async fn claim(&self, command_id: Uuid) -> Result<bool, sqlx::Error> {
        let row: outbox::CommandRow = sqlx::query_as(
            "select id, machine_id, conversation_id, execution_id, execution_generation,
                    kind, payload, dispatch_attempt
               from commands where id=$1",
        )
        .bind(command_id)
        .fetch_one(&self.pool)
        .await?;
        let capabilities = vec!["pilot_v1".to_owned(), "go_execution_v1".to_owned()];
        Ok(outbox::claim_for_send_for_named_context(
            &self.pool,
            &row,
            &capabilities,
            self.validation.clone(),
        )
        .await?
        .is_some())
    }

    async fn command_row(&self, command_id: Uuid) -> Result<outbox::CommandRow, sqlx::Error> {
        sqlx::query_as(
            "select id, machine_id, conversation_id, execution_id, execution_generation,
                    kind, payload, dispatch_attempt
               from commands where id=$1",
        )
        .bind(command_id)
        .fetch_one(&self.pool)
        .await
    }

    async fn release_claim(&self, command_id: Uuid) -> TestResult {
        let row = self.command_row(command_id).await?;
        outbox::test_release_claim(&self.pool, &row).await;
        Ok(())
    }

    async fn command_state(
        &self,
        command_id: Uuid,
    ) -> Result<(String, Option<DateTime<Utc>>), sqlx::Error> {
        sqlx::query_as("select delivery_state, dispatch_claimed_at from commands where id=$1")
            .bind(command_id)
            .fetch_one(&self.pool)
            .await
    }

    async fn input_state(&self, input_id: Uuid) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("select state from inputs where id=$1")
            .bind(input_id)
            .fetch_one(&self.pool)
            .await
    }

    async fn queue_slot(
        &self,
        conversation_id: Uuid,
    ) -> Result<(String, Option<Uuid>, Option<i32>), sqlx::Error> {
        sqlx::query_as(
            "select run_slot, run_slot_input_id, run_slot_attempt
               from queue_state where conversation_id=$1",
        )
        .bind(conversation_id)
        .fetch_one(&self.pool)
        .await
    }

    async fn execution_state(&self, execution_id: Uuid) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("select state from executions where id=$1")
            .bind(execution_id)
            .fetch_one(&self.pool)
            .await
    }

    async fn mark_started(&self, start_command: Uuid, execution_id: Uuid) -> TestResult {
        activate_execution(&self.pool, execution_id).await?;
        sqlx::query(
            "update commands set delivery_state='completed', completed_at=coalesce(completed_at,now()),
                    result='{\"started\":true}' where id=$1 and kind='go_start'",
        )
        .bind(start_command)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn running_auto_chat(
        &self,
    ) -> Result<
        (Uuid, Uuid, Uuid, Uuid, AuthorizedGoChoice),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let placed = self
            .place(&[AccountIntent::Auto], Actor::Owner, None)
            .await
            .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
        let start = placed.created.execution.as_ref().expect("start").command_id;
        let execution = placed
            .created
            .execution
            .as_ref()
            .expect("start")
            .execution_id;
        self.mark_started(start, execution).await?;
        let dispatched = self.dispatch(placed.created.conversation_id).await?;
        assert!(
            matches!(dispatched, DispatchOutcome::Dispatched { .. }),
            "{dispatched:?}"
        );
        assert!(self.claim(placed.submitted.command_id).await?);
        for receipt in [
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ] {
            apply_input_receipt(
                &self.pool,
                placed.submitted.command_id,
                1,
                receipt,
                Uuid::now_v7(),
            )
            .await?;
        }
        Ok((
            placed.created.conversation_id,
            execution,
            placed.submitted.input_id,
            placed.submitted.command_id,
            placed.choice,
        ))
    }

    async fn submit_second_input(
        &self,
        conversation_id: Uuid,
        choice: &AuthorizedGoChoice,
    ) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
        let req = SubmitInput {
            owner_id: self.owner,
            conversation_id,
            idempotency_key: format!("second-{}", Uuid::now_v7()),
            content: vec![ContentBlock::Text {
                text: "second".into(),
            }],
            received_at: Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        };
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let result = go_accounts::submit_go_input_in_tx(
            &mut tx,
            go_accounts::SubmitGoInputRequest {
                input: req,
                choice,
                actor: Actor::Owner,
                origin: NamedPolicyOrigin::Continuation,
                intent: AccountIntent::Auto,
                approval: None,
                target_effort: None,
                context: &self.validation,
            },
        )
        .await;
        match result {
            Ok(submitted) => {
                tx.commit().await?;
                Ok(submitted.input_id)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(Box::new(std::io::Error::other(format!("{error:?}"))))
            }
        }
    }

    async fn steer_queued_input(
        &self,
        conversation_id: Uuid,
        input_id: Uuid,
    ) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
        let capabilities = vec!["send_now_v1".to_owned()];
        let call = OwnerCallContext {
            correlation_id: Uuid::now_v7(),
            limits: self.context.limits.as_ref(),
            registry: &self.registry,
        };
        let outcome = go_owner::request_send_now_named(
            &self.pool,
            self.owner,
            conversation_id,
            input_id,
            &format!("steer-{}", Uuid::now_v7()),
            &capabilities,
            &call,
        )
        .await
        .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
        Ok(match outcome {
            SendNowOutcome::Requested { steer_command_id }
            | SendNowOutcome::AlreadyRequested { steer_command_id } => steer_command_id,
        })
    }

    async fn dispatch(&self, conversation_id: Uuid) -> Result<DispatchOutcome, sqlx::Error> {
        dispatch_next_with_named_context(
            &self.pool,
            conversation_id,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into(), "go_execution_v1".into()],
            },
            Some(self.validation.clone()),
            Uuid::now_v7(),
        )
        .await
    }

    async fn run_job(&self, action: &str) -> TestResult {
        let row: Option<(Uuid, Value)> = sqlx::query_as(
            "select id,payload from scheduled_jobs
              where conversation_id=$1 and kind='session_task' and state='pending'
                and payload->>'action'=$2 order by id limit 1",
        )
        .bind(self.parent)
        .bind(action)
        .fetch_optional(&self.pool)
        .await?;
        let Some((id, payload)) = row else {
            panic!("no pending {action} job");
        };
        let now = Utc::now();
        let job = ClaimedJob {
            id,
            kind: JobKind::SessionTask,
            owner_id: self.owner,
            conversation_id: Some(self.parent),
            run_at: now,
            payload,
            attempts: 0,
        };
        let runtime = spawn_queue::Runtime {
            registry: Some(&self.registry),
            session_tools: &self.context.config,
            spawn_queue: &self.context.spawn_queue,
            guards: &self.context.guards,
            routing_enabled: self.context.routing_enabled,
            routing_stale: self.context.routing_stale,
            routing_queue_horizon: self.context.routing_queue_horizon,
            limits: Some((*self.context.limits).clone()),
        };
        let thresholds = Thresholds::from(&canterlot_hub::config::ActivityConfig::default());
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let outcome = jobs::run_in_tx(
            &mut tx,
            &job,
            now,
            Uuid::now_v7(),
            Some(&self.registry),
            &self.context.settle,
            &thresholds,
            Some(&runtime),
            None,
            &LimitsConfig::default(),
            Duration::from_secs(60),
        )
        .await?;
        tx.commit().await?;
        let _ = outcome;
        Ok(())
    }

    async fn decide_allow(&self, request: Uuid) -> TestResult {
        let mut tx = self.pool.begin().await?;
        sqlx::query("select conversation_id from queue_state where conversation_id=$1 for update")
            .bind(self.parent)
            .execute(&mut *tx)
            .await?;
        sqlx::query("select id from conversations where id=$1 and owner_id=$2 for no key update")
            .bind(self.parent)
            .bind(self.owner)
            .fetch_optional(&mut *tx)
            .await?;
        let generation: i64 = sqlx::query_scalar("select generation from requests where id=$1")
            .bind(request)
            .fetch_one(&mut *tx)
            .await?;
        let decision = DecisionPayload::Permission {
            behavior: PermissionBehavior::Allow,
            message: None,
        };
        let outcome = requests::save_decision_in_tx(
            &mut tx,
            self.parent,
            request,
            generation,
            &decision,
            &format!("allow-{request}"),
        )
        .await?;
        tx.commit().await?;
        assert!(
            matches!(outcome, DecisionResult::Committed { .. }),
            "{outcome:?}"
        );
        Ok(())
    }

    async fn save_approval(
        &self,
        key: &str,
        grant: bool,
    ) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
        let choice = self.choice(ACC_A).await?;
        let mut tx = canterlot_hub::db::begin(&self.pool).await?;
        let approval = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            self.owner,
            &ExplicitApprovalRequest {
                requester_conversation_id: self.parent,
                operation_key: key.to_owned(),
                target_conversation_id: None,
            },
            &choice,
            Utc::now(),
        )
        .await?;
        if grant {
            go_policy::decide_explicit_approval_in_tx(
                &mut tx,
                self.owner,
                approval.approval_id,
                true,
                Utc::now(),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(approval.approval_id)
    }

    async fn choice(
        &self,
        account: &str,
    ) -> Result<AuthorizedGoChoice, Box<dyn std::error::Error + Send + Sync>> {
        let mut conn = self.pool.acquire().await?;
        let launch = go_declarations::load_launch_set_in_tx(
            &mut conn,
            self.owner,
            self.machine,
            self.connection,
            RESTORE,
            "opencode",
            account,
        )
        .await?
        .ok_or("missing launch")?;
        Ok(AuthorizedGoChoice::new(
            self.owner,
            self.machine,
            "opencode",
            account,
            launch.profile_id,
            launch.binding_revision,
            launch.account_revision,
            launch.catalog_generation,
            MODEL,
            GoPricing::Paid,
        ))
    }
}

fn template(owner: Uuid, machine: Uuid) -> canterlot_hub::conversations::NewConversation {
    canterlot_hub::conversations::NewConversation {
        owner_id: owner,
        machine_id: machine,
        harness: "opencode".into(),
        workdir: "/tmp/w".into(),
        model: MODEL.into(),
        effort: "medium".into(),
        permission_mode: Some("bypass".into()),
        instruction_profile: None,
        title: Some("Synthetic Go review chat".into()),
        color: None,
        group_ids: Vec::new(),
        crunch: canterlot_hub::conversations::CrunchSetting::default(),
        start: true,
        resume_native_id: None,
        parent: None,
        worktree_source: None,
        branch_from: None,
        canonical_workdir: false,
    }
}

async fn apply_declarations(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
) -> TestResult {
    let accounts = [ACC_A, ACC_B];
    let sources = accounts
        .iter()
        .map(|account| GoSourceDeclaration {
            account: (*account).to_owned(),
            profile_id: profile_for(account).to_string(),
            binding_revision: revision_for(account).to_string(),
            source_state: GoSourceState::Ready as i32,
        })
        .collect();
    let mut launches = Vec::new();
    for harness in ["opencode", "pi"] {
        for account in accounts {
            launches.push(GoLaunchDeclaration {
                harness: harness.to_owned(),
                account: account.to_owned(),
                profile_id: profile_for(account).to_string(),
                binding_revision: revision_for(account).to_string(),
                catalog_state: GoCatalogState::Ready as i32,
                models: vec![MODEL.to_owned()],
                model_details: vec![GoLaunchModel {
                    model: MODEL.to_owned(),
                    efforts: vec!["medium".into(), "high".into()],
                    default_effort: "medium".into(),
                }],
            });
        }
    }
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let outcome = go_declarations::apply_report_declarations_in_tx(
        &mut tx,
        owner,
        machine,
        connection,
        RESTORE,
        true,
        Some(&GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources,
            launches,
        }),
        Utc::now(),
    )
    .await?;
    assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
    tx.commit().await?;
    Ok(())
}

async fn mark_named(pool: &PgPool, owner: Uuid, machine: Uuid, account: &str) -> TestResult {
    let now = Utc::now();
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1,'opencode',$2,'named','fresh',$3,$4,$5,$3)
         on conflict (owner_id, provider, account) do update set
           mode='named', origin='fresh', converted_at=excluded.converted_at,
           confirmation_id=excluded.confirmation_id,
           polling_machine_id=excluded.polling_machine_id,
           updated_at=excluded.updated_at",
    )
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await?;
    Ok(())
}

async fn publish_snapshot(
    pool: &PgPool,
    owner: Uuid,
    machine: Uuid,
    connection: Uuid,
    account: &str,
) -> TestResult {
    let now = Utc::now();
    let auth = AuthenticatedConnection {
        machine_id: machine,
        connection_id: connection,
    };
    {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        go_usage::set_poll_source_in_tx(
            &mut tx,
            owner,
            account,
            PollSource {
                machine_id: machine,
                profile_id: profile_for(account),
                binding_revision: revision_for(account),
            },
            now,
        )
        .await?;
        tx.commit().await?;
    }
    {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        sqlx::query(
            "update go_usage_poll_state set next_due_at=null where owner_id=$1 and account=$2",
        )
        .bind(owner)
        .bind(account)
        .execute(&mut *tx)
        .await?;
        go_usage::request_poll_in_tx(&mut tx, owner, account, now).await?;
        tx.commit().await?;
    }
    let started = {
        let mut tx = canterlot_hub::db::begin(pool).await?;
        let started = match go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: owner,
                account: account.to_owned(),
                connection: auth,
                restore_generation: RESTORE,
                reply_deadline: now + TimeDelta::seconds(60),
            },
            now,
        )
        .await?
        {
            PollStart::Started(started) => started,
            other => panic!("expected started poll, got {other:?}"),
        };
        tx.commit().await?;
        started
    };
    let window = |percent: u32, reset: DateTime<Utc>| GoUsagePollWindow {
        status: GoUsageWindowStatus::Ok as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive reset"),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    };
    let reply = GoUsagePollResult {
        account: started.request.account.clone(),
        profile_id: started.request.profile_id.to_string(),
        binding_revision: started.request.binding_revision.to_string(),
        attempt: started.request.attempt,
        restore_generation: started.request.restore_generation.to_string(),
        connection_id: started.request.connection_id.to_string(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(now.timestamp_millis()).expect("positive ms"),
            rolling: Some(window(20, now + TimeDelta::minutes(2))),
            weekly: Some(window(20, now + TimeDelta::minutes(2))),
            monthly: Some(window(20, now + TimeDelta::minutes(2))),
        }),
        failure: None,
    };
    let mut tx = canterlot_hub::db::begin(pool).await?;
    let recorded = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: owner,
            connection: auth,
            restore_generation: RESTORE,
            hub_received_at: now,
            next_due_at: now + TimeDelta::seconds(300),
        },
        &reply,
    )
    .await?;
    assert!(matches!(recorded, RecordedPollReply::Published { .. }));
    tx.commit().await?;
    Ok(())
}

async fn activate_execution(pool: &PgPool, execution_id: Uuid) -> TestResult {
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        executions::set_state(pool, execution_id, state, None, Uuid::now_v7()).await?;
    }
    Ok(())
}

async fn assignment_state(pool: &PgPool, command_id: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("select state from quota_turn_assignments where turn_id=$1")
        .bind(command_id)
        .fetch_optional(pool)
        .await
}

#[tokio::test]
async fn auto_off_on_keeps_unissued_start_and_input_invalid() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let owner = Actor::Owner;
    let placed = f.place(&[AccountIntent::Auto], owner, None).await?;
    let start_command = placed.created.execution.as_ref().expect("start").command_id;
    let input_command = placed.submitted.command_id;
    assert_eq!(
        assignment_state(&f.pool, input_command).await?,
        Some("assigned".into())
    );

    f.save_permissions(ACC_A, false, true).await?;
    assert_eq!(
        assignment_state(&f.pool, input_command).await?,
        Some("cancelled".into()),
        "disabling Auto must release the unissued turn reservation"
    );
    f.save_permissions(ACC_A, true, true).await?;

    assert!(
        !f.claim(start_command).await?,
        "old automatic start must stay invalid after Auto is enabled again"
    );
    let outcome = f.dispatch(placed.created.conversation_id).await?;
    assert!(
        !matches!(outcome, DispatchOutcome::Dispatched { .. }),
        "old automatic input must not be dispatched after Auto is enabled again: {outcome:?}"
    );
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(placed.submitted.input_id)
        .fetch_one(&f.pool)
        .await?;
    assert_ne!(input_state, "queued");

    let fresh = f.place(&[AccountIntent::Auto], owner, None).await?;
    assert_eq!(fresh.choice.account, ACC_A);
    let fresh_start = fresh
        .created
        .execution
        .as_ref()
        .expect("fresh start")
        .command_id;
    let fresh_execution = fresh
        .created
        .execution
        .as_ref()
        .expect("fresh start")
        .execution_id;
    assert!(
        f.claim(fresh_start).await?,
        "a new auto operation after re-enable must be claimable"
    );
    activate_execution(&f.pool, fresh_execution).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at,now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(fresh_start)
    .execute(&f.pool)
    .await?;
    let dispatched = f.dispatch(fresh.created.conversation_id).await?;
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { .. }),
        "{dispatched:?}"
    );
    assert!(
        f.claim(fresh.submitted.command_id).await?,
        "new auto input must be issued after re-enable"
    );
    Ok(())
}

#[tokio::test]
async fn delegate_off_on_keeps_old_delegate_invalid_but_not_owner_or_other_account() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.save_permissions(ACC_B, true, true).await?;
    let delegate = Actor::Delegate {
        can_request_approval: false,
    };
    let owner = Actor::Owner;
    let old_delegate = f
        .place(&[AccountIntent::Explicit(ACC_A.into())], delegate, None)
        .await?;
    let owner_chat = f
        .place(&[AccountIntent::Explicit(ACC_A.into())], owner, None)
        .await?;
    let other_delegate = f
        .place(&[AccountIntent::Explicit(ACC_B.into())], delegate, None)
        .await?;
    let old_delegate_start = old_delegate
        .created
        .execution
        .as_ref()
        .expect("start")
        .command_id;
    let owner_start = owner_chat
        .created
        .execution
        .as_ref()
        .expect("start")
        .command_id;
    let other_start = other_delegate
        .created
        .execution
        .as_ref()
        .expect("start")
        .command_id;

    f.save_permissions(ACC_A, true, false).await?;
    assert_eq!(
        assignment_state(&f.pool, old_delegate.submitted.command_id).await?,
        Some("cancelled".into())
    );
    f.save_permissions(ACC_A, true, true).await?;
    assert!(
        !f.claim(old_delegate_start).await?,
        "delegate revocation must stay durable across re-enable"
    );

    let fresh_delegate = f
        .place(&[AccountIntent::Explicit(ACC_A.into())], delegate, None)
        .await?;
    let fresh_start = fresh_delegate
        .created
        .execution
        .as_ref()
        .expect("start")
        .command_id;

    // Авто не относится к явному делегированию и к владельцу.
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    assert!(
        f.claim(owner_start).await?,
        "owner explicit command is independent of delegate and Auto revocation"
    );
    assert!(
        f.claim(other_start).await?,
        "another account's delegate command is independent of this account's revocation"
    );
    assert!(
        f.claim(fresh_start).await?,
        "fresh delegate operation after re-enable and unrelated Auto toggle must work"
    );
    Ok(())
}

#[tokio::test]
async fn one_time_approval_is_narrow_and_revocation_is_not_revived() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let pending = f.save_approval("pending-auto-unrelated", false).await?;
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let state: String =
        sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
            .bind(pending)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        state, "pending",
        "Auto toggle must not revoke an unwrapped explicit one-time approval"
    );

    f.save_permissions(ACC_A, true, false).await?;
    let state: String =
        sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
            .bind(pending)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "revoked");
    f.save_permissions(ACC_A, true, true).await?;
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    let replayed =
        go_policy::decide_explicit_approval_in_tx(&mut tx, f.owner, pending, true, Utc::now())
            .await;
    tx.rollback().await?;
    assert!(
        replayed.is_err(),
        "re-enabling delegates must not restore a revoked one-time approval"
    );

    let consumed = f.save_approval("consumed-approval", true).await?;
    let delegate = Actor::Delegate {
        can_request_approval: false,
    };
    let placed = f
        .place(
            &[AccountIntent::Explicit(ACC_A.into())],
            delegate,
            Some(ExplicitApprovalUse {
                approval_id: consumed,
                requester_conversation_id: f.parent,
                operation_key: "consumed-approval".into(),
            }),
        )
        .await?;
    let start_command = placed.created.execution.as_ref().expect("start").command_id;
    f.save_permissions(ACC_A, true, false).await?;
    let state: String =
        sqlx::query_scalar("select state from go_explicit_approvals where approval_id=$1")
            .bind(consumed)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        state, "consumed",
        "a consumed approval stays consumed instead of rewriting history"
    );
    f.save_permissions(ACC_A, true, true).await?;
    assert!(
        !f.claim(start_command).await?,
        "its unissued command still stays invalid after delegate re-enable"
    );
    Ok(())
}

#[tokio::test]
async fn transmitted_and_ambiguous_work_is_not_cancelled() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start_command = placed.created.execution.as_ref().expect("start").command_id;
    let execution_id = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    activate_execution(&f.pool, execution_id).await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at,now()),
                result='{\"started\":true}' where id=$1 and kind='go_start'",
    )
    .bind(start_command)
    .execute(&f.pool)
    .await?;
    let dispatched = f.dispatch(placed.created.conversation_id).await?;
    assert!(matches!(dispatched, DispatchOutcome::Dispatched { .. }));
    assert!(f.claim(placed.submitted.command_id).await?);
    f.save_permissions(ACC_A, false, true).await?;
    assert!(
        f.claim(placed.submitted.command_id).await?,
        "disabling Auto must not block a retry of already claimed work"
    );
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(
            &f.pool,
            placed.submitted.command_id,
            1,
            receipt,
            Uuid::now_v7(),
        )
        .await?;
    }
    assert_eq!(
        assignment_state(&f.pool, placed.submitted.command_id).await?,
        Some("uncertain".into())
    );
    f.save_permissions(ACC_A, true, true).await?;
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    assert_eq!(
        assignment_state(&f.pool, placed.submitted.command_id).await?,
        Some("uncertain".into())
    );
    let input_state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(placed.submitted.input_id)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(input_state, "acceptance_unconfirmed");
    Ok(())
}

#[tokio::test]
async fn auto_card_opened_before_off_on_is_not_applied() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    sqlx::query("update owners set spawn_whitelist='[]'::jsonb where id=$1")
        .bind(f.owner)
        .execute(&f.pool)
        .await?;
    let answer = session_tools::call(
        &f.context,
        &f.caller(),
        "sessions.spawn",
        json!({
            "harness": "opencode",
            "model": MODEL,
            "brief": "auto card must not revive",
            "go_intent": {"kind": "auto"}
        }),
    )
    .await
    .expect("auto spawn card");
    assert_eq!(answer["status"], "pending_approval", "{answer}");
    let request: Uuid = serde_json::from_value(answer["request_id"].clone())?;
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.decide_allow(request).await?;
    f.run_job("spawn").await?;
    let _ = f.run_job("spawn_close").await;
    let children: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        children, 0,
        "the old pending automatic spawn card must not start after re-enable"
    );
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(state, "decision_not_applied");
    Ok(())
}

#[tokio::test]
async fn queued_auto_launch_opened_before_off_on_is_not_started() -> TestResult {
    let pool = testkit::db().await;
    let mut f = Fx::new(pool).await?;
    f.context.config = Arc::new(SessionToolsConfig {
        spawn_stagger: Duration::from_secs(20),
        ..Default::default()
    });
    f.save_permissions(ACC_A, true, true).await?;
    let args = json!({
        "harness": "opencode",
        "model": MODEL,
        "brief": "queued auto",
        "go_intent": {"kind": "auto"}
    });
    let first = session_tools::call(&f.context, &f.caller(), "sessions.spawn", args.clone())
        .await
        .map_err(|error| format!("{}: {}", error.code.as_str(), error.message))?;
    assert_eq!(first["status"], "started", "{first}");
    let queued = session_tools::call(&f.context, &f.caller(), "sessions.spawn", args)
        .await
        .map_err(|error| format!("{}: {}", error.code.as_str(), error.message))?;
    assert_eq!(queued["status"], "queued", "{queued}");
    let queue_id: Uuid = serde_json::from_value(queued["queue_id"].clone())?;
    let children_before: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await?;
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    sqlx::query("update spawn_queue set not_before=now()-interval '1 second' where id=$1")
        .bind(queue_id)
        .execute(&f.pool)
        .await?;
    let job = ClaimedJob {
        id: Uuid::now_v7(),
        kind: JobKind::SessionTask,
        owner_id: f.owner,
        conversation_id: Some(f.parent),
        run_at: Utc::now(),
        payload: json!({"action":"spawn_dequeue","queue_id":queue_id}),
        attempts: 0,
    };
    let runtime = spawn_queue::Runtime {
        registry: Some(&f.registry),
        session_tools: &f.context.config,
        spawn_queue: &f.context.spawn_queue,
        guards: &f.context.guards,
        routing_enabled: f.context.routing_enabled,
        routing_stale: f.context.routing_stale,
        routing_queue_horizon: f.context.routing_queue_horizon,
        limits: Some((*f.context.limits).clone()),
    };
    let thresholds = Thresholds::from(&canterlot_hub::config::ActivityConfig::default());
    let mut tx = canterlot_hub::db::begin(&f.pool).await?;
    jobs::run_in_tx(
        &mut tx,
        &job,
        Utc::now(),
        Uuid::now_v7(),
        Some(&f.registry),
        &f.context.settle,
        &thresholds,
        Some(&runtime),
        None,
        &LimitsConfig::default(),
        Duration::from_secs(60),
    )
    .await?;
    tx.commit().await?;
    let (state, child): (String, Option<Uuid>) =
        sqlx::query_as("select state,child_id from spawn_queue where id=$1")
            .bind(queue_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(state, "failed");
    assert!(child.is_none());
    let children_after: i64 =
        sqlx::query_scalar("select count(*) from conversations where parent_conversation_id=$1")
            .bind(f.parent)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(children_after, children_before);
    Ok(())
}

#[tokio::test]
async fn schedule_auto_card_opened_before_off_on_is_not_applied() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let after = json!({
        "name": "Auto schedule",
        "enabled": true,
        "cron": "0 9 * * *",
        "timezone": "Europe/Moscow",
        "target": {
            "kind": "new_session",
            "machine_id": f.machine,
            "workdir": "/tmp/w",
            "route": {"task_type": TASK},
            "permission_mode": "ask"
        },
        "prompt": "review",
        "go_intent": {"kind": "auto"}
    });
    let answer = session_tools::call(
        &f.context,
        &f.caller(),
        "settings.propose",
        json!({
            "setting": "schedule",
            "after": after,
            "reason": "nightly review",
            "base_revision": 0
        }),
    )
    .await
    .map_err(|error| format!("{}: {}", error.code.as_str(), error.message))?;
    assert_eq!(answer["status"], "pending_approval", "{answer}");
    let request: Uuid = serde_json::from_value(answer["request_id"].clone())?;
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.decide_allow(request).await?;
    f.run_job("settings_change").await?;
    let schedules: i64 = sqlx::query_scalar("select count(*) from schedules where owner_id=$1")
        .bind(f.owner)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        schedules, 0,
        "the old pending automatic schedule card must not apply after re-enable"
    );
    let state: String = sqlx::query_scalar("select state from requests where id=$1")
        .bind(request)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(state, "decision_not_applied");
    Ok(())
}
#[tokio::test]
async fn released_input_claim_after_off_on_settles_without_leaking_slot_or_load() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start = placed.created.execution.as_ref().expect("start").command_id;
    let execution = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    let conversation = placed.created.conversation_id;
    let input = placed.submitted.input_id;
    let command = placed.submitted.command_id;
    f.mark_started(start, execution).await?;
    let dispatched = f.dispatch(conversation).await?;
    assert!(
        matches!(dispatched, DispatchOutcome::Dispatched { .. }),
        "{dispatched:?}"
    );
    assert!(f.claim(command).await?);
    assert!(f.command_state(command).await?.1.is_some());
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.release_claim(command).await?;
    assert!(!f.claim(command).await?);
    assert_eq!(f.input_state(input).await?, "rejected");
    let (delivery, claimed) = f.command_state(command).await?;
    assert_eq!(delivery, "completed");
    assert_eq!(claimed, None);
    assert_eq!(
        f.queue_slot(conversation).await?,
        ("free".to_owned(), None, None)
    );
    assert_eq!(
        assignment_state(&f.pool, command).await?,
        Some("cancelled".into())
    );
    Ok(())
}

#[tokio::test]
async fn released_start_claim_after_off_on_settles_start_without_live_orphan() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start = placed.created.execution.as_ref().expect("start").command_id;
    let execution = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    assert!(f.claim(start).await?);
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.release_claim(start).await?;
    assert!(!f.claim(start).await?);
    let (delivery, claimed) = f.command_state(start).await?;
    assert_eq!(delivery, "completed");
    assert_eq!(claimed, None);
    let result: Option<Value> = sqlx::query_scalar("select result from commands where id=$1")
        .bind(start)
        .fetch_one(&f.pool)
        .await?;
    assert_eq!(
        result.as_ref().and_then(|value| value.get("rejected")),
        Some(&json!("policy_revoked"))
    );
    assert_eq!(f.execution_state(execution).await?, "failed");
    Ok(())
}

#[tokio::test]
async fn released_steer_claim_after_off_on_settles_steer_and_retired_target() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let (conversation, _execution, _running_input, _running_command, choice) =
        f.running_auto_chat().await?;
    let target_input = f.submit_second_input(conversation, &choice).await?;
    let target_command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(target_input)
        .fetch_one(&f.pool)
        .await?;
    let steer = f.steer_queued_input(conversation, target_input).await?;
    assert!(f.claim(steer).await?);
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    f.release_claim(steer).await?;
    assert!(!f.claim(steer).await?);
    let (delivery, claimed) = f.command_state(steer).await?;
    assert_eq!(delivery, "completed");
    assert_eq!(claimed, None);
    assert_ne!(f.input_state(target_input).await?, "accepted");
    assert_eq!(
        assignment_state(&f.pool, target_command).await?,
        Some("cancelled".into())
    );
    Ok(())
}

#[tokio::test]
async fn withdrawn_receipt_after_off_on_never_revives_input() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start = placed.created.execution.as_ref().expect("start").command_id;
    let execution = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    let conversation = placed.created.conversation_id;
    let input = placed.submitted.input_id;
    let command = placed.submitted.command_id;
    f.mark_started(start, execution).await?;
    assert!(matches!(
        f.dispatch(conversation).await?,
        DispatchOutcome::Dispatched { .. }
    ));
    assert!(f.claim(command).await?);
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    apply_input_receipt(&f.pool, command, 1, InputReceipt::Withdrawn, Uuid::now_v7()).await?;
    assert_eq!(f.input_state(input).await?, "queued");
    assert_eq!(f.command_state(command).await?.0, "held");
    let outcome = f.dispatch(conversation).await?;
    assert!(
        matches!(
            outcome,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.iter().any(|reason| matches!(reason, BlockReason::NamedBinding("policy_refused")))
        ),
        "{outcome:?}"
    );
    assert!(!f.claim(command).await?);
    assert_eq!(f.input_state(input).await?, "rejected");
    assert_eq!(
        f.queue_slot(conversation).await?,
        ("free".to_owned(), None, None)
    );
    assert_eq!(
        assignment_state(&f.pool, command).await?,
        Some("cancelled".into())
    );
    Ok(())
}

#[tokio::test]
async fn deferred_receipt_before_off_on_is_rejected_after_reenable() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start = placed.created.execution.as_ref().expect("start").command_id;
    let execution = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    let conversation = placed.created.conversation_id;
    let input = placed.submitted.input_id;
    let command = placed.submitted.command_id;
    f.mark_started(start, execution).await?;
    assert!(matches!(
        f.dispatch(conversation).await?,
        DispatchOutcome::Dispatched { .. }
    ));
    assert!(f.claim(command).await?);
    apply_input_receipt(
        &f.pool,
        command,
        1,
        InputReceipt::DispatchDeferred {
            reason: "capability_missing".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    assert_eq!(f.input_state(input).await?, "queued");
    assert_eq!(f.command_state(command).await?.0, "held");
    f.save_permissions(ACC_A, false, true).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let outcome = f.dispatch(conversation).await?;
    assert!(
        matches!(
            outcome,
            DispatchOutcome::Blocked(ref reasons)
                if reasons.iter().any(|reason| matches!(reason, BlockReason::NamedBinding("policy_refused")))
        ),
        "{outcome:?}"
    );
    assert!(!f.claim(command).await?);
    assert_eq!(f.input_state(input).await?, "rejected");
    assert_eq!(
        f.queue_slot(conversation).await?,
        ("free".to_owned(), None, None)
    );
    assert_eq!(
        assignment_state(&f.pool, command).await?,
        Some("cancelled".into())
    );
    Ok(())
}

#[tokio::test]
async fn deferred_receipt_without_revocation_can_dispatch_again() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let placed = f.place(&[AccountIntent::Auto], Actor::Owner, None).await?;
    let start = placed.created.execution.as_ref().expect("start").command_id;
    let execution = placed
        .created
        .execution
        .as_ref()
        .expect("start")
        .execution_id;
    let conversation = placed.created.conversation_id;
    let input = placed.submitted.input_id;
    let command = placed.submitted.command_id;
    f.mark_started(start, execution).await?;
    assert!(matches!(
        f.dispatch(conversation).await?,
        DispatchOutcome::Dispatched { .. }
    ));
    assert!(f.claim(command).await?);
    apply_input_receipt(
        &f.pool,
        command,
        1,
        InputReceipt::DispatchDeferred {
            reason: "capability_missing".into(),
        },
        Uuid::now_v7(),
    )
    .await?;
    let outcome = f.dispatch(conversation).await?;
    assert!(
        matches!(outcome, DispatchOutcome::Dispatched { .. }),
        "{outcome:?}"
    );
    assert!(f.claim(command).await?);
    assert_eq!(f.input_state(input).await?, "dispatched");
    Ok(())
}

#[tokio::test]
async fn revocation_keeps_target_reservation_of_inflight_claimed_steer() -> TestResult {
    let pool = testkit::db().await;
    let f = Fx::new(pool).await?;
    f.save_permissions(ACC_A, true, true).await?;
    let (conversation, _execution, _running_input, _running_command, choice) =
        f.running_auto_chat().await?;
    let target_input = f.submit_second_input(conversation, &choice).await?;
    let target_command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(target_input)
        .fetch_one(&f.pool)
        .await?;
    let steer = f.steer_queued_input(conversation, target_input).await?;
    assert!(f.claim(steer).await?);
    f.save_permissions(ACC_A, false, true).await?;
    let (steer_delivery, steer_claimed) = f.command_state(steer).await?;
    assert_eq!(steer_delivery, "pending");
    assert!(steer_claimed.is_some());
    assert_eq!(f.input_state(target_input).await?, "queued");
    assert_eq!(
        f.command_state(target_command).await?,
        ("held".to_owned(), None)
    );
    assert_eq!(
        assignment_state(&f.pool, target_command).await?,
        Some("assigned".into())
    );
    f.save_permissions(ACC_A, true, true).await?;
    assert_eq!(
        assignment_state(&f.pool, target_command).await?,
        Some("assigned".into())
    );
    Ok(())
}
