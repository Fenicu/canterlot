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
    for (machine, source) in [(s.primary, source), (s.other, s.independent)] {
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
    Ok((s, source))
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
