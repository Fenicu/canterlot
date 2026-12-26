//! Отказ Pi без подтверждённого срока требует ручного продолжения.

use super::*;
use canterlot_hub::{
    ingest::{IngestOutcome, JournalKind},
    limit_sources::{
        self, LimitSourceAction, LimitSourceKeyView, LimitSourcesPreviewBody, LimitSourcesPutBody,
        ProviderGroupView,
    },
    model::ExecutionState,
    outbox,
};
use canterlot_proto::worker::v1::{
    JournalOpened, JournalRecord, JournalRecords, LimitDataConfidence, LimitsReport, RecordBody,
    RunEnd, RunFinished,
};

const KIMI: &str = "kimi-coding/k3";
const GO: &str = "opencode-go/deepseek-v4.1-flash";

struct Pi {
    seed: testkit::Seed,
    execution: executions::StartedExecution,
    pool: PgPool,
    config: LimitsConfig,
}

#[derive(Debug)]
struct RefusalState {
    queue: (Vec<PauseReason>, Vec<HoldReason>, RunSlot),
    resume: bool,
    pending_wakes: Vec<Job>,
    wake_inputs: Vec<String>,
}

impl RefusalState {
    fn manual_only(&self) -> bool {
        self.queue.0.iter().any(|pause| {
            matches!(
                pause,
                PauseReason::LimitReached {
                    resets_at: None,
                    ..
                }
            )
        }) && !self.resume
            && self.pending_wakes.is_empty()
            && self.wake_inputs.is_empty()
    }
}

impl Pi {
    async fn new(pool: PgPool, model: &str, crunch: bool) -> Self {
        let seed = testkit::seed(&pool).await;
        sqlx::query(
            "update machines set availability='available',capabilities=array['pilot_v1'] where id=$1",
        )
            .bind(seed.machine_id)
            .execute(&pool)
            .await
            .unwrap();
        let models = json!([
            {"id": KIMI, "title": "Synthetic Kimi", "efforts": ["low"]},
            {"id": GO, "title": "Synthetic Go", "efforts": ["low"]}
        ]);
        // Каталог OpenCode и запуск Pi используют общую метку, но разные входы.
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,account,models,settings_midsession)
             values($1,'pi','pi','Synthetic Pi','owner',$2,true),
                   ($1,'opencode','opencode','Synthetic OpenCode','owner',$3,true)",
        )
        .bind(seed.machine_id)
        .bind(&models)
        .bind(json!([{"id": GO, "title": "Synthetic Go", "efforts": ["low"]}]))
        .execute(&pool)
        .await
        .unwrap();
        Self::for_conversation(pool, seed, model, crunch).await
    }

    async fn for_conversation(
        pool: PgPool,
        seed: testkit::Seed,
        model: &str,
        crunch: bool,
    ) -> Self {
        sqlx::query(
            "update conversations set harness='pi',model=$2,effort='low',crunch_enabled=$3
              where id=$1",
        )
        .bind(seed.conversation_id)
        .bind(model)
        .bind(crunch)
        .execute(&pool)
        .await
        .unwrap();
        let execution =
            executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(&pool, execution.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
            .bind(seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        Self {
            seed,
            execution,
            pool,
            config: LimitsConfig::default(),
        }
    }

    fn id(&self) -> Uuid {
        self.seed.conversation_id
    }

    async fn submit(&self, key: &str, now: DateTime<Utc>) -> Uuid {
        submit_input(
            &self.pool,
            SubmitInput {
                owner_id: self.seed.owner_id,
                conversation_id: self.id(),
                idempotency_key: key.into(),
                content: text("synthetic owner input"),
                received_at: now,
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
        )
        .await
        .unwrap()
        .input_id
    }

    async fn dispatch(&self) -> DispatchOutcome {
        let mut gate = gate();
        gate.session_capabilities.push("instructions_v1".into());
        dispatch_next(&self.pool, self.id(), gate, Uuid::now_v7())
            .await
            .unwrap()
    }

    async fn claim(&self, outcome: DispatchOutcome, expected_input: Uuid) -> (Uuid, i32) {
        let DispatchOutcome::Dispatched {
            input_id,
            command_id,
            attempt,
            ..
        } = outcome
        else {
            panic!("expected assigned Input {expected_input}, got {outcome:?}");
        };
        assert_eq!(input_id, expected_input);
        let row: outbox::CommandRow = sqlx::query_as(
            "select id,machine_id,conversation_id,execution_id,execution_generation,
                    kind,payload,dispatch_attempt from commands where id=$1",
        )
        .bind(command_id)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert_eq!(row.kind, "deliver_input");
        assert!(
            outbox::claim_for_send(&self.pool, &row)
                .await
                .unwrap()
                .expect("synthetic Input is claimable")
                .newly_claimed
        );
        (command_id, attempt)
    }

    async fn refuse(&self, command: Uuid, attempt: i32, window: Window, now: DateTime<Utc>) {
        let batch = self.refusal_batch(command, attempt, window, now, 1000);
        self.ingest_refusal(&batch).await;
    }

    fn refusal_batch(
        &self,
        command: Uuid,
        attempt: i32,
        window: Window,
        now: DateTime<Utc>,
        duration_ms: u64,
    ) -> JournalRecords {
        let execution_id = self.execution.execution_id.to_string();
        let ms = now.timestamp_millis();
        let records = [
            Body::JournalOpened(JournalOpened {
                execution_id: execution_id.clone(),
                generation: self.execution.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::InputAccepted(canterlot_proto::worker::v1::InputAccepted {
                command_id: command.to_string(),
                dispatch_attempt: u32::try_from(attempt).unwrap(),
                machine_time_ms: ms as u64,
                fork_cut: None,
            }),
            Body::LimitReached(LimitReached {
                execution_id: execution_id.clone(),
                provider: "pi".into(),
                window: proto_window(window),
                input_command_id: command.to_string(),
                account: "owner".into(),
                model: String::new(),
                resets_at_ms: 0,
            }),
            Body::RunFinished(RunFinished {
                execution_id,
                input_command_id: command.to_string(),
                machine_time_ms: ms as u64 + duration_ms,
                duration_ms,
                end: RunEnd::Failed as i32,
                error_category: "rate_limit".into(),
                ..Default::default()
            }),
        ];
        JournalRecords {
            journal_id: Uuid::now_v7().to_string(),
            records: records
                .into_iter()
                .zip(1..)
                .map(|(body, seq)| JournalRecord {
                    seq,
                    body: Some(RecordBody { body: Some(body) }),
                })
                .collect(),
        }
    }

    async fn ingest(&self, batch: &JournalRecords) -> IngestOutcome {
        Ingest::new(self.pool.clone())
            .with_limits(self.config.clone())
            .apply_batch(
                self.seed.machine_id,
                &self.seed.credential_digest(),
                JournalKind::Sj,
                batch,
            )
            .await
            .unwrap()
    }

    async fn ingest_refusal(&self, batch: &JournalRecords) {
        let result = self.ingest(batch).await;
        assert_eq!(result, IngestOutcome::Committed { up_to_seq: 4 });
        assert_eq!(
            events_of(&self.pool, self.id(), "limit_reached")
                .await
                .len(),
            1
        );
    }

    async fn observe(
        &self,
        provider: &str,
        window: Window,
        used: u16,
        reset: DateTime<Utc>,
        at: DateTime<Utc>,
    ) {
        let mut tx = self.pool.begin().await.unwrap();
        limits::record_observation_in_tx(
            &mut tx,
            self.seed.owner_id,
            &Observation {
                provider: provider.into(),
                account: "owner".into(),
                window,
                used_permille: used,
                resets_at: Some(reset),
                observed_at: at,
                source: ObservationSource::Poll,
                data_confidence: DataConfidence::Exact,
                machine_id: self.seed.machine_id,
                execution_id: None,
            },
            at,
            &self.config,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn report_kimi(
        &self,
        window: Window,
        used: u32,
        reset: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> (DateTime<Utc>, DateTime<Utc>) {
        self.publish_kimi(window, used, reset, at, LimitDataConfidence::Exact)
            .await;
        let reading: (DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
            "select observed_at,received_at from limit_snapshots
              where provider='kimi' and account='owner' and window_kind=$1 and resets_at=$2
                and source='poll' order by id desc limit 1",
        )
        .bind(window.as_str())
        .bind(reset)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        let projected: bool = sqlx::query_scalar(
            "select exists(select 1 from provider_limits
              where provider='kimi' and account='owner' and data_confidence='exact'
                and case $1
                    when 'five_hour' then five_hour_observed_at=$2 and five_hour_resets_at=$3
                    when 'monthly' then monthly_observed_at=$2 and monthly_resets_at=$3
                    else false
                end)",
        )
        .bind(window.as_str())
        .bind(reading.0)
        .bind(reset)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        assert!(
            projected,
            "mapped control report must populate the exact numeric projection"
        );
        reading
    }

    async fn publish_kimi(
        &self,
        window: Window,
        used: u32,
        reset: DateTime<Utc>,
        at: DateTime<Utc>,
        confidence: LimitDataConfidence,
    ) {
        let registry = Registry::new(timers());
        let _session = testkit::fake_session(&registry, self.seed.machine_id, &["pilot_v1"], false);
        registry.observe_clock(self.seed.machine_id, at.timestamp_millis() as u64, at);
        canterlot_hub::grpc::Ingest::limits_report(
            &Ingest::new(self.pool.clone())
                .with_limits(self.config.clone())
                .with_registry(registry),
            self.seed.machine_id,
            LimitsReport {
                observations: vec![LimitObservation {
                    provider: "kimi".into(),
                    window: proto_window(window),
                    used_permille: used,
                    resets_at_ms: reset.timestamp_millis() as u64,
                    observed_machine_ms: at.timestamp_millis() as u64,
                    data_confidence: confidence.into(),
                    account: "owner".into(),
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    async fn assignment_time(&self, command: Uuid) -> DateTime<Utc> {
        sqlx::query_scalar("select created_at from quota_dispatch_assignments where command_id=$1")
            .bind(command)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn bind_kimi(&self, prefix: &str, now: DateTime<Utc>) {
        let owner = self.seed.owner_id;
        let key = LimitSourceKeyView {
            machine_id: self.seed.machine_id,
            harness: "pi".into(),
            group: ProviderGroupView::Prefix {
                prefix: prefix.into(),
            },
        };
        let action = LimitSourceAction::Pair {
            subscription: "kimi".into(),
            account: "owner".into(),
        };
        let revision = limit_sources::view(&self.pool, owner)
            .await
            .unwrap()
            .revision;
        let preview = limit_sources::preview(
            &self.pool,
            owner,
            &LimitSourcesPreviewBody {
                revision,
                key: key.clone(),
                action: action.clone(),
            },
        )
        .await
        .unwrap();
        assert!(preview.changed);
        let mut tx = self.pool.begin().await.unwrap();
        limit_sources::apply_in_tx(
            &mut tx,
            owner,
            &LimitSourcesPutBody {
                revision,
                preview_id: preview.preview_id,
                key,
                action,
            },
            now,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn state(&self) -> RefusalState {
        RefusalState {
            queue: queue(&self.pool, self.id()).await,
            resume: resume_pending(&self.pool, self.id()).await,
            pending_wakes: pending(&self.pool, "wake").await,
            wake_inputs: wake_texts(&self.pool, self.id()).await,
        }
    }

    async fn tick(&self, now: DateTime<Utc>) -> TickReport {
        let (dispatcher, _triggers) = Dispatcher::channel();
        Scheduler::new(self.pool.clone(), dispatcher, Default::default())
            .with_limits(Registry::new(timers()), self.config.clone())
            .tick(now)
            .await
            .unwrap()
    }

    async fn arm(
        &self,
        now: DateTime<Utc>,
    ) -> Result<crunch::ResumeAtResetOutcome, crunch::CrunchError> {
        crunch::resume_at_reset(
            &self.pool,
            self.seed.owner_id,
            self.id(),
            "one-shot",
            &self.config,
            now,
            Uuid::now_v7(),
        )
        .await
    }

    async fn change_model(&self, model: &str) {
        let settings = conversations::change_settings(
            &self.pool,
            self.seed.owner_id,
            self.id(),
            model,
            SettingsPatch {
                model: Some(model.into()),
                effort: None,
                permission_mode: None,
                instruction_profile: None,
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(settings.pending["model"], model);
    }

    async fn restart_without_continue(&self) -> executions::StartedExecution {
        for (state, outcome) in [
            (ExecutionState::Stopping, None),
            (ExecutionState::Stopped, Some("user_stop")),
        ] {
            executions::set_state(
                &self.pool,
                self.execution.execution_id,
                state,
                outcome,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        let resumed = executions::start_with_key(
            &self.pool,
            self.seed.owner_id,
            self.id(),
            "resume-without-continue",
            (true, false),
            Uuid::now_v7(),
            #[cfg(feature = "fault-injection")]
            &canterlot_hub::fault_injection::Faults::default(),
        )
        .await
        .unwrap();
        assert_ne!(resumed.execution_id, self.execution.execution_id);
        for state in [ExecutionState::Starting, ExecutionState::Running] {
            executions::set_state(
                &self.pool,
                resumed.execution_id,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
        resumed
    }

    async fn continue_and_claim(&self, input: Uuid) {
        control::continue_queue(
            &self.pool,
            self.seed.owner_id,
            self.id(),
            "owner-continue",
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        self.claim(self.dispatch().await, input).await;
    }
}

#[tokio::test]
async fn unmatched_kimi_deadline_stays_manual_after_poll_and_due_wake() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let prior = pi.state().await;
    assert!(prior.queue.0.is_empty() && prior.pending_wakes.is_empty());
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let refused = pi.state().await;
    let due = now + secs(1900);
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(10),
    )
    .await;
    let measured = pi.state().await;
    let tick = pi.tick(due).await;
    let final_state = pi.state().await;
    assert!(
        refused.manual_only() && measured.manual_only() && final_state.manual_only(),
        "unknown Kimi deadline must stay manual; prior={prior:?}; refusal={refused:?}; later measurement={measured:?}; tick={tick:?}; final={final_state:?}"
    );
    let shared_unknown: bool = sqlx::query_scalar(
        "select exists(select 1 from quota_episodes
          where owner_id=$1 and subscription='kimi' and state='active' and resets_at is null)",
    )
    .bind(pi.seed.owner_id)
    .fetch_one(&pi.pool)
    .await
    .unwrap();
    assert!(
        !shared_unknown,
        "the local refusal must not block other Kimi conversations"
    );
    let next = pi.submit("next", due).await;
    assert!(matches!(pi.dispatch().await, DispatchOutcome::Blocked(_)));
    pi.continue_and_claim(next).await;
}

#[tokio::test]
async fn unmatched_kimi_deadline_rejects_one_shot_after_poll() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, false).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let refused = pi.state().await;
    pi.observe(
        "kimi",
        Window::FiveHour,
        1000,
        now + secs(3600),
        now + secs(15),
    )
    .await;
    let measured = pi.state().await;
    let arm = pi.arm(now + secs(20)).await;
    let final_state = pi.state().await;
    assert!(
        matches!(arm, Err(crunch::CrunchError::InvalidState)) && final_state.manual_only(),
        "later measurement must not authorize one-shot; refusal={refused:?}; later measurement={measured:?}; arm={arm:?}; final={final_state:?}"
    );
}

#[tokio::test]
async fn same_label_opencode_deadline_cannot_time_independent_pi_go_refusal() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, GO, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let reset = now + secs(7200);
    pi.observe("opencode", Window::Weekly, 1000, reset, now - secs(10))
        .await;
    let prior = pi.state().await;
    pi.refuse(command, attempt, Window::Weekly, now).await;
    let refused = pi.state().await;
    assert!(
        refused.manual_only(),
        "independent Pi Go needs Continue despite matching OpenCode label; foreign reset={reset}; prior={prior:?}; refusal={refused:?}"
    );
}

async fn settings_keep_manual_stop(pool: PgPool, switch_back: bool) {
    let pi = Pi::new(pool, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let queued = pi.submit("queued-behind-refusal", now).await;
    let prior_dispatch = pi.dispatch().await;
    assert!(
        matches!(prior_dispatch, DispatchOutcome::Blocked(_)),
        "{prior_dispatch:?}"
    );
    let refused = pi.state().await;
    pi.observe(
        "opencode",
        Window::Weekly,
        120,
        now + secs(7200),
        now + secs(10),
    )
    .await;
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        now + secs(7200),
        now + secs(10),
    )
    .await;
    let measured = pi.state().await;
    pi.change_model(GO).await;
    let switched = pi.state().await;
    if switch_back {
        pi.change_model(KIMI).await;
    }
    let before_dispatch = pi.state().await;
    let outcome = pi.dispatch().await;
    let claimed = if matches!(outcome, DispatchOutcome::Dispatched { .. }) {
        Some(pi.claim(outcome.clone(), queued).await)
    } else {
        None
    };
    assert!(
        matches!(outcome, DispatchOutcome::Blocked(_)) && before_dispatch.manual_only(),
        "settings must preserve manual stop; switch_back={switch_back}; refusal={refused:?}; measured={measured:?}; Go={switched:?}; before dispatch={before_dispatch:?}; dispatch={outcome:?}; claimed={claimed:?}"
    );
    pi.continue_and_claim(queued).await;
}

#[tokio::test]
async fn kimi_to_go_cannot_dispatch_queued_input_before_continue() {
    settings_keep_manual_stop(canterlot_hub::testkit::db().await, false).await;
}

#[tokio::test]
async fn kimi_to_go_and_back_cannot_dispatch_queued_input_before_continue() {
    settings_keep_manual_stop(canterlot_hub::testkit::db().await, true).await;
}

#[tokio::test]
async fn confirmed_kimi_timing_still_wakes_on_unchanged_binding() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let reset = now + secs(7200);
    let (_, received) = pi.report_kimi(Window::FiveHour, 1000, reset, now).await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    assert!(received < dispatch);
    pi.refuse(command, attempt, Window::FiveHour, dispatch)
        .await;
    let refused = pi.state().await;
    assert!(refused.resume, "{refused:?}");
    assert!(
        matches!(refused.pending_wakes.as_slice(), [job] if job.run_at == reset + secs(20)),
        "{refused:?}"
    );
    let due = reset + secs(40);
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(5),
    )
    .await;
    let tick = pi.tick(due).await;
    let final_state = pi.state().await;
    assert_eq!(tick.fired, 1, "{tick:?}; {final_state:?}");
    assert_eq!(final_state.wake_inputs, vec![pi.config.default_resume_text]);
}

#[tokio::test]
async fn unpaused_kimi_to_go_dispatches_owner_input() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    pi.observe(
        "opencode",
        Window::Weekly,
        120,
        now + secs(7200),
        now - secs(10),
    )
    .await;
    let queued = pi.submit("unpaused", now).await;
    pi.change_model(GO).await;
    pi.claim(pi.dispatch().await, queued).await;
}

#[tokio::test]
async fn explicit_continue_rolls_back_and_preserves_independent_hold() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, false).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let queued = pi.submit("queued-behind-refusal", now).await;
    let before = pi.state().await;
    assert!(before.manual_only(), "{before:?}");

    let mut tx = pi.pool.begin().await.unwrap();
    let outcome = control::continue_queue_in_tx(&mut tx, pi.seed.owner_id, pi.id(), Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(outcome.removed, before.queue.0);
    tx.rollback().await.unwrap();
    assert_eq!(pi.state().await.queue, before.queue);
    assert!(matches!(pi.dispatch().await, DispatchOutcome::Blocked(_)));

    let independent = HoldReason::StorageLow;
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(pi.id())
        .bind(sqlx::types::Json([&independent]))
        .execute(&pi.pool)
        .await
        .unwrap();
    let outcome = control::continue_queue(
        &pi.pool,
        pi.seed.owner_id,
        pi.id(),
        "owner-continue",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.removed, before.queue.0);
    assert_eq!(holds(&pi.pool, pi.id()).await, vec![independent]);
    assert_eq!(inputs(&pi.pool, pi.id()).await, 2);
    assert!(wake_texts(&pi.pool, pi.id()).await.is_empty());

    sqlx::query("update queue_state set hold_reasons='[]' where conversation_id=$1")
        .bind(pi.id())
        .execute(&pi.pool)
        .await
        .unwrap();
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        now + secs(7200),
        now + secs(10),
    )
    .await;
    pi.claim(pi.dispatch().await, queued).await;
}

#[tokio::test]
async fn resume_without_continue_keeps_refusal() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let queued = pi.submit("queued-behind-refusal", now).await;
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        now + secs(7200),
        now + secs(10),
    )
    .await;
    pi.restart_without_continue().await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
    let outcome = pi.dispatch().await;
    assert!(
        matches!(&outcome, DispatchOutcome::Blocked(reasons) if reasons.iter().any(|reason| {
            matches!(reason, BlockReason::Paused(pauses) if pauses.iter().any(|pause| {
                matches!(pause, PauseReason::LimitReached { resets_at: None, .. })
            }))
        })),
        "{outcome:?}"
    );
    assert_eq!(inputs(&pi.pool, pi.id()).await, 2);
    assert_ne!(input, queued);
}

#[tokio::test]
async fn pending_weekly_wake_cannot_resume_after_manual_refusal() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;

    // Старое пробуждение уже было поставлено до нового отказа.
    let wake = Uuid::now_v7();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(wake)
    .bind(pi.seed.owner_id)
    .bind(pi.id())
    .bind(now + secs(30))
    .bind(json!({"provider":"kimi","window":"weekly","verified":true,"one_shot":true}))
    .bind(now)
    .execute(&pi.pool)
    .await
    .unwrap();
    set_resume_pending(&pi.pool, &[pi.id()]).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    assert!(!resume_pending(&pi.pool, pi.id()).await);
    assert!(matches!(
        pi.arm(now + secs(10)).await,
        Err(crunch::CrunchError::InvalidState)
    ));

    let tick = pi.tick(now + secs(60)).await;
    let state = pi.state().await;
    assert_eq!(tick.cancelled, 1, "{tick:?}; {state:?}");
    assert!(state.manual_only(), "{state:?}");
    let terminal: (String, Value) =
        sqlx::query_as("select state,result from scheduled_jobs where id=$1")
            .bind(wake)
            .fetch_one(&pi.pool)
            .await
            .unwrap();
    assert_eq!(terminal.0, "cancelled");
    assert_eq!(terminal.1["reason"], "stale_epoch");
}

async fn delayed_kimi_refusal(pool: PgPool, crunch: bool, late_receipt: bool) {
    let pi = Pi::new(pool, KIMI, crunch).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    // Отказ уже находится в очереди SJ. До передачи пакета опрос идёт по другому каналу.
    let refusal = pi.refusal_batch(command, attempt, Window::FiveHour, dispatch, 0);
    let reset = now + secs(7200);
    let poll_at = if late_receipt {
        now - secs(10)
    } else {
        DateTime::from_timestamp_millis(dispatch.timestamp_millis() + 1).unwrap()
    };
    let (observed, received) = pi.report_kimi(Window::FiveHour, 990, reset, poll_at).await;
    assert!(
        dispatch < received && (observed < dispatch) == late_receipt,
        "{dispatch} / {observed} / {received}"
    );
    pi.ingest_refusal(&refusal).await;
    let refused = pi.state().await;
    let arm = pi.arm(reset - secs(60)).await;
    let due = reset + secs(40);
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(5),
    )
    .await;
    let tick = pi.tick(due).await;
    let final_state = pi.state().await;
    assert!(
        refused.manual_only()
            && matches!(arm, Err(crunch::CrunchError::InvalidState))
            && final_state.manual_only(),
        "control poll overtook the refused SJ; dispatch={dispatch}; reading={observed}/{received};          crunch={crunch}; refusal={refused:?}; arm={arm:?}; tick={tick:?}; final={final_state:?}"
    );
    let queued = pi.submit("next", due).await;
    assert!(matches!(pi.dispatch().await, DispatchOutcome::Blocked(_)));
    pi.continue_and_claim(queued).await;
}

#[tokio::test]
async fn delayed_kimi_refusal_cannot_arm_automatic_wake() {
    delayed_kimi_refusal(canterlot_hub::testkit::db().await, true, false).await;
}

#[tokio::test]
async fn delayed_kimi_refusal_cannot_arm_one_shot() {
    delayed_kimi_refusal(canterlot_hub::testkit::db().await, false, false).await;
}

#[tokio::test]
async fn late_received_kimi_report_cannot_backdate_automatic_wake() {
    delayed_kimi_refusal(canterlot_hub::testkit::db().await, true, true).await;
}

async fn kimi_timing_before_dispatch(pool: PgPool, explicit: bool) {
    let pi = Pi::new(pool, KIMI, true).await;
    let now = start();
    if explicit {
        pi.bind_kimi("kimi-coding", now).await;
    }
    let reset = now + secs(7200);
    let (observed, received) = pi.report_kimi(Window::FiveHour, 990, reset, now).await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    assert!(
        observed <= received && received < dispatch,
        "{observed} / {received} / {dispatch}"
    );
    pi.refuse(command, attempt, Window::FiveHour, dispatch)
        .await;
    let refused = pi.state().await;
    assert!(
        refused.resume
            && matches!(refused.pending_wakes.as_slice(), [job] if job.run_at == reset + secs(20)),
        "prior native Kimi report must authorize wake; explicit={explicit};          reading={observed}/{received}; dispatch={dispatch}; refusal={refused:?}"
    );
    let due = reset + secs(40);
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(5),
    )
    .await;
    let tick = pi.tick(due).await;
    assert_eq!(tick.fired, 1, "{tick:?}");
    assert_eq!(
        wake_texts(&pi.pool, pi.id()).await,
        vec![pi.config.default_resume_text]
    );
}

#[tokio::test]
async fn prior_auto_native_kimi_report_authorizes_timed_wake() {
    kimi_timing_before_dispatch(canterlot_hub::testkit::db().await, false).await;
}

#[tokio::test]
async fn prior_explicit_native_kimi_report_authorizes_timed_wake() {
    kimi_timing_before_dispatch(canterlot_hub::testkit::db().await, true).await;
}

#[tokio::test]
async fn unrelated_explicit_kimi_mapping_does_not_authorize_timing() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, GO, true).await;
    let now = start();
    pi.bind_kimi("opencode-go", now).await;
    let reset = now + secs(7200);
    let (_, received) = pi.report_kimi(Window::FiveHour, 990, reset, now).await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    assert!(received < dispatch);
    pi.refuse(command, attempt, Window::FiveHour, dispatch)
        .await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

#[tokio::test]
async fn exhausted_monthly_kimi_window_owns_the_wake() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let monthly = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 990, now + secs(3600), now)
        .await;
    pi.report_kimi(Window::Monthly, 1000, monthly, start())
        .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, start()).await;
    let refused = pi.state().await;
    let due = monthly + secs(40);
    pi.observe(
        "kimi",
        Window::Monthly,
        1000,
        due + secs(86400),
        due - secs(10),
    )
    .await;
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(5),
    )
    .await;
    let tick = pi.tick(due).await;
    let still_exhausted = pi.state().await;
    assert!(
        matches!(refused.pending_wakes.as_slice(), [job]
            if job.run_at == monthly + secs(20) && job.payload["window"] == "monthly")
            && tick.retried == 1
            && still_exhausted.wake_inputs.is_empty(),
        "only the exhausted monthly window can verify this wake;          refusal={refused:?}; tick={tick:?}; exhausted={still_exhausted:?}"
    );
    let next_due = tick.next_due.expect("monthly wake was delayed");
    pi.observe(
        "kimi",
        Window::Monthly,
        120,
        next_due + secs(86400),
        next_due - secs(5),
    )
    .await;
    assert_eq!(pi.tick(next_due).await.fired, 1);
    assert_eq!(
        wake_texts(&pi.pool, pi.id()).await,
        vec![pi.config.default_resume_text]
    );
}

#[tokio::test]
async fn unsupported_kimi_weekly_refusal_remains_manual() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    pi.report_kimi(Window::Monthly, 1000, now + secs(7200), now)
        .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    // Pi сопоставляет текст «weekly limit» недельному окну, которого в Kimi нет.
    pi.refuse(command, attempt, Window::Weekly, start()).await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

#[tokio::test]
async fn valid_epoch_wake_releases_its_hold_without_releasing_manual_refusal_or_blocking_peer() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let due = now + secs(7200);
    let sibling_id =
        testkit::seed_conversation(&pi.pool, pi.seed.owner_id, pi.seed.machine_id).await;
    let sibling = Pi::for_conversation(
        pi.pool.clone(),
        testkit::Seed {
            owner_id: pi.seed.owner_id,
            machine_id: pi.seed.machine_id,
            conversation_id: sibling_id,
        },
        KIMI,
        true,
    )
    .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;

    let reset = due - secs(40);
    let wake = Uuid::now_v7();
    let mut tx = pi.pool.begin().await.unwrap();
    sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
        .bind(pi.id())
        .bind(sqlx::types::Json([quota_hold("kimi", "monthly", reset)]))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into scheduled_jobs
           (id,kind,owner_id,conversation_id,run_at,state,payload,created_at,updated_at)
         values($1,'wake',$2,$3,$4,'pending',$5,$6,$6)",
    )
    .bind(wake)
    .bind(pi.seed.owner_id)
    .bind(pi.id())
    .bind(reset + secs(20))
    .bind(
        json!({"provider":"kimi","window":"monthly","hold_key":"quota:kimi:monthly",
                 "resets_at":reset,"one_shot":true}),
    )
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    canterlot_hub::quota_store::record_wake_epoch_in_tx(
        &mut tx,
        pi.seed.owner_id,
        pi.id(),
        wake,
        "quota:kimi:monthly",
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    set_resume_pending(&pi.pool, &[pi.id()]).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let paused = pi.state().await;
    assert!(
        paused
            .queue
            .1
            .contains(&quota_hold("kimi", "monthly", reset)),
        "{paused:?}"
    );

    let bystander = sibling.submit("independent", now).await;
    sibling.claim(sibling.dispatch().await, bystander).await;
    pi.observe(
        "kimi",
        Window::Monthly,
        120,
        due + secs(86400),
        due - secs(10),
    )
    .await;
    let tick = pi.tick(due).await;
    let terminal: (String, Value) =
        sqlx::query_as("select state,result from scheduled_jobs where id=$1")
            .bind(wake)
            .fetch_one(&pi.pool)
            .await
            .unwrap();
    let still_paused = pi.state().await;
    assert_eq!(tick.fired, 1, "{tick:?}; {terminal:?}");
    assert_eq!(terminal.1["skipped"], "manual_pi_refusal");
    assert!(still_paused.manual_only(), "{still_paused:?}");
    assert!(still_paused.queue.1.is_empty(), "{still_paused:?}");
}

async fn binding_edit_during_delayed_refusal(pool: PgPool, model: &str, prefix: &str) {
    let pi = Pi::new(pool, model, true).await;
    let sibling_id =
        testkit::seed_conversation(&pi.pool, pi.seed.owner_id, pi.seed.machine_id).await;
    let sibling = Pi::for_conversation(
        pi.pool.clone(),
        testkit::Seed {
            owner_id: pi.seed.owner_id,
            machine_id: pi.seed.machine_id,
            conversation_id: sibling_id,
        },
        KIMI,
        true,
    )
    .await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, now, 0);
    pi.bind_kimi(prefix, now).await;
    let queued = pi.submit("after-binding-edit", now).await;
    let sibling_before = sibling.state().await;
    assert_eq!(
        pi.ingest(&batch).await,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    let refused = pi.state().await;
    let arm = pi.arm(now + secs(10)).await;
    let dispatch = pi.dispatch().await;
    let premature_claim = if matches!(dispatch, DispatchOutcome::Dispatched { .. }) {
        Some(pi.claim(dispatch.clone(), queued).await)
    } else {
        None
    };
    assert!(
        refused.manual_only()
            && matches!(arm, Err(crunch::CrunchError::InvalidState))
            && matches!(dispatch, DispatchOutcome::Blocked(_)),
        "delayed current turn must stop locally after binding edit;          prefix={prefix}; refusal={refused:?}; arm={arm:?}; dispatch={dispatch:?};          premature_claim={premature_claim:?}"
    );
    let sibling_after = sibling.state().await;
    assert_eq!(sibling_before.queue, sibling_after.queue);
    assert!(!sibling_after.resume && sibling_after.pending_wakes.is_empty());
    let bystander = sibling.submit("independent", now).await;
    sibling.claim(sibling.dispatch().await, bystander).await;
    let shared: i64 = sqlx::query_scalar("select count(*) from quota_episodes where owner_id=$1")
        .bind(pi.seed.owner_id)
        .fetch_one(&pi.pool)
        .await
        .unwrap();
    assert_eq!(shared, 0, "the stale binding cannot write a shared episode");
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        now + secs(7200),
        now + secs(15),
    )
    .await;
    pi.continue_and_claim(queued).await;
}

#[tokio::test]
async fn in_flight_refusal_survives_explicit_own_pair_edit() {
    binding_edit_during_delayed_refusal(canterlot_hub::testkit::db().await, KIMI, "kimi-coding")
        .await;
}

#[tokio::test]
async fn in_flight_refusal_survives_actual_quota_target_edit() {
    binding_edit_during_delayed_refusal(canterlot_hub::testkit::db().await, GO, "opencode-go")
        .await;
}

async fn deduplicated_projection(
    pi: &Pi,
    window: Window,
    used: u32,
    reset: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let old = now - secs(90);
    let renewed = now - secs(30);
    let initial = pi.report_kimi(window, used, reset, old).await;
    pi.publish_kimi(window, used, reset, renewed, LimitDataConfidence::Exact)
        .await;
    let (snapshot_count, snapshot_time): (i64, DateTime<Utc>) = sqlx::query_as(
        "select count(*),min(observed_at) from limit_snapshots
           where provider='kimi' and account='owner' and window_kind=$1 and resets_at=$2",
    )
    .bind(window.as_str())
    .bind(reset)
    .fetch_one(&pi.pool)
    .await
    .unwrap();
    let (projected, updated_at, exact): (DateTime<Utc>, DateTime<Utc>, bool) = sqlx::query_as(
        "select case $1 when 'monthly' then monthly_observed_at else five_hour_observed_at end,
                updated_at, data_confidence='exact'
           from provider_limits where provider='kimi' and account='owner'",
    )
    .bind(window.as_str())
    .fetch_one(&pi.pool)
    .await
    .unwrap();
    assert_eq!((snapshot_count, snapshot_time), (1, initial.0));
    assert_eq!(snapshot_time, old);
    assert_eq!(projected, renewed);
    assert!(exact);
    (projected, updated_at)
}

async fn fresh_deduplicated_kimi_reset(pool: PgPool, window: Window) {
    let mut pi = Pi::new(pool, KIMI, true).await;
    pi.config.stale_after = Duration::from_secs(60);
    let now = start();
    let reset = now + secs(7200);
    let used = if window == Window::Monthly { 1000 } else { 990 };
    let (observed, received) = deduplicated_projection(&pi, window, used, reset, now).await;
    if window == Window::Monthly {
        pi.report_kimi(Window::FiveHour, 990, now + secs(3600), now)
            .await;
    }
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    assert!(received < dispatch);
    pi.refuse(command, attempt, Window::FiveHour, dispatch)
        .await;
    let state = pi.state().await;
    assert!(
        matches!(state.pending_wakes.as_slice(), [job]
            if job.run_at == reset + secs(20) && job.payload["window"] == window.as_str()),
        "fresh deduplicated native projection must time the correct window;          window={window:?}; projected={observed}; projected receipt={received};          dispatch={dispatch}; refusal={state:?}"
    );
}

#[tokio::test]
async fn deduplicated_five_hour_projection_preserves_prior_reset() {
    fresh_deduplicated_kimi_reset(canterlot_hub::testkit::db().await, Window::FiveHour).await;
}

#[tokio::test]
async fn deduplicated_exhausted_monthly_projection_takes_priority() {
    fresh_deduplicated_kimi_reset(canterlot_hub::testkit::db().await, Window::Monthly).await;
}

#[tokio::test]
async fn identical_refresh_after_dispatch_cannot_revalidate_old_snapshot() {
    let mut pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    pi.config.stale_after = Duration::from_secs(60);
    let now = start();
    let reset = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 990, reset, now - secs(90))
        .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, now, 0);
    let dispatch = pi.assignment_time(command).await;
    let (_, received) = deduplicated_projection(&pi, Window::FiveHour, 990, reset, now).await;
    assert!(dispatch < received);
    pi.ingest_refusal(&batch).await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

async fn old_refusal_cannot_pause_new_input(pool: PgPool, replace_execution: bool) {
    let pi = Pi::new(pool, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let mut batch = pi.refusal_batch(command, attempt, Window::FiveHour, now, 0);
    let mut late = batch.records.remove(2);
    batch.records[2].seq = 3;
    assert_eq!(
        pi.ingest(&batch).await,
        IngestOutcome::Committed { up_to_seq: 3 }
    );
    if replace_execution {
        pi.restart_without_continue().await;
    }
    let next = pi.submit("next", now).await;
    let new_assignment = pi.claim(pi.dispatch().await, next).await;
    let before = pi.state().await;
    pi.bind_kimi("kimi-coding", now).await;
    late.seq = 4;
    batch.records = vec![late];
    assert_eq!(
        pi.ingest(&batch).await,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    let after = pi.state().await;
    assert_eq!(after.queue, before.queue, "{new_assignment:?}; {after:?}");
    assert!(!after.resume && after.pending_wakes.is_empty());
    assert!(
        events_of(&pi.pool, pi.id(), "limit_reached")
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn stale_execution_refusal_cannot_pause_new_input() {
    old_refusal_cannot_pause_new_input(canterlot_hub::testkit::db().await, true).await;
}

#[tokio::test]
async fn resolved_command_refusal_cannot_pause_new_input() {
    old_refusal_cannot_pause_new_input(canterlot_hub::testkit::db().await, false).await;
}

#[tokio::test]
async fn wrong_pi_account_cannot_pause_current_turn_after_binding_edit() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let mut batch = pi.refusal_batch(command, attempt, Window::FiveHour, now, 0);
    let Some(Body::LimitReached(fact)) = batch.records[2].body.as_mut().unwrap().body.as_mut()
    else {
        panic!("fixture must emit a quota refusal");
    };
    fact.account = "unrelated".into();
    pi.bind_kimi("kimi-coding", now).await;
    assert_eq!(
        pi.ingest(&batch).await,
        IngestOutcome::Committed { up_to_seq: 4 }
    );
    assert!(
        events_of(&pi.pool, pi.id(), "limit_reached")
            .await
            .is_empty()
    );
    let next = pi.submit("next", now).await;
    pi.claim(pi.dispatch().await, next).await;
}

#[tokio::test]
async fn stale_exact_kimi_report_cannot_time_refusal() {
    let mut pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    pi.config.stale_after = Duration::from_secs(60);
    let now = start();
    pi.report_kimi(Window::FiveHour, 990, now + secs(7200), now - secs(90))
        .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

#[tokio::test]
async fn estimated_identical_kimi_refresh_cannot_time_refusal() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let reset = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 990, reset, now - secs(90))
        .await;
    pi.publish_kimi(
        Window::FiveHour,
        990,
        reset,
        now - secs(30),
        LimitDataConfidence::Estimated,
    )
    .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

#[tokio::test]
async fn identical_kimi_session_observation_cannot_refresh_poll_provenance() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let reset = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 990, reset, now - secs(90))
        .await;
    let mut tx = pi.pool.begin().await.unwrap();
    limits::record_observation_in_tx(
        &mut tx,
        pi.seed.owner_id,
        &Observation {
            provider: "kimi".into(),
            account: "owner".into(),
            window: Window::FiveHour,
            used_permille: 990,
            resets_at: Some(reset),
            observed_at: now - secs(30),
            source: ObservationSource::Session,
            data_confidence: DataConfidence::Exact,
            machine_id: pi.seed.machine_id,
            execution_id: Some(pi.execution.execution_id),
        },
        now,
        &pi.config,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    pi.refuse(command, attempt, Window::FiveHour, now).await;
    let state = pi.state().await;
    assert!(state.manual_only(), "{state:?}");
}

async fn delayed_kimi_with_monthly_update(pool: PgPool, crunch: bool, recovered: bool) {
    let pi = Pi::new(pool, KIMI, crunch).await;
    let now = start();
    let five_hour = now + secs(3600);
    let monthly = now + secs(7200);
    if recovered {
        pi.report_kimi(Window::Monthly, 1000, monthly, now).await;
        pi.report_kimi(Window::FiveHour, 990, five_hour, start())
            .await;
    } else {
        pi.report_kimi(Window::FiveHour, 990, five_hour, now).await;
        pi.report_kimi(Window::Monthly, 1000, monthly, start())
            .await;
    }
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    let written = kimi_poll_writes(&pi).await;
    assert!(matches!(written, (Some(five), Some(month)) if five < dispatch && month < dispatch));
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, dispatch, 0);
    let fresh_usage = if recovered { 120 } else { 1000 };
    let fresh_reset = if recovered {
        monthly + secs(86400)
    } else {
        monthly
    };
    // Отказ уже находится в очереди SJ. Управляющий канал меняет только месячное окно.
    let now = DateTime::from_timestamp_millis(dispatch.timestamp_millis() + 1).unwrap();
    pi.publish_kimi(
        Window::Monthly,
        fresh_usage,
        fresh_reset,
        now,
        LimitDataConfidence::Exact,
    )
    .await;
    let updated = kimi_poll_writes(&pi).await;
    assert_eq!(updated.0, written.0);
    assert!(updated.1.is_some_and(|at| at > dispatch));
    pi.ingest_refusal(&batch).await;
    let refused = pi.state().await;
    let arm = pi.arm(five_hour - secs(60)).await;
    let due = five_hour + secs(40);
    pi.observe(
        "kimi",
        Window::FiveHour,
        120,
        due + secs(18000),
        due - secs(5),
    )
    .await;
    let tick = pi.tick(due).await;
    let early = pi.state().await;
    assert!(
        refused.manual_only()
            && matches!(arm, Err(crunch::CrunchError::InvalidState))
            && early.manual_only(),
        "later monthly report must not authorize an earlier five-hour wake;          recovered={recovered}; crunch={crunch}; five_hour={five_hour}; monthly={monthly};          refusal={refused:?}; arm={arm:?}; early tick={tick:?}; early state={early:?}"
    );
}

async fn kimi_poll_writes(pi: &Pi) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    sqlx::query_as(
        "select kimi_five_hour_exact_poll_written_at,kimi_monthly_exact_poll_written_at
           from provider_limits where provider='kimi' and account='owner'",
    )
    .fetch_one(&pi.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn monthly_exhaustion_after_dispatch_cannot_shorten_crunch_wake() {
    delayed_kimi_with_monthly_update(canterlot_hub::testkit::db().await, true, false).await;
}

#[tokio::test]
async fn monthly_recovery_after_dispatch_cannot_shorten_crunch_wake() {
    delayed_kimi_with_monthly_update(canterlot_hub::testkit::db().await, true, true).await;
}

#[tokio::test]
async fn monthly_exhaustion_after_dispatch_cannot_shorten_one_shot() {
    delayed_kimi_with_monthly_update(canterlot_hub::testkit::db().await, false, false).await;
}

#[tokio::test]
async fn monthly_recovery_after_dispatch_cannot_shorten_one_shot() {
    delayed_kimi_with_monthly_update(canterlot_hub::testkit::db().await, false, true).await;
}

#[tokio::test]
async fn healthy_monthly_partial_refresh_preserves_proven_five_hour_timer() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let five_hour = now + secs(3600);
    let monthly = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 990, five_hour, now).await;
    pi.report_kimi(Window::Monthly, 220, monthly, start()).await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    let written = kimi_poll_writes(&pi).await;
    assert!(matches!(written, (Some(five), Some(month)) if five < dispatch && month < dispatch));
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, dispatch, 0);
    let now = DateTime::from_timestamp_millis(dispatch.timestamp_millis() + 1).unwrap();
    pi.report_kimi(Window::Monthly, 240, monthly + secs(86400), now)
        .await;
    let updated = kimi_poll_writes(&pi).await;
    assert_eq!(updated.0, written.0);
    assert!(updated.1.is_some_and(|at| at > dispatch));
    pi.ingest_refusal(&batch).await;
    let state = pi.state().await;
    assert!(
        matches!(state.pending_wakes.as_slice(), [job]
            if job.run_at == five_hour + secs(20) && job.payload["window"] == "five_hour"),
        "a healthy competing window does not control timing; {state:?}"
    );
}

#[tokio::test]
async fn dispatch_between_partial_polls_preserves_proven_monthly_timer() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let monthly = now + secs(7200);
    pi.report_kimi(Window::Monthly, 1000, monthly, now).await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    let written = kimi_poll_writes(&pi).await;
    assert!(matches!(written, (None, Some(month)) if month < dispatch));
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, dispatch, 0);
    let now = DateTime::from_timestamp_millis(dispatch.timestamp_millis() + 1).unwrap();
    pi.report_kimi(Window::FiveHour, 120, now + secs(3600), now)
        .await;
    let updated = kimi_poll_writes(&pi).await;
    assert_eq!(updated.1, written.1);
    assert!(updated.0.is_some_and(|at| at > dispatch));
    pi.ingest_refusal(&batch).await;
    let state = pi.state().await;
    assert!(
        matches!(state.pending_wakes.as_slice(), [job]
            if job.run_at == monthly + secs(20) && job.payload["window"] == "monthly"),
        "an unrelated partial poll cannot displace the proven monthly reset; {state:?}"
    );
}

#[tokio::test]
async fn noncontrolling_exhausted_window_recovery_keeps_prior_monthly_timer() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, true).await;
    let now = start();
    let monthly = now + secs(7200);
    pi.report_kimi(Window::FiveHour, 1000, now + secs(3600), now)
        .await;
    pi.report_kimi(Window::Monthly, 1000, monthly, start())
        .await;
    let input = pi.submit("first", now).await;
    let (command, attempt) = pi.claim(pi.dispatch().await, input).await;
    let dispatch = pi.assignment_time(command).await;
    let batch = pi.refusal_batch(command, attempt, Window::FiveHour, dispatch, 0);
    let at = DateTime::from_timestamp_millis(dispatch.timestamp_millis() + 1).unwrap();
    pi.report_kimi(Window::FiveHour, 120, at + secs(3600), at)
        .await;
    pi.ingest_refusal(&batch).await;
    let state = pi.state().await;
    assert!(
        matches!(state.pending_wakes.as_slice(), [job]
            if job.run_at == monthly + secs(20) && job.payload["window"] == "monthly"),
        "recovery of the shorter exhausted window must not obscure the monthly reset; {state:?}"
    );
}

#[tokio::test]
async fn manual_pi_projection_tracks_marker_only_changes_and_continue() {
    let pi = Pi::new(canterlot_hub::testkit::db().await, KIMI, false).await;
    let now = start();
    let input = pi.submit("projection", now).await;
    let (command, _) = pi.claim(pi.dispatch().await, input).await;
    let snapshot = || async {
        let snapshot =
            canterlot_hub::snapshot::conversation(&pi.pool, pi.seed.owner_id, pi.id(), 10)
                .await
                .unwrap()
                .unwrap();
        serde_json::to_value(snapshot.data.queue).unwrap()
    };
    let queue_events = || events_of(&pi.pool, pi.id(), "queue_state_changed");
    let refuse = async |window: Window, resets_at_ms, input_command_id| {
        let mut tx = pi.pool.begin().await.unwrap();
        limits::on_limit_reached_in_tx(
            &mut tx,
            pi.seed.owner_id,
            &ExecutionRef {
                execution_id: pi.execution.execution_id,
                conversation_id: pi.id(),
                machine_id: pi.seed.machine_id,
            },
            &LimitReached {
                provider: "pi".into(),
                window: proto_window(window),
                resets_at_ms,
                input_command_id,
                ..Default::default()
            },
            &pi.config,
            now,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    refuse(
        Window::Weekly,
        (now + secs(7200)).timestamp_millis() as u64,
        String::new(),
    )
    .await;
    refuse(Window::FiveHour, 0, String::new()).await;
    let untagged = snapshot().await;
    assert_eq!(
        untagged["pause_reasons"],
        json!([
            {"reason":"limit_reached","provider":"pi","window":"weekly","resets_at":(now + secs(7200)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)},
            {"reason":"limit_reached","provider":"pi","window":"five_hour"}
        ])
    );
    let old_events = queue_events().await;
    let old_event = old_events.last().unwrap();
    let batch = JournalRecords {
        journal_id: Uuid::now_v7().to_string(),
        records: [
            Body::JournalOpened(JournalOpened {
                execution_id: pi.execution.execution_id.to_string(),
                generation: pi.execution.generation as u64,
                supervisor_protocol_version: 1,
            }),
            Body::RequestOpened(canterlot_proto::worker::v1::RequestOpened {
                execution_id: pi.execution.execution_id.to_string(),
                generation: pi.execution.generation as u64,
                kind: "question".into(),
                request_id: "synthetic-question".into(),
                payload_json: Vec::new(),
            }),
        ]
        .into_iter()
        .zip(1..)
        .map(|(body, seq)| JournalRecord {
            seq,
            body: Some(RecordBody { body: Some(body) }),
        })
        .collect(),
    };
    refuse(Window::FiveHour, 0, command.to_string()).await;
    let tagged = snapshot().await;
    let tagged_events = queue_events().await;
    for key in [
        "pause_reasons",
        "run_slot",
        "hold_reasons",
        "auto_resume_arm_revision",
        "auto_resume_cancel_revision",
    ] {
        assert_eq!(tagged[key], untagged[key], "{key}");
        assert_eq!(tagged_events.last().unwrap()[key], old_event[key], "{key}");
    }
    refuse(Window::FiveHour, 0, command.to_string()).await;
    assert_eq!(queue_events().await, tagged_events);
    assert_eq!(
        Ingest::new(pi.pool.clone())
            .apply_batch(
                pi.seed.machine_id,
                &pi.seed.credential_digest(),
                JournalKind::Sj,
                &batch
            )
            .await
            .unwrap(),
        IngestOutcome::Committed { up_to_seq: 2 }
    );
    let request_events = queue_events().await;
    let request_event = request_events.last().unwrap();
    assert_eq!(request_events.len(), tagged_events.len() + 1);
    assert!(
        request_event["hold_reasons"]
            .as_array()
            .unwrap()
            .contains(&serde_json::to_value(HoldReason::AwaitingUserRequest).unwrap())
    );

    let mut tx = pi.pool.begin().await.unwrap();
    control::continue_queue_in_tx(&mut tx, pi.seed.owner_id, pi.id(), Uuid::now_v7())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let rolled_back = snapshot().await;
    assert_eq!(queue_events().await, request_events);
    control::continue_queue(
        &pi.pool,
        pi.seed.owner_id,
        pi.id(),
        "projection-continue",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let continued = snapshot().await;
    let continued_events = queue_events().await;
    assert_eq!(continued["pause_reasons"], json!([]));
    assert_eq!(continued_events.len(), request_events.len() + 1);
    assert_eq!(
        continued_events.last().unwrap()["hold_reasons"],
        request_event["hold_reasons"]
    );

    let manual = json!([{"index":1,"scope":"conversation"}]);
    assert_eq!(
        [
            untagged["manual_pi_pauses"].clone(),
            old_event["manual_pi_pauses"].clone(),
            tagged["manual_pi_pauses"].clone(),
            tagged_events.last().unwrap()["manual_pi_pauses"].clone(),
            request_event["manual_pi_pauses"].clone(),
            rolled_back["manual_pi_pauses"].clone(),
            continued["manual_pi_pauses"].clone(),
            continued_events.last().unwrap()["manual_pi_pauses"].clone()
        ],
        [
            json!([]),
            json!([]),
            manual.clone(),
            manual.clone(),
            manual.clone(),
            manual,
            json!([]),
            json!([])
        ]
    );
    assert_eq!(tagged_events.len(), old_events.len() + 1);
}
