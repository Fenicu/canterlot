use super::*;

use crate::config::LimitsConfig;
use crate::go_policy::{NamedPolicyOrigin, NamedTurnContext, PolicyNamedAuthority};
use crate::go_sources::{
    self, GoAccountPermissionsBody, GoConversionConfirmBody, GoConversionKind,
    GoConversionPreviewBody,
};
use crate::quota_lifecycle::{self, SnapshotReject};
use crate::session_tools::go_selection::{AccountIntent, Actor};

mod trial_replacement;

const INDEPENDENT: &str = "go-independent";
const DELEGATE: Actor = Actor::Delegate {
    can_request_approval: false,
};

#[derive(Clone, Copy)]
struct Source {
    account: &'static str,
    profile: Uuid,
    revision: Uuid,
}

const ORIGINAL: Source = Source {
    account: ACCOUNT,
    profile: PROFILE,
    revision: REV_A,
};

impl Source {
    fn fresh(account: &'static str) -> Self {
        Self {
            account,
            profile: Uuid::now_v7(),
            revision: Uuid::now_v7(),
        }
    }
}

struct Scenario {
    pool: PgPool,
    owner: Uuid,
    primary: Uuid,
    other: Uuid,
    independent: Source,
    clock: DateTime<Utc>,
}

async fn db_now(conn: &mut sqlx::PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(conn)
        .await
}

impl Scenario {
    fn time(&self, seconds: i64) -> DateTime<Utc> {
        self.clock + ChronoDuration::seconds(seconds)
    }

    async fn report(
        &self,
        machine: Uuid,
        previous: &[&str],
        sources: &[Source],
        seconds: i64,
    ) -> TestResult {
        let report = GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: sources
                .iter()
                .map(|s| GoSourceDeclaration {
                    account: s.account.into(),
                    profile_id: s.profile.to_string(),
                    binding_revision: s.revision.to_string(),
                    source_state: GoSourceState::Ready as i32,
                })
                .collect(),
            launches: sources
                .iter()
                .map(|s| GoLaunchDeclaration {
                    harness: "opencode".into(),
                    account: s.account.into(),
                    profile_id: s.profile.to_string(),
                    binding_revision: s.revision.to_string(),
                    catalog_state: GoCatalogState::Ready as i32,
                    models: vec![MODEL_PAID.into()],
                    model_details: vec![canterlot_proto::worker::v1::GoLaunchModel {
                        model: MODEL_PAID.into(),
                        efforts: vec!["medium".into()],
                        default_effort: "medium".into(),
                    }],
                })
                .collect(),
        };
        self.apply_report(machine, previous, &report, seconds).await
    }

    async fn apply_report(
        &self,
        machine: Uuid,
        previous: &[&str],
        report: &GoDeclarations,
        seconds: i64,
    ) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        crate::conversations::lock_owner(&mut tx, self.owner).await?;
        let outcome = go_declarations::apply_report_declarations_in_tx(
            &mut tx,
            self.owner,
            machine,
            CONNECTION,
            RESTORE,
            true,
            Some(report),
            self.time(seconds),
        )
        .await?;
        if report.sources.is_empty() {
            assert!(matches!(outcome, DeclarationOutcome::Cleared));
        } else {
            assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
        }
        let previous = previous
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        go_usage::reconcile_declared_sources_in_tx(
            &mut tx,
            self.owner,
            machine,
            &previous,
            self.time(seconds),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn start_poll(
        &self,
        machine: Uuid,
        source: Source,
        started: DateTime<Utc>,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let connection = AuthenticatedConnection {
            machine_id: machine,
            connection_id: CONNECTION,
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let start = go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: self.owner,
                account: source.account.into(),
                connection,
                restore_generation: RESTORE,
                reply_deadline: started + ChronoDuration::seconds(30),
            },
            started,
        )
        .await?;
        let PollStart::Started(started) = start else {
            panic!("expected poll for {}: {start:?}", source.account);
        };
        assert_eq!(started.request.profile_id, source.profile);
        assert_eq!(started.request.binding_revision, source.revision);
        tx.commit().await?;

        Ok(started.request.attempt)
    }

    async fn poll(&self, machine: Uuid, source: Source, seconds: i64, percent: u32) -> TestResult {
        let attempt = self.start_poll(machine, source, self.time(seconds)).await?;
        self.publish_poll(machine, source, attempt, percent, Some(seconds))
            .await
    }

    async fn poll_current(&self, machine: Uuid, source: Source, percent: u32) -> TestResult {
        // Запрашиваем новый замер по тем же часам БД, что и при допуске хода.
        let mut tx = crate::db::begin(&self.pool).await?;
        let requested = db_now(&mut tx).await?;
        let demand =
            go_usage::request_poll_in_tx(&mut tx, self.owner, source.account, requested).await?;
        assert!(demand.pending_refresh && demand.active_attempt.is_none());
        tx.commit().await?;
        let started = db_now(&mut *self.pool.acquire().await?).await?;
        assert!(
            demand.next_due_at.is_none_or(|due| due <= started),
            "{demand:?}"
        );
        let attempt = self.start_poll(machine, source, started).await?;
        self.publish_poll(machine, source, attempt, percent, None)
            .await?;
        let mut conn = self.pool.acquire().await?;
        let now = db_now(&mut conn).await?;
        let current = quota_lifecycle::current_go_snapshot_in_tx(
            &mut conn,
            self.owner,
            source.account,
            now,
            Duration::from_secs(300),
        )
        .await?
        .expect("successful post-activation measurement");
        assert_eq!(current.snapshot.profile_id, source.profile);
        assert!(
            go_usage::has_current_named_provenance_in_tx(
                &mut conn,
                self.owner,
                source.account,
                current.snapshot.attempt,
            )
            .await?
        );
        assert_eq!(current.snapshot.attempt, attempt);
        Ok(())
    }

    async fn publish_poll(
        &self,
        machine: Uuid,
        source: Source,
        attempt: u64,
        percent: u32,
        historical_seconds: Option<i64>,
    ) -> TestResult {
        let connection = AuthenticatedConnection {
            machine_id: machine,
            connection_id: CONNECTION,
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let (fetched, received, origin) = match historical_seconds {
            Some(seconds) => (self.time(seconds + 1), self.time(seconds + 2), self.clock),
            None => {
                let now = db_now(&mut tx).await?;
                (now, now, now)
            }
        };
        let window = |percent: u32, reset_seconds: i64| {
            let reset = origin + ChronoDuration::seconds(reset_seconds);
            GoUsagePollWindow {
                status: GoUsageWindowStatus::Ok as i32,
                percent: Some(percent),
                resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive timestamp"),
                resets_at_nanos: reset.timestamp_subsec_nanos(),
            }
        };
        let reply = GoUsagePollResult {
            account: source.account.into(),
            profile_id: source.profile.to_string(),
            binding_revision: source.revision.to_string(),
            attempt,
            restore_generation: RESTORE.to_string(),
            connection_id: CONNECTION.to_string(),
            success: Some(GoUsagePollSuccess {
                fetched_at_ms: u64::try_from(fetched.timestamp_millis())?,
                // Пятичасовое окно сбрасывается до конца обычного хода.
                rolling: Some(window(percent, 1_800)),
                weekly: Some(window(40, 518_400)),
                monthly: Some(window(20, 1_728_000)),
            }),
            failure: None,
        };
        let result = go_usage::record_reply_in_tx(
            &mut tx,
            PollReplyTrust {
                owner_id: self.owner,
                connection,
                restore_generation: RESTORE,
                hub_received_at: received,
                // После подтверждения нужен немедленный замер. Запрос опроса
                // сам по себе не сокращает интервал, заданный предыдущим ответом.
                next_due_at: received,
            },
            &reply,
        )
        .await?;
        assert!(
            matches!(result, RecordedPollReply::Published { .. }),
            "{result:?}"
        );
        tx.commit().await?;
        Ok(())
    }

    async fn confirm(&self, machine: Uuid, account: &str) -> TestResult {
        let now = Utc::now();
        let preview = self.preview(machine, account, now).await?;
        self.confirm_preview(preview, now).await
    }

    async fn preview(
        &self,
        machine: Uuid,
        account: &str,
        now: DateTime<Utc>,
    ) -> Result<go_sources::GoConversionPreviewView, go_sources::GoSourcesError> {
        go_sources::preview_conversion(
            &self.pool,
            self.owner,
            &GoConversionPreviewBody {
                kind: GoConversionKind::Fresh,
                account: account.into(),
                polling_machine_id: machine,
                legacy_scopes: vec![],
            },
            now,
            &LimitsConfig::default(),
        )
        .await
    }

    async fn confirm_preview(
        &self,
        preview: go_sources::GoConversionPreviewView,
        now: DateTime<Utc>,
    ) -> TestResult {
        assert!(preview.blockers.is_empty(), "{:?}", preview.blockers);
        let mut tx = crate::db::begin(&self.pool).await?;
        go_sources::confirm_conversion_in_tx(
            &mut tx,
            self.owner,
            &GoConversionConfirmBody {
                same_subscription: false,
                preview_id: preview.preview_id,
                confirmation_id: preview.confirmation_id,
                kind: preview.kind,
                account: preview.account,
                expected: preview.expected,
            },
            now,
            &LimitsConfig::default(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn save_rights(
        &self,
        account: &str,
        enabled: bool,
        base_revision: i64,
    ) -> Result<go_sources::GoAccountPermissionsView, go_sources::GoSourcesError> {
        self.write_permissions(account, enabled, enabled, base_revision)
            .await
    }

    async fn write_permissions(
        &self,
        account: &str,
        auto_enabled: bool,
        delegates_allowed: bool,
        base_revision: i64,
    ) -> Result<go_sources::GoAccountPermissionsView, go_sources::GoSourcesError> {
        let mut tx = crate::db::begin(&self.pool).await?;
        let saved = go_sources::save_permissions_in_tx(
            &mut tx,
            self.owner,
            account,
            &GoAccountPermissionsBody {
                auto_enabled,
                delegates_allowed,
                base_revision,
            },
            Utc::now(),
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok(saved)
    }

    async fn choice(
        &self,
        machine: Uuid,
        source: Source,
    ) -> Result<AuthorizedGoChoice, NamedError> {
        let launch = go_declarations::load_launch_set_in_tx(
            &mut *self.pool.acquire().await?,
            self.owner,
            machine,
            CONNECTION,
            RESTORE,
            "opencode",
            source.account,
        )
        .await?
        .ok_or(NamedError::DeclarationMissing)?;
        Ok(AuthorizedGoChoice::new(
            self.owner,
            machine,
            "opencode",
            source.account,
            source.profile,
            source.revision,
            launch.account_revision,
            launch.catalog_generation,
            MODEL_PAID,
            GoPricing::Paid,
        ))
    }

    async fn submit_probe(
        &self,
        machine: Uuid,
        source: Source,
        actor: Actor,
        intent: AccountIntent,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.submit_with_policy(machine, source, actor, intent, false)
            .await?;
        Ok(())
    }

    async fn submit_with_policy(
        &self,
        machine: Uuid,
        source: Source,
        actor: Actor,
        intent: AccountIntent,
        commit: bool,
    ) -> Result<SubmittedInput, Box<dyn std::error::Error + Send + Sync>> {
        let choice = self.choice(machine, source).await?;
        let conversation = testkit::seed_conversation(&self.pool, self.owner, machine).await;
        open_code_chat(&self.pool, conversation).await?;
        let context = NamedValidationContext::with_authority(
            CONNECTION,
            RESTORE,
            Duration::from_secs(300),
            std::sync::Arc::new(PolicyNamedAuthority::new(
                crate::pricing::PriceBook::default(),
            )),
        )
        .with_turn(Some(NamedTurnContext::placement(
            self.owner,
            actor,
            NamedPolicyOrigin::NewChat,
            &intent,
            None,
        )?));
        let mut tx = crate::db::begin(&self.pool).await?;
        let now = db_now(&mut tx).await?;
        let result = async {
            bind_chat_in_tx(&mut tx, self.owner, conversation, &choice, now, &context).await?;
            submit_input_in_tx(
                &mut tx,
                &SubmitInput {
                    owner_id: self.owner,
                    conversation_id: conversation,
                    idempotency_key: Uuid::now_v7().to_string(),
                    content: text("synthetic admission probe"),
                    received_at: now,
                    correlation_id: Uuid::now_v7(),
                    origin: None,
                },
                &choice,
                now,
                &context,
            )
            .await
        }
        .await;
        let submitted = result?;
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        Ok(submitted)
    }

    async fn assert_workload(&self, source: Source, paid: u64) -> TestResult {
        let pair = QuotaPair::new(GO_SUBSCRIPTION, source.account).expect("valid synthetic pair");
        let facts =
            quota_turns::turn_workload_in_tx(&mut *self.pool.acquire().await?, self.owner, &pair)
                .await?;
        assert_eq!(
            (
                facts.active_paid,
                facts.uncertain_paid,
                facts.awaiting_reflection_paid
            ),
            (paid, paid, 0)
        );
        Ok(())
    }

    async fn snapshot_reject(&self, source: Source, reason: SnapshotReject) -> TestResult {
        let mut conn = self.pool.acquire().await?;
        let now = db_now(&mut conn).await?;
        let current = quota_lifecycle::current_go_snapshot_in_tx(
            &mut conn,
            self.owner,
            source.account,
            now,
            Duration::from_secs(300),
        )
        .await?;
        assert!(
            matches!(current, Err(ref reject) if *reject == reason),
            "{current:?}"
        );
        Ok(())
    }

    async fn live_assignments(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("select count(*) from quota_turn_assignments where owner_id=$1")
            .bind(self.owner)
            .fetch_one(&self.pool)
            .await
    }

    async fn archive(&self) -> Result<Vec<(String, Option<Uuid>, i64)>, sqlx::Error> {
        sqlx::query_as(
            "select account, source_profile_id, unresolved_paid from go_purged_paid_workload
              where owner_id=$1 and subscription=$2 order by account, source_profile_id",
        )
        .bind(self.owner)
        .bind(GO_SUBSCRIPTION)
        .fetch_all(&self.pool)
        .await
    }
}

async fn open_code_chat(pool: &PgPool, conversation: Uuid) -> TestResult {
    sqlx::query(
        "update conversations set harness='opencode', model=$2, effort='medium' where id=$1",
    )
    .bind(conversation)
    .bind(MODEL_PAID)
    .execute(pool)
    .await?;
    Ok(())
}

async fn empty_scenario()
-> Result<(Scenario, testkit::Seed), Box<dyn std::error::Error + Send + Sync>> {
    empty_scenario_in_pool(testkit::db().await).await
}

async fn empty_scenario_in_pool(
    pool: PgPool,
) -> Result<(Scenario, testkit::Seed), Box<dyn std::error::Error + Send + Sync>> {
    let seed = testkit::seed(&pool).await;
    let other = Uuid::now_v7();
    sqlx::query("insert into machines (id, owner_id, name) values ($1,$2,'synthetic-second')")
        .bind(other)
        .bind(seed.owner_id)
        .execute(&pool)
        .await?;
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(RESTORE)
    .bind(seed.owner_id)
    .execute(&pool)
    .await?;
    let scenario = Scenario {
        pool,
        owner: seed.owner_id,
        primary: seed.machine_id,
        other,
        independent: Source::fresh(INDEPENDENT),
        clock: at(0),
    };
    Ok((scenario, seed))
}

async fn start_paid_turn(
    env: &Env,
) -> Result<(StartedNamedExecution, SubmittedInput), Box<dyn std::error::Error + Send + Sync>> {
    // Общие помощники задают время до активации, когда независимость подписок ещё не доказана.
    let mut tx = crate::db::begin(&env.pool).await?;
    let now = db_now(&mut tx).await?;
    bind_chat_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        &env.choice,
        now,
        &validation_context(),
    )
    .await
    .expect("bind A after its named measurement");
    let started = start_execution_in_tx(
        &mut tx,
        env.seed.owner_id,
        env.seed.conversation_id,
        &env.choice,
        Uuid::now_v7(),
        now,
        &validation_context(),
    )
    .await
    .expect("start A after its named measurement");
    tx.commit().await?;
    crate::executions::set_state(
        &env.pool,
        started.execution_id,
        ExecutionState::Starting,
        None,
        Uuid::now_v7(),
    )
    .await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    crate::executions::set_state_in_tx_with_start_receipt(
        &mut tx,
        started.execution_id,
        ExecutionState::Running,
        None,
        Uuid::now_v7(),
        env.seed.machine_id,
    )
    .await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(&env.pool).await?;
    let now = db_now(&mut tx).await?;
    let input = submit_input_in_tx(
        &mut tx,
        &SubmitInput {
            owner_id: env.seed.owner_id,
            conversation_id: env.seed.conversation_id,
            idempotency_key: "historical-paid".into(),
            content: text(CANARY),
            received_at: now,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
        &env.choice,
        now,
        &validation_context(),
    )
    .await
    .expect("submit paid A after both initial confirmations");
    tx.commit().await?;
    Ok((started, input))
}

async fn scenario() -> Result<Scenario, Box<dyn std::error::Error + Send + Sync>> {
    let (scenario, seed) = empty_scenario().await?;
    let other = scenario.other;
    scenario
        .report(scenario.primary, &[], &[ORIGINAL], 0)
        .await?;
    scenario
        .report(other, &[], &[scenario.independent], 0)
        .await?;
    for (machine, source) in [(scenario.primary, ORIGINAL), (other, scenario.independent)] {
        scenario.poll(machine, source, 1, 87).await?;
        scenario.confirm(machine, source.account).await?;
        scenario.save_rights(source.account, true, 0).await?;
    }
    scenario
        .poll_current(scenario.primary, ORIGINAL, 87)
        .await?;
    scenario
        .poll_current(other, scenario.independent, 87)
        .await?;
    // Запас 8 покрывает один ход (K=5), но не два.
    scenario
        .submit_probe(
            scenario.primary,
            ORIGINAL,
            Actor::Owner,
            AccountIntent::Auto,
        )
        .await?;
    let env = Env {
        choice: scenario.choice(scenario.primary, ORIGINAL).await?,
        pool: scenario.pool.clone(),
        seed,
    };
    open_code_chat(&env.pool, env.seed.conversation_id).await?;
    let (started, input) = start_paid_turn(&env).await?;
    claim_purge_test_input(&env, input.command_id).await?;
    for receipt in [
        InputReceipt::Stored,
        InputReceipt::TransmissionStarted,
        InputReceipt::AcceptanceUndetermined,
    ] {
        apply_input_receipt(&env.pool, input.command_id, 1, receipt, Uuid::now_v7()).await?;
    }
    assert_eq!(scenario.live_assignments().await?, 1);
    stop_execution(&env, started.execution_id).await?;
    crate::deletion::trash(
        &env.pool,
        scenario.owner,
        env.seed.conversation_id,
        "historical-trash",
        Uuid::now_v7(),
    )
    .await?;
    purge_test_conversation(&env, started.execution_id, input.command_id).await?;
    assert_eq!(scenario.live_assignments().await?, 0);
    assert_eq!(
        scenario.archive().await?,
        [(ACCOUNT.into(), Some(PROFILE), 1)]
    );
    // Архив должен сохранить доказательство независимости на момент назначения.
    let pair = QuotaPair::new(GO_SUBSCRIPTION, INDEPENDENT).expect("independent pair");
    let history = quota_turns::history::historical_workload_in_tx(
        &mut *scenario.pool.acquire().await?,
        scenario.owner,
        &pair,
    )
    .await?;
    assert_eq!(history.base.active_paid, 0);
    assert!(history.additional.is_empty(), "{history:?}");
    Ok(scenario)
}

fn is_denied(result: TestResult, check: impl FnOnce(&NamedError) -> bool) -> bool {
    match result {
        Err(error) => {
            let Some(named) = error.downcast_ref::<NamedError>() else {
                panic!("unexpected probe error: {error:?}");
            };
            assert!(check(named), "unexpected named admission error: {named:?}");
            true
        }
        Ok(()) => false,
    }
}

fn score_denied(result: TestResult) -> bool {
    is_denied(result, |error| {
        matches!(error, NamedError::QuotaUnavailable("score_not_positive"))
    })
}

fn explicit(source: Source) -> AccountIntent {
    AccountIntent::Explicit(source.account.into())
}

#[tokio::test]
async fn rotation_and_independent_pair_keep_their_own_workload() -> TestResult {
    let s = scenario().await?;
    let rotated = Source {
        revision: REV_B,
        ..ORIGINAL
    };
    s.report(s.primary, &[ACCOUNT], &[rotated], 10).await?;
    s.snapshot_reject(rotated, SnapshotReject::SourceMismatch)
        .await?;
    s.poll_current(s.primary, rotated, 87).await?;
    s.assert_workload(rotated, 1).await?;
    assert!(score_denied(
        s.submit_probe(s.primary, rotated, DELEGATE, AccountIntent::Auto)
            .await
    ));
    s.submit_probe(s.primary, rotated, DELEGATE, explicit(rotated))
        .await?;
    s.assert_workload(s.independent, 0).await?;
    s.submit_probe(s.other, s.independent, DELEGATE, AccountIntent::Auto)
        .await?;
    let boundary = Source {
        revision: Uuid::now_v7(),
        ..s.independent
    };
    s.report(s.other, &[INDEPENDENT], &[boundary], 14).await?;
    s.poll_current(s.other, boundary, 90).await?;
    // Запас 5 даёт нулевой расчётный остаток перед новым платным ходом.
    assert!(score_denied(
        s.submit_probe(s.other, boundary, DELEGATE, AccountIntent::Auto)
            .await
    ));
    s.submit_probe(s.other, boundary, DELEGATE, explicit(boundary))
        .await?;
    assert_eq!(s.live_assignments().await?, 0);
    Ok(())
}

#[tokio::test]
async fn replacement_under_same_label_requires_fresh_delegate_and_auto_rights() -> TestResult {
    let s = scenario().await?;
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.primary, &[ACCOUNT], &[], 9).await?;
    s.report(s.primary, &[], &[replacement], 10).await?;
    // Запаса хватает даже с перенесённым ходом: проверка прав независима от штрафа.
    s.poll_current(s.primary, replacement, 84).await?;
    let owner = s
        .submit_probe(s.primary, replacement, Actor::Owner, AccountIntent::Auto)
        .await;
    let delegate = s
        .submit_probe(s.primary, replacement, DELEGATE, explicit(replacement))
        .await;
    let auto_denied = is_denied(owner, |error| {
        matches!(error, NamedError::PolicyDenied("auto_disabled"))
    });
    let delegate_denied = is_denied(delegate, |error| {
        matches!(error, NamedError::PolicyDenied("delegates_disabled"))
    });
    assert!(
        auto_denied && delegate_denied,
        "fresh same-label source inherited rights: auto_denied={auto_denied}, delegate_denied={delegate_denied}"
    );
    s.submit_probe(s.primary, replacement, Actor::Owner, explicit(replacement))
        .await?;
    s.submit_probe(s.other, s.independent, DELEGATE, AccountIntent::Auto)
        .await?;
    assert_eq!(s.archive().await?, [(ACCOUNT.into(), Some(PROFILE), 1)]);
    Ok(())
}

#[tokio::test]
async fn replacement_and_return_retire_old_rights_and_pending_input() -> TestResult {
    let s = scenario().await?;
    let old = s
        .submit_with_policy(s.primary, ORIGINAL, DELEGATE, explicit(ORIGINAL), true)
        .await?;
    let requester = testkit::seed_conversation(&s.pool, s.owner, s.primary).await;
    let choice = s.choice(s.primary, ORIGINAL).await?;
    let mut tx = crate::db::begin(&s.pool).await?;
    let approval = crate::go_policy::request_explicit_approval_in_tx(
        &mut tx,
        s.owner,
        &crate::go_policy::ExplicitApprovalRequest {
            requester_conversation_id: requester,
            target_conversation_id: None,
            operation_key: "before-profile-replacement".into(),
        },
        &choice,
        s.time(9),
    )
    .await?;
    let pin =
        crate::go_policy::stamp_pinned_permission_in_tx(&mut tx, s.owner, ACCOUNT, true, true)
            .await?;
    tx.commit().await?;

    let replacement = Source::fresh(ACCOUNT);
    s.report(s.primary, &[ACCOUNT], &[replacement], 10).await?;
    s.poll_current(s.primary, replacement, 84).await?;
    let rights = crate::go_policy::load_account_permissions_in_tx(
        &mut *s.pool.acquire().await?,
        s.owner,
        ACCOUNT,
    )
    .await?;
    assert_eq!(
        (
            rights.auto_enabled,
            rights.delegates_allowed,
            rights.revision
        ),
        (false, false, 2)
    );
    assert!(matches!(
        s.save_rights(ACCOUNT, true, 1).await,
        Err(go_sources::GoSourcesError::RevisionConflict(2))
    ));
    let replacement_rights = s.save_rights(ACCOUNT, true, 2).await?;
    assert_eq!(replacement_rights.revision, 3);
    s.submit_probe(s.primary, replacement, DELEGATE, AccountIntent::Auto)
        .await?;
    s.report(s.primary, &[ACCOUNT], &[], 19).await?;
    s.report(s.primary, &[], &[ORIGINAL], 20).await?;
    s.poll_current(s.primary, ORIGINAL, 84).await?;
    assert!(matches!(
        s.save_rights(ACCOUNT, true, 3).await,
        Err(go_sources::GoSourcesError::RevisionConflict(4))
    ));
    assert!(is_denied(
        s.submit_probe(s.primary, ORIGINAL, DELEGATE, explicit(ORIGINAL))
            .await,
        |error| matches!(error, NamedError::PolicyDenied("delegates_disabled"))
    ));
    s.save_rights(ACCOUNT, true, 4).await?;
    s.submit_probe(s.primary, ORIGINAL, DELEGATE, AccountIntent::Auto)
        .await?;
    let delivery: String = sqlx::query_scalar("select delivery_state from commands where id=$1")
        .bind(old.command_id)
        .fetch_one(&s.pool)
        .await?;
    assert_eq!(delivery, "completed");
    let mut tx = crate::db::begin(&s.pool).await?;
    assert!(
        !crate::go_policy::verify_pinned_permission_in_tx(&mut tx, s.owner, ACCOUNT, &pin,).await?
    );
    assert!(matches!(
        crate::go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            s.owner,
            approval.approval_id,
            true,
            s.time(24),
        )
        .await,
        Err(crate::go_policy::GoPolicyError::ApprovalConflict(_))
    ));
    tx.rollback().await?;
    assert_eq!(s.archive().await?, [(ACCOUNT.into(), Some(PROFILE), 1)]);
    Ok(())
}

#[tokio::test]
async fn absence_and_same_profile_reconnect_preserve_approved_rights() -> TestResult {
    let s = scenario().await?;
    s.report(s.primary, &[ACCOUNT], &[], 10).await?;
    s.snapshot_reject(ORIGINAL, SnapshotReject::SourceMissing)
        .await?;
    s.report(s.primary, &[], &[ORIGINAL], 11).await?;
    s.poll_current(s.primary, ORIGINAL, 84).await?;
    s.submit_probe(s.primary, ORIGINAL, DELEGATE, AccountIntent::Auto)
        .await?;
    let disabled = s.save_rights(ACCOUNT, false, 1).await?;
    assert_eq!(disabled.revision, 2);
    assert!(is_denied(
        s.submit_probe(s.primary, ORIGINAL, DELEGATE, explicit(ORIGINAL))
            .await,
        |error| matches!(error, NamedError::PolicyDenied("delegates_disabled"))
    ));
    s.submit_probe(s.primary, ORIGINAL, Actor::Owner, explicit(ORIGINAL))
        .await?;
    Ok(())
}

#[tokio::test]
async fn rights_given_to_unpolled_replacement_do_not_survive_its_disappearance() -> TestResult {
    let s = scenario().await?;
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.primary, &[ACCOUNT], &[replacement], 10).await?;
    s.save_rights(ACCOUNT, true, 2).await?;
    s.report(s.primary, &[ACCOUNT], &[], 11).await?;
    s.report(s.primary, &[], &[ORIGINAL], 12).await?;
    s.poll_current(s.primary, ORIGINAL, 84).await?;
    assert!(matches!(
        s.save_rights(ACCOUNT, true, 3).await,
        Err(go_sources::GoSourcesError::RevisionConflict(4))
    ));
    assert!(is_denied(
        s.submit_probe(s.primary, ORIGINAL, Actor::Owner, AccountIntent::Auto)
            .await,
        |error| matches!(error, NamedError::PolicyDenied("auto_disabled"))
    ));
    Ok(())
}

#[tokio::test]
async fn clearing_conflict_elsewhere_does_not_confirm_stored_replacement() -> TestResult {
    let s = scenario().await?;
    let shadow = Source::fresh(ACCOUNT);
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.other, &[INDEPENDENT], &[s.independent, shadow], 9)
        .await?;
    s.report(s.primary, &[ACCOUNT], &[replacement], 10).await?;
    s.report(s.other, &[INDEPENDENT, ACCOUNT], &[s.independent], 11)
        .await?;
    s.snapshot_reject(ORIGINAL, SnapshotReject::SourceMissing)
        .await?;
    let rights = crate::go_policy::load_account_permissions_in_tx(
        &mut *s.pool.acquire().await?,
        s.owner,
        ACCOUNT,
    )
    .await?;
    assert_eq!(
        (
            rights.auto_enabled,
            rights.delegates_allowed,
            rights.revision
        ),
        (true, true, 1)
    );
    s.report(s.primary, &[ACCOUNT], &[replacement], 12).await?;
    s.poll_current(s.primary, replacement, 84).await?;
    assert!(matches!(
        s.save_rights(ACCOUNT, true, 1).await,
        Err(go_sources::GoSourcesError::RevisionConflict(2))
    ));
    s.submit_probe(s.other, s.independent, DELEGATE, AccountIntent::Auto)
        .await?;
    Ok(())
}
