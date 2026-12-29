use super::*;

mod paid_auto_history;
mod paid_handoff;
mod replacement_coverage;

use crate::config::LimitsConfig;
use crate::go_policy::{NamedPolicyOrigin, NamedTurnContext, PolicyNamedAuthority};
use crate::go_sources::{
    self, GoAccountPermissionsBody, GoConversionConfirmBody, GoConversionKind,
    GoConversionPreviewBody,
};
use crate::quota_lifecycle::{self, SnapshotReject};
use crate::session_tools::go_selection::{AccountIntent, Actor};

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
}

impl Scenario {
    async fn report(&self, machine: Uuid, previous: &[&str], sources: &[Source]) -> TestResult {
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
                    models: vec![MODEL_PAID.into(), MODEL_FREE.into()],
                    model_details: [MODEL_PAID, MODEL_FREE]
                        .into_iter()
                        .map(|model| canterlot_proto::worker::v1::GoLaunchModel {
                            model: model.into(),
                            efforts: vec!["medium".into()],
                            default_effort: "medium".into(),
                        })
                        .collect(),
                })
                .collect(),
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let now = test_db_clock(&mut tx).await?;
        let outcome = go_declarations::apply_report_declarations_in_tx(
            &mut tx,
            self.owner,
            machine,
            CONNECTION,
            RESTORE,
            true,
            Some(&report),
            now,
        )
        .await?;
        if sources.is_empty() {
            assert!(matches!(outcome, DeclarationOutcome::Cleared));
        } else {
            assert!(matches!(outcome, DeclarationOutcome::Applied { .. }));
        }
        let previous = previous
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        go_usage::reconcile_declared_sources_in_tx(&mut tx, self.owner, machine, &previous, now)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn poll(&self, machine: Uuid, source: Source, percent: u32) -> TestResult {
        let started = self.start_poll(machine, source).await?;
        self.publish_poll(&started, percent).await?;
        Ok(())
    }

    async fn start_poll(
        &self,
        machine: Uuid,
        source: Source,
    ) -> Result<go_usage::StartedPoll, Box<dyn std::error::Error + Send + Sync>> {
        let connection = AuthenticatedConnection {
            machine_id: machine,
            connection_id: CONNECTION,
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let now = test_db_clock(&mut tx).await?;
        let start = go_usage::start_poll_in_tx(
            &mut tx,
            &PollStartRequest {
                owner_id: self.owner,
                account: source.account.into(),
                connection,
                restore_generation: RESTORE,
                reply_deadline: now + ChronoDuration::seconds(30),
            },
            now,
        )
        .await?;
        let PollStart::Started(started) = start else {
            panic!("expected poll for {}: {start:?}", source.account);
        };
        assert_eq!(started.request.profile_id, source.profile);
        assert_eq!(started.request.binding_revision, source.revision);
        tx.commit().await?;
        Ok(started)
    }

    async fn publish_poll(
        &self,
        started: &go_usage::StartedPoll,
        percent: u32,
    ) -> Result<Box<go_usage::PublishedSnapshot>, Box<dyn std::error::Error + Send + Sync>> {
        let connection = AuthenticatedConnection {
            machine_id: started.source_machine_id,
            connection_id: CONNECTION,
        };
        let mut tx = crate::db::begin(&self.pool).await?;
        let fetched = test_db_clock(&mut tx).await?;
        let window = |percent: u32, reset_seconds: i64| {
            let reset = fetched + ChronoDuration::seconds(reset_seconds);
            GoUsagePollWindow {
                status: GoUsageWindowStatus::Ok as i32,
                percent: Some(percent),
                resets_at_seconds: u64::try_from(reset.timestamp()).expect("positive timestamp"),
                resets_at_nanos: reset.timestamp_subsec_nanos(),
            }
        };
        let reply = GoUsagePollResult {
            account: started.request.account.clone(),
            profile_id: started.request.profile_id.to_string(),
            binding_revision: started.request.binding_revision.to_string(),
            attempt: started.request.attempt,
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
                hub_received_at: fetched,
                // Тесты запускают следующий замер сразу, сохраняя проверку
                // сроков в обычном писателе опроса.
                next_due_at: fetched,
            },
            &reply,
        )
        .await?;
        let RecordedPollReply::Published { snapshot, .. } = result else {
            panic!("expected successful poll publication: {result:?}");
        };
        tx.commit().await?;
        Ok(snapshot)
    }

    async fn confirm(&self, machine: Uuid, account: &str) -> TestResult {
        let limits = LimitsConfig::default();
        let now = test_db_clock(&mut *self.pool.acquire().await?).await?;
        let preview = go_sources::preview_conversion(
            &self.pool,
            self.owner,
            &GoConversionPreviewBody {
                kind: GoConversionKind::Fresh,
                account: account.into(),
                polling_machine_id: machine,
                legacy_scopes: vec![],
            },
            now,
            &limits,
        )
        .await?;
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
            &limits,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn enable(&self, account: &str) -> TestResult {
        let mut tx = crate::db::begin(&self.pool).await?;
        let revision =
            crate::go_policy::load_account_permissions_in_tx(&mut tx, self.owner, account)
                .await?
                .revision;
        let now = test_db_clock(&mut tx).await?;
        go_sources::save_permissions_in_tx(
            &mut tx,
            self.owner,
            account,
            &GoAccountPermissionsBody {
                auto_enabled: true,
                delegates_allowed: true,
                base_revision: revision,
            },
            now,
            Uuid::now_v7(),
        )
        .await?;
        tx.commit().await?;
        Ok(())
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
        let choice = self.choice(machine, source).await?;
        self.submit_choice_probe(&choice, actor, intent).await
    }

    async fn submit_choice_probe(
        &self,
        choice: &AuthorizedGoChoice,
        actor: Actor,
        intent: AccountIntent,
    ) -> TestResult {
        let conversation =
            testkit::seed_conversation(&self.pool, self.owner, choice.machine_id).await;
        open_code_chat(&self.pool, conversation).await?;
        if choice.model != MODEL_PAID {
            sqlx::query("update conversations set model=$2 where id=$1")
                .bind(conversation)
                .bind(&choice.model)
                .execute(&self.pool)
                .await?;
        }
        let context = policy_context().with_turn(Some(NamedTurnContext::placement(
            self.owner,
            actor,
            NamedPolicyOrigin::NewChat,
            &intent,
            None,
        )?));
        let now = test_db_clock(&mut *self.pool.acquire().await?).await?;
        let mut tx = crate::db::begin(&self.pool).await?;
        let result = async {
            bind_chat_in_tx(&mut tx, self.owner, conversation, choice, now, &context).await?;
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
                choice,
                now,
                &context,
            )
            .await
        }
        .await;
        tx.rollback().await?;
        result?;
        Ok(())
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
        let now = test_db_clock(&mut conn).await?;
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

fn policy_context() -> NamedValidationContext {
    let prices = std::collections::BTreeMap::from([(
        MODEL_FREE.to_owned(),
        crate::config::PriceConfig {
            input: 0.0,
            output: 0.0,
            cache_read: Some(0.0),
            cache_write: None,
        },
    )]);
    NamedValidationContext::with_authority(
        CONNECTION,
        RESTORE,
        Duration::from_secs(300),
        std::sync::Arc::new(PolicyNamedAuthority::new(
            crate::pricing::PriceBook::with_overrides(&prices),
        )),
    )
}

async fn test_db_clock(conn: &mut sqlx::PgConnection) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(conn)
        .await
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

async fn configured_pairs() -> Result<(Scenario, Seed), Box<dyn std::error::Error + Send + Sync>> {
    let pool = testkit::db().await;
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
    };
    scenario.report(scenario.primary, &[], &[ORIGINAL]).await?;
    scenario.report(other, &[], &[scenario.independent]).await?;
    for (machine, source) in [(scenario.primary, ORIGINAL), (other, scenario.independent)] {
        scenario.poll(machine, source, 87).await?;
        scenario.confirm(machine, source.account).await?;
        scenario.enable(source.account).await?;
        // Активация использует часы БД. Проверяем замер, начатый после неё.
        let mut tx = crate::db::begin(&scenario.pool).await?;
        let now = test_db_clock(&mut tx).await?;
        go_usage::request_poll_in_tx(&mut tx, scenario.owner, source.account, now).await?;
        tx.commit().await?;
        let named = scenario.start_poll(machine, source).await?;
        scenario.publish_poll(&named, 87).await?;
        assert!(
            go_usage::has_current_named_provenance_in_tx(
                &mut *scenario.pool.acquire().await?,
                scenario.owner,
                source.account,
                named.request.attempt,
            )
            .await?
        );
    }
    // Запас 8 покрывает один ход (K=5), но не два.
    scenario
        .submit_probe(
            scenario.primary,
            ORIGINAL,
            Actor::Owner,
            AccountIntent::Auto,
        )
        .await?;
    Ok((scenario, seed))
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
