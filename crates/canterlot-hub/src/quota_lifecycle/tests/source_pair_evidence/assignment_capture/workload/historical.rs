use super::*;
use crate::quota_turns::TurnWorkload;

type Counts = (u64, u64, u64);

impl Fixture {
    async fn history(&self, account: &str) -> ValueResult<(TurnWorkload, Counts)> {
        let pair = QuotaPair::new(GO_SUBSCRIPTION, account)?;
        let mut tx = crate::db::begin(&self.pool).await?;
        let actual = historical_snapshot(&mut tx, self.owner, &pair).await?;
        assert_eq!(
            actual.0,
            quota_turns::turn_workload_in_tx(&mut tx, self.owner, &pair).await?
        );
        tx.rollback().await?;
        Ok(actual)
    }

    async fn possible(&self, account: &str) -> ValueResult<Counts> {
        Ok(self.history(account).await?.1)
    }
}

async fn historical_snapshot(
    conn: &mut sqlx::PgConnection,
    owner: Uuid,
    pair: &QuotaPair,
) -> ValueResult<(TurnWorkload, Counts)> {
    let snapshot = quota_turns::history::historical_workload_in_tx(conn, owner, pair).await?;
    let counts = snapshot.additional.iter().fold((0, 0, 0), |acc, source| {
        (
            acc.0 + source.live_paid,
            acc.1 + source.unreflected_paid,
            acc.2 + source.purged_paid,
        )
    });
    Ok((snapshot.base, counts))
}

#[tokio::test]
async fn historical_workload_controls_exclude_independent_free_cancelled_and_foreign_units()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (fixture, a, b) = workload_fixture(pool).await?;
    fixture.confirm(&b, false, true).await?;
    let independent = fixture.workload_turn(&a, "private-independent").await?;
    let c = fixture.endpoint("go-gamma").await?;
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    let free = fixture
        .assignment_command(&c, TurnBilling::Free, false)
        .await?;
    fixture.register(&free, true).await?;
    let cancelled = fixture
        .assignment_command(&c, TurnBilling::Paid, false)
        .await?;
    fixture.register(&cancelled, true).await?;
    let mut tx = crate::db::begin(&fixture.pool).await?;
    quota_turns::cancel_turn_before_transmission_in_tx(
        &mut tx,
        fixture.owner,
        cancelled.turn_id,
        at(12),
    )
    .await?;
    tx.commit().await?;
    assert_eq!(fixture.possible(b.account).await?, (0, 0, 0));
    let mut conn = fixture.pool.acquire().await?;
    let unrelated = QuotaPair::new("kimi", a.account)?;
    assert_eq!(
        historical_snapshot(&mut conn, fixture.owner, &unrelated).await?,
        (TurnWorkload::default(), (0, 0, 0))
    );
    let (a_base, extra) = fixture.history(a.account).await?;
    assert_eq!((a_base.active_paid, extra), (1, (0, 0, 0)));
    let (c_base, _) = fixture.history(c.account).await?;
    assert_eq!((c_base.free, c_base.active_paid), (1, 0));
    assert!(
        fixture
            .settle(&independent, true)
            .await?
            .advanced_completion()
    );
    assert_eq!(fixture.possible(b.account).await?, (0, 0, 0));

    let (owner, _) = seed_machine(&fixture.pool, "opencode", "owner").await;
    let foreign = Fixture {
        pool: fixture.pool.clone(),
        owner,
        restore: fixture.restore,
    };
    assert_eq!(
        foreign.history(a.account).await?,
        (TurnWorkload::default(), (0, 0, 0))
    );
    Ok(())
}

#[tokio::test]
async fn historical_workload_keeps_original_cutoff_through_purge_rotation_and_replacement()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (mut fixture, a, mut b) = workload_fixture(pool).await?;
    let a1 = fixture.workload_turn(&a, "private-early").await?;
    fixture.confirm(&b, false, true).await?;
    let a2 = fixture.workload_turn(&a, "private-late").await?;
    let mut tx = crate::db::begin(&fixture.pool).await?;
    quota_turns::mark_turn_uncertain_in_tx(&mut tx, fixture.owner, a1.turn_id, at(13)).await?;
    tx.commit().await?;
    let mut tx = crate::db::begin(&fixture.pool).await?;
    quota_turns::archive_purged_workload_in_tx(&mut tx, fixture.owner, a2.conversation_id).await?;
    tx.rollback().await?;
    assert!(fixture.archived().await?.is_empty());

    let mut seen = vec![fixture.possible(b.account).await?];
    b.source.binding_revision = Uuid::now_v7();
    fixture.report(&b, true).await?;
    assert!(fixture.capture(&b).await?.is_some());
    seen.push(fixture.possible(b.account).await?);
    fixture.purge_turn(&a1, "private-early").await?;
    fixture.purge_turn(&a2, "private-late").await?;
    fixture.report(&a, false).await?;
    seen.push(fixture.possible(b.account).await?);
    let mut c = fixture.endpoint("go-gamma").await?;
    fixture.prepare(&c).await?;
    fixture.confirm(&c, false, true).await?;
    seen.push(fixture.possible(c.account).await?);
    let mut conn = fixture.pool.acquire().await?;
    let c_pair = QuotaPair::new(GO_SUBSCRIPTION, c.account)?;
    let c_snapshot =
        quota_turns::history::historical_workload_in_tx(&mut conn, fixture.owner, &c_pair).await?;
    assert_eq!(c_snapshot.additional.len(), 1);
    let source = &c_snapshot.additional[0];
    assert_eq!(source.account, a.account);
    assert_eq!(source.profile_id, Some(a.source.profile_id));
    assert_eq!(source.confirmed_pin_id, fixture.archived().await?[0].1);
    let (base, extra) = fixture.history(a.account).await?;
    assert_eq!((base.active_paid, base.uncertain_paid), (2, 2));
    assert_eq!(extra, (0, 0, 0));

    c.source.profile_id = Uuid::now_v7();
    c.source.binding_revision = Uuid::now_v7();
    fixture.report(&c, true).await?;
    assert!(fixture.capture(&c).await?.is_none());
    seen.push(fixture.possible(c.account).await?);
    let old_b = b.source;
    b.source.profile_id = Uuid::now_v7();
    b.source.binding_revision = Uuid::now_v7();
    fixture.report(&b, true).await?;
    assert!(fixture.capture(&b).await?.is_none());
    seen.push(fixture.possible(b.account).await?);
    b.source = old_b;

    fixture.restore = Uuid::now_v7();
    sqlx::query("update installation set restore_generation=$1")
        .bind(fixture.restore)
        .execute(&fixture.pool)
        .await?;
    fixture.report(&b, true).await?;
    seen.push(fixture.possible(b.account).await?);

    assert_eq!(
        seen,
        [
            (1, 0, 0),
            (1, 0, 0),
            (0, 0, 1),
            (0, 0, 2),
            (0, 0, 2),
            (0, 0, 2),
            (0, 0, 2),
        ],
        "historical workload must follow original assignment evidence"
    );
    Ok(())
}

#[tokio::test]
async fn historical_workload_counts_cross_label_uuid_once_and_retires_covered_completion()
-> TestResult {
    let pool = crate::testkit::db().await;
    let (fixture, a, b) = workload_fixture(pool).await?;
    let completed = fixture.workload_turn(&a, "private-completed").await?;
    let archived = fixture.workload_turn(&a, "private-archived").await?;
    let assigned = fixture
        .assignment_command(&a, TurnBilling::Paid, false)
        .await?;
    fixture.register(&assigned, true).await?;
    let mut alias = fixture.endpoint("go-alias").await?;
    alias.source.profile_id = a.source.profile_id;
    fixture.prepare(&alias).await?;
    fixture.confirm(&alias, false, true).await?;
    let mut seen = vec![fixture.possible(alias.account).await?];
    fixture.settle(&completed, false).await?;
    seen.push(fixture.possible(alias.account).await?);
    assert!(
        fixture
            .settle(&completed, true)
            .await?
            .advanced_completion()
    );
    fixture.purge_turn(&archived, "private-archived").await?;
    let (base, extra) = fixture.history(alias.account).await?;
    seen.push(extra);
    assert_eq!(
        (
            base.active_paid,
            base.uncertain_paid,
            base.awaiting_reflection_paid
        ),
        (1, 1, 0)
    );
    fixture.confirm(&b, false, true).await?;
    seen.push(fixture.possible(b.account).await?);

    let spec = fixture.workload_poll(&a, 20).await?;
    publish_poll_snapshot_with_restore(&fixture.pool, &spec, fixture.restore).await?;
    seen.push(fixture.possible(alias.account).await?);
    assert_eq!(fixture.history(alias.account).await?.0.active_paid, 1);
    assert_eq!(
        seen,
        [(3, 0, 0), (3, 0, 0), (1, 1, 0), (1, 1, 1), (1, 0, 0)],
        "cross-label live and completed work is additional while a same-UUID archive is already in base"
    );
    Ok(())
}

#[tokio::test]
async fn historical_workload_retry_covers_only_its_own_pre_attempt_work() -> TestResult {
    let pool = crate::testkit::db().await;
    let (fixture, a, b) = workload_fixture(pool).await?;
    let first = fixture.workload_turn(&a, "private-first").await?;
    let third = fixture.workload_turn(&a, "private-third").await?;
    fixture.confirm(&b, false, true).await?;
    let second = fixture.workload_turn(&a, "private-second").await?;
    let fourth = fixture.workload_turn(&a, "private-fourth").await?;

    let spec = fixture.workload_poll(&a, 20).await?;
    let failed = start_poll_snapshot(&fixture.pool, &spec, fixture.restore).await?;
    assert_eq!(failed.completion_boundary, 0);
    for turn in [&first, &second] {
        assert!(fixture.settle(turn, true).await?.advanced_completion());
    }
    let post: Vec<i64> = sqlx::query_scalar(
        "select post_paid from go_completed_paid_workload
          where owner_id=$1 and provider='opencode' and account=$2 order by earliest_seq",
    )
    .bind(fixture.owner)
    .bind(a.account)
    .fetch_all(&fixture.pool)
    .await?;
    assert_eq!(post, [1, 1]);
    let reply = GoUsagePollResult {
        account: failed.request.account.clone(),
        profile_id: failed.request.profile_id.to_string(),
        binding_revision: failed.request.binding_revision.to_string(),
        attempt: failed.request.attempt,
        restore_generation: failed.request.restore_generation.to_string(),
        connection_id: failed.request.connection_id.to_string(),
        success: None,
        failure: Some(GoUsagePollFailure {
            code: GoUsagePollFailureCode::Network as i32,
            retry_after_seconds: None,
        }),
    };
    let mut tx = crate::db::begin(&fixture.pool).await?;
    let failure = go_usage::record_reply_in_tx(
        &mut tx,
        PollReplyTrust {
            owner_id: spec.owner,
            connection: connection(spec.machine),
            restore_generation: fixture.restore,
            hub_received_at: spec.received_at,
            next_due_at: spec.next_due_at,
        },
        &reply,
    )
    .await?;
    assert!(matches!(failure, RecordedPollReply::Failed { .. }));
    tx.commit().await?;

    let after_failure = fixture.possible(b.account).await?;
    let retry = fixture.workload_poll(&a, 40).await?;
    let poll = start_poll_snapshot(&fixture.pool, &retry, fixture.restore).await?;
    assert_eq!(poll.completion_boundary, 2);
    for turn in [&third, &fourth] {
        assert!(fixture.settle(turn, true).await?.advanced_completion());
    }
    let before_success = fixture.possible(b.account).await?;
    record_poll_snapshot(&fixture.pool, &retry, fixture.restore, &poll).await?;
    let after_success = fixture.possible(b.account).await?;
    assert_eq!(
        fixture.history(a.account).await?.0.awaiting_reflection_paid,
        2
    );
    assert_eq!(
        [after_failure, before_success, after_success],
        [(1, 1, 0), (0, 2, 0), (0, 1, 0)],
        "failed attempts retain workload and retries cover only pre-attempt work"
    );
    Ok(())
}
