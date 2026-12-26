use super::*;
use go_sources::{GoAccountEvidenceView, GoAccountStatus, GoAccountView, GoPairLifecycleMode};

async fn card(
    s: &Scenario,
    account: &str,
    seconds: i64,
) -> Result<GoAccountView, go_sources::GoSourcesError> {
    Ok(
        go_sources::inventory(&s.pool, s.owner, s.time(seconds), &LimitsConfig::default())
            .await?
            .accounts
            .into_iter()
            .find(|card| card.account == account)
            .expect("subscription card"),
    )
}

async fn grant(s: &Scenario, account: &str, revision: i64) -> TestResult {
    let auto = s.write_permissions(account, true, false, revision).await?;
    assert!(auto.auto_enabled && !auto.delegates_allowed);
    let both = s
        .write_permissions(account, true, true, auto.revision)
        .await?;
    assert!(both.auto_enabled && both.delegates_allowed);
    Ok(())
}

async fn confirm_trial(s: &Scenario, machine: Uuid, source: Source) -> TestResult {
    let now = s.time(20);
    let card = card(s, source.account, 20).await?;
    assert_eq!(card.lifecycle.mode, GoPairLifecycleMode::Legacy);
    assert_eq!(card.evidence, GoAccountEvidenceView::Trial);
    assert!(card.legacy_scopes.is_empty());
    assert_eq!(card.sources.len(), 1);
    assert_eq!(card.sources[0].profile_id, source.profile);
    let preview = s.preview(machine, source.account, now).await?;
    assert_eq!(preview.status, GoAccountStatus::Ready);
    assert_eq!(preview.expected.source_profile_id, Some(source.profile));
    assert_eq!(
        preview.expected.permission_revision,
        card.permissions.revision
    );
    s.confirm_preview(preview, now).await
}

async fn prepare_trial(
    replace: bool,
) -> Result<(Scenario, Source), Box<dyn std::error::Error + Send + Sync>> {
    let (mut s, _) = empty_scenario().await?;
    s.report(s.other, &[], &[s.independent], 0).await?;
    s.poll(s.other, s.independent, 1, 50).await?;
    confirm_trial(&s, s.other, s.independent).await?;
    s.save_rights(INDEPENDENT, true, 0).await?;

    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    s.poll(s.primary, ORIGINAL, 1, 50).await?;
    let trial = card(&s, ACCOUNT, 4).await?;
    assert_eq!(trial.evidence, GoAccountEvidenceView::Trial);
    assert_eq!(trial.sources[0].profile_id, ORIGINAL.profile);
    assert!(!trial.permissions.auto_enabled && !trial.permissions.delegates_allowed);
    grant(&s, ACCOUNT, trial.permissions.revision).await?;

    let source = if replace {
        let replacement = Source::fresh(ACCOUNT);
        assert_ne!(replacement.profile, ORIGINAL.profile);
        s.report(s.primary, &[ACCOUNT], &[], 6).await?;
        s.report(s.primary, &[], &[replacement], 8).await?;
        s.poll(s.primary, replacement, 10, 50).await?;
        replacement
    } else {
        ORIGINAL
    };
    confirm_trial(&s, s.primary, source).await?;

    let primary = s.primary;
    poll_activated(&mut s, source, primary).await?;
    Ok((s, source))
}

async fn poll_activated(s: &mut Scenario, source: Source, machine: Uuid) -> TestResult {
    // Опрос должен начинаться после активации и в срок следующей попытки.
    s.clock = sqlx::query_scalar(
        "select max(greatest(l.activation_established_at, p.next_due_at))
           from quota_pair_lifecycle l
           join go_usage_poll_state p using (owner_id, provider, account)
          where l.owner_id=$1",
    )
    .bind(s.owner)
    .fetch_one(&s.pool)
    .await?;
    for (machine, source) in [(machine, source), (s.other, s.independent)] {
        let times:String=sqlx::query_scalar("select row(clock_timestamp(),l.activation_established_at,p.next_due_at)::text from quota_pair_lifecycle l join go_usage_poll_state p using(owner_id,provider,account) where l.owner_id=$1 and l.account=$2").bind(s.owner).bind(source.account).fetch_one(&s.pool).await?;
        s.poll(machine, source, 1, 50).await?;
        let mut conn = s.pool.acquire().await?;
        let current = quota_lifecycle::current_go_snapshot_in_tx(
            &mut conn,
            s.owner,
            source.account,
            s.time(4),
            Duration::from_secs(300),
        )
        .await?
        .expect("successful post-activation measurement");
        eprintln!(
            "{} db activation due={times} start={} received={}",
            source.account, current.snapshot.hub_started_at, current.snapshot.hub_received_at
        );
        assert_eq!(current.snapshot.profile_id, source.profile);
        assert!(
            go_usage::has_current_named_provenance_in_tx(
                &mut conn,
                s.owner,
                source.account,
                current.snapshot.attempt,
            )
            .await?
        );
    }
    Ok(())
}

async fn paid_probe(
    s: &Scenario,
    machine: Uuid,
    source: Source,
    actor: Actor,
    intent: AccountIntent,
) -> TestResult {
    s.submit_with_policy_at(machine, source, actor, intent, false, s.time(5))
        .await?;
    Ok(())
}

async fn assert_paid_access(s: &Scenario, machine: Uuid, source: Source) -> TestResult {
    paid_probe(s, machine, source, Actor::Owner, AccountIntent::Auto).await?;
    paid_probe(s, machine, source, DELEGATE, explicit(source)).await
}

#[tokio::test]
async fn trial_replacement_requires_deliberate_paid_regrant() -> TestResult {
    let (s, replacement) = prepare_trial(true).await?;
    paid_probe(
        &s,
        s.primary,
        replacement,
        Actor::Owner,
        explicit(replacement),
    )
    .await?;
    assert_paid_access(&s, s.other, s.independent).await?;

    let auto_denied = is_denied(
        paid_probe(
            &s,
            s.primary,
            replacement,
            Actor::Owner,
            AccountIntent::Auto,
        )
        .await,
        |error| matches!(error, NamedError::PolicyDenied("auto_disabled")),
    );
    let delegate_denied = is_denied(
        paid_probe(&s, s.primary, replacement, DELEGATE, explicit(replacement)).await,
        |error| matches!(error, NamedError::PolicyDenied("delegates_disabled")),
    );
    assert!(
        auto_denied && delegate_denied,
        "trial replacement inherited paid access: auto_denied={auto_denied}, delegate_denied={delegate_denied}"
    );
    Ok(())
}

#[tokio::test]
async fn stable_trial_keeps_pre_activation_paid_grants() -> TestResult {
    let (s, original) = prepare_trial(false).await?;
    assert_paid_access(&s, s.primary, original).await
}

#[tokio::test]
async fn trial_replacement_accepts_explicit_paid_regrant() -> TestResult {
    let (s, replacement) = prepare_trial(true).await?;
    let permissions = card(&s, ACCOUNT, 4).await?.permissions;
    let closed = s.save_rights(ACCOUNT, false, permissions.revision).await?;
    assert!(is_denied(
        paid_probe(
            &s,
            s.primary,
            replacement,
            Actor::Owner,
            AccountIntent::Auto
        )
        .await,
        |error| matches!(error, NamedError::PolicyDenied("auto_disabled")),
    ));
    assert!(is_denied(
        paid_probe(&s, s.primary, replacement, DELEGATE, explicit(replacement)).await,
        |error| matches!(error, NamedError::PolicyDenied("delegates_disabled")),
    ));
    grant(&s, ACCOUNT, closed.revision).await?;
    assert_paid_access(&s, s.primary, replacement).await?;
    assert_paid_access(&s, s.other, s.independent).await
}

async fn assert_trial_permissions_retired(
    s: &Scenario,
    granted_revision: i64,
    seconds: i64,
) -> TestResult {
    let current = card(s, ACCOUNT, seconds).await?.permissions;
    let stale = s.save_rights(ACCOUNT, true, granted_revision).await;
    assert!(
        matches!(stale, Err(go_sources::GoSourcesError::RevisionConflict(revision))
            if revision == current.revision && revision > granted_revision),
        "trial replacement did not reject stale re-enable: {stale:?}"
    );
    assert!(!current.auto_enabled && !current.delegates_allowed);
    Ok(())
}

#[tokio::test]
async fn direct_trial_replacement_before_first_poll_rejects_stale_reenable() -> TestResult {
    let (s, _) = empty_scenario().await?;
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.primary, &[ACCOUNT], &[replacement], 6).await?;
    s.poll(s.primary, replacement, 7, 50).await?;
    assert_trial_permissions_retired(&s, granted.revision, 10).await
}

#[tokio::test]
async fn trial_conflict_resolution_selects_replacement_and_retires_rights() -> TestResult {
    let (s, _) = empty_scenario().await?;
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    s.poll(s.primary, ORIGINAL, 1, 50).await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    s.report(s.other, &[], &[Source::fresh(ACCOUNT)], 6).await?;
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.primary, &[ACCOUNT], &[replacement], 8).await?;
    s.report(s.other, &[ACCOUNT], &[], 10).await?;
    s.poll(s.primary, replacement, 11, 50).await?;
    assert_trial_permissions_retired(&s, granted.revision, 14).await
}

#[tokio::test]
async fn trial_rotation_and_same_uuid_reconnect_preserve_permissions() -> TestResult {
    let (s, _) = empty_scenario().await?;
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    let rotated = Source {
        revision: REV_B,
        ..ORIGINAL
    };
    s.report(s.primary, &[ACCOUNT], &[rotated], 4).await?;
    s.poll(s.primary, rotated, 5, 50).await?;
    s.report(s.primary, &[ACCOUNT], &[], 8).await?;
    s.report(s.primary, &[], &[rotated], 10).await?;
    s.poll(s.primary, rotated, 11, 50).await?;
    assert_eq!(card(&s, ACCOUNT, 14).await?.permissions, granted);
    confirm_trial(&s, s.primary, rotated).await?;
    assert_eq!(card(&s, ACCOUNT, 21).await?.permissions, granted);
    Ok(())
}

#[tokio::test]
async fn permission_write_without_a_declaration_survives_first_ready_report() -> TestResult {
    let (s, _) = empty_scenario().await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    assert!(granted.auto_enabled && granted.delegates_allowed);
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    s.poll(s.primary, ORIGINAL, 1, 50).await?;
    assert_eq!(card(&s, ACCOUNT, 4).await?.permissions, granted);
    Ok(())
}

#[derive(Clone, Copy)]
enum Withdrawal {
    Unpolled,
    InFlight,
    Failed,
    Conflict,
    OlderSnapshot,
}

async fn fail_original_poll(s: &Scenario, attempt: u64) -> TestResult {
    use canterlot_proto::worker::v1::{GoUsagePollFailure, GoUsagePollFailureCode};

    let mut tx = crate::db::begin(&s.pool).await?;
    let result = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: s.owner,
            connection: AuthenticatedConnection {
                machine_id: s.primary,
                connection_id: CONNECTION,
            },
            restore_generation: RESTORE,
            hub_received_at: s.time(5),
            next_due_at: s.time(305),
        },
        &GoUsagePollResult {
            account: ACCOUNT.into(),
            profile_id: ORIGINAL.profile.to_string(),
            binding_revision: ORIGINAL.revision.to_string(),
            attempt,
            restore_generation: RESTORE.to_string(),
            connection_id: CONNECTION.to_string(),
            success: None,
            failure: Some(GoUsagePollFailure {
                code: GoUsagePollFailureCode::Unavailable as i32,
                retry_after_seconds: None,
            }),
        },
    )
    .await?;
    assert!(matches!(result, RecordedPollReply::Failed { .. }));
    tx.commit().await?;
    Ok(())
}

async fn trial_with_independent_pair() -> Result<Scenario, Box<dyn std::error::Error + Send + Sync>>
{
    let (s, _) = empty_scenario().await?;
    s.report(s.other, &[], &[s.independent], 0).await?;
    s.poll(s.other, s.independent, 1, 50).await?;
    confirm_trial(&s, s.other, s.independent).await?;
    s.save_rights(INDEPENDENT, true, 0).await?;
    Ok(s)
}

async fn withdrawn_trial_replacement(withdrawal: Withdrawal) -> TestResult {
    let mut s = trial_with_independent_pair().await?;
    // Подтверждение сверяет замер с часами хаба, поэтому история начинается в прошлом.
    let confirmation_clock = s.clock;
    s.clock -= ChronoDuration::seconds(1_200);
    let replacement = Source::fresh(ACCOUNT);
    if matches!(withdrawal, Withdrawal::OlderSnapshot) {
        s.report(s.other, &[], &[s.independent, replacement], 21)
            .await?;
        s.poll(s.other, replacement, 22, 50).await?;
        s.report(s.other, &[ACCOUNT], &[s.independent], 25).await?;
        s.clock += ChronoDuration::seconds(600);
    }

    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    let revision = card(&s, ACCOUNT, 1).await?.permissions.revision;
    grant(&s, ACCOUNT, revision).await?;
    let granted = card(&s, ACCOUNT, 2).await?.permissions;
    let mut granted_revision = granted.revision;

    if matches!(withdrawal, Withdrawal::InFlight | Withdrawal::Failed) {
        let attempt = s.start_poll(s.primary, ORIGINAL, 3).await?;
        if matches!(withdrawal, Withdrawal::Failed) {
            fail_original_poll(&s, attempt).await?;
        }
    }
    if matches!(withdrawal, Withdrawal::Conflict) {
        s.report(s.other, &[], &[s.independent, replacement], 6)
            .await?;
        let mut conn = s.pool.acquire().await?;
        let conflicted = go_usage::load_poll_state_in_tx(&mut conn, s.owner, ACCOUNT)
            .await?
            .expect("conflicted poll state");
        assert!(conflicted.source.is_none());
        assert_ne!(
            s.preview(s.other, ACCOUNT, s.time(7)).await?.status,
            GoAccountStatus::Ready
        );
    }
    s.report(s.primary, &[ACCOUNT], &[], 8).await?;
    if !matches!(withdrawal, Withdrawal::Conflict) {
        let mut conn = s.pool.acquire().await?;
        let absent = go_usage::load_poll_state_in_tx(&mut conn, s.owner, ACCOUNT)
            .await?
            .expect("withdrawn poll state");
        assert!(absent.source.is_none() && absent.outstanding.is_none());
        match withdrawal {
            Withdrawal::InFlight => assert_eq!(
                absent.last_failure.expect("cancelled poll").code,
                "source_changed"
            ),
            Withdrawal::Failed => assert!(absent.last_failure.is_some()),
            _ => {}
        }
        let latest = go_usage::load_latest_snapshot_in_tx(&mut conn, s.owner, ACCOUNT).await?;
        assert_eq!(
            latest.map(|snapshot| snapshot.profile_id),
            matches!(withdrawal, Withdrawal::OlderSnapshot).then_some(replacement.profile),
        );
        assert_eq!(card(&s, ACCOUNT, 9).await?.permissions, granted);
        if matches!(withdrawal, Withdrawal::Unpolled) {
            // Запись во время отсутствия источника остаётся привязана к прежнему профилю.
            s.save_rights(ACCOUNT, false, granted.revision).await?;
            let closed = card(&s, ACCOUNT, 9).await?.permissions;
            grant(&s, ACCOUNT, closed.revision).await?;
            granted_revision = card(&s, ACCOUNT, 9).await?.permissions.revision;
        }
        s.report(s.other, &[], &[s.independent, replacement], 10)
            .await?;
    }

    s.clock = confirmation_clock;
    let machine = s.other;
    s.poll(machine, replacement, 1, 50).await?;
    confirm_trial(&s, machine, replacement).await?;
    poll_activated(&mut s, replacement, machine).await?;
    assert_paid_access(&s, machine, s.independent).await?;
    paid_probe(
        &s,
        machine,
        replacement,
        Actor::Owner,
        explicit(replacement),
    )
    .await?;

    let auto_denied = is_denied(
        paid_probe(&s, machine, replacement, Actor::Owner, AccountIntent::Auto).await,
        |error| matches!(error, NamedError::PolicyDenied("auto_disabled")),
    );
    let delegate_denied = is_denied(
        paid_probe(&s, machine, replacement, DELEGATE, explicit(replacement)).await,
        |error| matches!(error, NamedError::PolicyDenied("delegates_disabled")),
    );
    let current = card(&s, ACCOUNT, 5).await?.permissions;
    let stale = s.save_rights(ACCOUNT, true, granted_revision).await;
    let stale_rejected = matches!(stale, Err(go_sources::GoSourcesError::RevisionConflict(revision))
        if revision == current.revision && revision > granted_revision);
    assert!(
        auto_denied && delegate_denied && stale_rejected,
        "withdrawn trial transferred rights: auto_denied={auto_denied}, delegate_denied={delegate_denied}, stale_rejected={stale_rejected}"
    );

    grant(&s, ACCOUNT, current.revision).await?;
    assert_paid_access(&s, machine, replacement).await
}

#[tokio::test]
async fn withdrawn_unpolled_trial_retires_rights_written_during_absence() -> TestResult {
    withdrawn_trial_replacement(Withdrawal::Unpolled).await
}

#[tokio::test]
async fn withdrawn_trial_with_inflight_poll_retires_rights() -> TestResult {
    withdrawn_trial_replacement(Withdrawal::InFlight).await
}

#[tokio::test]
async fn withdrawn_trial_after_failed_poll_retires_rights() -> TestResult {
    withdrawn_trial_replacement(Withdrawal::Failed).await
}

#[tokio::test]
async fn withdrawn_trial_after_unpolled_conflict_retires_rights() -> TestResult {
    withdrawn_trial_replacement(Withdrawal::Conflict).await
}

#[tokio::test]
async fn withdrawn_trial_retires_rights_despite_older_replacement_snapshot() -> TestResult {
    withdrawn_trial_replacement(Withdrawal::OlderSnapshot).await
}

#[tokio::test]
async fn returning_unpolled_trial_retains_rights_despite_older_snapshot() -> TestResult {
    let mut s = trial_with_independent_pair().await?;
    // Подтверждение сверяет замер с часами хаба, поэтому история начинается в прошлом.
    let confirmation_clock = s.clock;
    s.clock -= ChronoDuration::seconds(1_200);
    let older = Source::fresh(ACCOUNT);
    s.report(s.other, &[], &[s.independent, older], 21).await?;
    s.poll(s.other, older, 22, 50).await?;
    s.report(s.other, &[ACCOUNT], &[s.independent], 25).await?;

    s.clock += ChronoDuration::seconds(600);
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    let revision = card(&s, ACCOUNT, 1).await?.permissions.revision;
    grant(&s, ACCOUNT, revision).await?;
    let granted = card(&s, ACCOUNT, 2).await?.permissions;
    s.report(s.primary, &[ACCOUNT], &[], 3).await?;
    s.report(s.primary, &[], &[ORIGINAL], 4).await?;
    let primary = s.primary;
    s.clock = confirmation_clock;
    s.poll(primary, ORIGINAL, 5, 50).await?;
    confirm_trial(&s, primary, ORIGINAL).await?;
    poll_activated(&mut s, ORIGINAL, primary).await?;

    assert_paid_access(&s, s.other, s.independent).await?;
    let auto = paid_probe(&s, primary, ORIGINAL, Actor::Owner, AccountIntent::Auto).await;
    let delegate = paid_probe(&s, primary, ORIGINAL, DELEGATE, explicit(ORIGINAL)).await;
    let current = card(&s, ACCOUNT, 5).await?.permissions;
    let preserved = current == granted;
    assert!(
        auto.is_ok() && delegate.is_ok() && preserved,
        "returning trial lost rights: auto={auto:?}, delegate={delegate:?}, preserved={preserved}"
    );
    Ok(())
}

#[tokio::test]
async fn withdrawn_pre_upgrade_trial_uses_successful_snapshot_for_replacement() -> TestResult {
    let (mut s, _) = empty_scenario().await?;
    s.clock -= ChronoDuration::seconds(600);
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    s.poll(s.primary, ORIGINAL, 1, 50).await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    s.report(s.primary, &[ACCOUNT], &[], 4).await?;

    // На момент обновления выбранный источник уже исчез, остался лишь замер.
    sqlx::query(
        "update go_usage_poll_state set last_selected_profile_id=null
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(s.owner)
    .bind(ACCOUNT)
    .execute(&s.pool)
    .await?;
    let replacement = Source::fresh(ACCOUNT);
    s.report(s.other, &[], &[replacement], 5).await?;
    assert_trial_permissions_retired(&s, granted.revision, 6).await
}

#[sqlx::test(migrations = false)]
async fn upgrade_keeps_selected_trial_with_non_ready_competitor(pool: PgPool) -> TestResult {
    let through = |version| sqlx::migrate::Migrator {
        migrations: crate::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version <= version)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    through(213).run(&pool).await?;
    let (mut s, _) = empty_scenario_in_pool(pool).await?;
    s.report(s.primary, &[], &[ORIGINAL], 0).await?;
    let granted = s.save_rights(ACCOUNT, true, 0).await?;
    let replacement = Source::fresh(ACCOUNT);
    s.apply_report(
        s.other,
        &[],
        &GoDeclarations {
            schema_version: SCHEMA_VERSION,
            sources: vec![GoSourceDeclaration {
                account: ACCOUNT.into(),
                profile_id: replacement.profile.to_string(),
                binding_revision: replacement.revision.to_string(),
                source_state: GoSourceState::Overpermissive as i32,
            }],
            launches: vec![],
        },
        3,
    )
    .await?;
    through(225).run(&s.pool).await?;
    let selected: (Uuid, Uuid, Uuid, Option<i64>) = sqlx::query_as(
        "select source_machine_id, source_profile_id, source_binding_revision, last_success_attempt
           from go_usage_poll_state where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(s.owner)
    .bind(ACCOUNT)
    .fetch_one(&s.pool)
    .await?;
    assert_eq!(
        selected,
        (s.primary, ORIGINAL.profile, ORIGINAL.revision, None)
    );
    let mut conn = s.pool.acquire().await?;
    assert!(
        go_usage::load_latest_snapshot_in_tx(&mut conn, s.owner, ACCOUNT)
            .await?
            .is_none()
    );
    drop(conn);

    through(226).run(&s.pool).await?;
    // После миграции хаб открывает соединения без планов запросов старой схемы.
    let options = s.pool.connect_options();
    s.pool.close().await;
    s.pool = PgPool::connect_with((*options).clone()).await?;
    let retained: Option<Uuid> = sqlx::query_scalar(
        "select last_selected_profile_id from go_usage_poll_state
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(s.owner)
    .bind(ACCOUNT)
    .fetch_one(&s.pool)
    .await?;
    assert_eq!(card(&s, ACCOUNT, 4).await?.permissions, granted);
    s.report(s.primary, &[ACCOUNT], &[], 5).await?;
    s.report(s.other, &[ACCOUNT], &[replacement], 6).await?;

    let current = card(&s, ACCOUNT, 7).await?.permissions;
    let stale = s.save_rights(ACCOUNT, true, granted.revision).await;
    let retained_p = retained == Some(ORIGINAL.profile);
    let rights_closed = !current.auto_enabled && !current.delegates_allowed;
    let stale_rejected = matches!(stale, Err(go_sources::GoSourcesError::RevisionConflict(revision))
        if revision == current.revision && revision > granted.revision);
    assert!(
        retained_p && rights_closed && stale_rejected,
        "upgrade lost selected trial: retained_p={retained_p}, rights_closed={rights_closed}, stale_rejected={stale_rejected}"
    );
    Ok(())
}
