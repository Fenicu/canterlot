use super::*;
use canterlot_hub::session::CAPABILITY_PROVIDER_CREDITS_V1;
use serde_json::Value;

fn quota(
    provider: &str,
    account: &str,
    used: u32,
    five_hour: Option<u32>,
    plan: &str,
    at: DateTime<Utc>,
) -> pb::LimitsReport {
    let mut report = pb::LimitsReport {
        observations: vec![reading(
            provider,
            account,
            pb::LimitWindow::Weekly,
            used,
            at,
        )],
        plans: vec![pb::ProviderPlan {
            provider: provider.into(),
            account: account.into(),
            plan: plan.into(),
            observed_machine_ms: millis(at),
        }],
        ..Default::default()
    };
    if provider == GO {
        report.observations.push(reading(
            provider,
            account,
            pb::LimitWindow::Monthly,
            used - 10,
            at,
        ));
    }
    if let Some(used) = five_hour {
        report.observations.push(reading(
            provider,
            account,
            pb::LimitWindow::FiveHour,
            used,
            at,
        ));
    } else {
        report.absent.push(pb::LimitAbsence {
            provider: provider.into(),
            account: account.into(),
            window: pb::LimitWindow::FiveHour as i32,
            observed_machine_ms: millis(at),
        });
    }
    report
}

#[derive(Debug, PartialEq)]
struct GoState {
    limits: Value,
    plan: Value,
    history: Vec<Value>,
}

async fn go_state(pool: &PgPool) -> GoState {
    let (limits, plan) = sqlx::query_as(
        "select to_jsonb(p), to_jsonb(t) from provider_limits p
           join provider_plans t using(provider,account)
          where p.provider=$1 and p.account=$2",
    )
    .bind(GO)
    .bind(ADDRESS)
    .fetch_one(pool)
    .await
    .unwrap();
    let history = sqlx::query_scalar(
        "select to_jsonb(s) from limit_snapshots s where provider=$1 and account=$2 order by id",
    )
    .bind(GO)
    .bind(ADDRESS)
    .fetch_all(pool)
    .await
    .unwrap();
    GoState {
        limits,
        plan,
        history,
    }
}

async fn wait_for_advisory(pool: &PgPool, holder: i32) -> i32 {
    within("weekly Go advisory wait", async {
        loop {
            let waiter = sqlx::query_scalar(
                "select pid from pg_stat_activity where datname=current_database()
                 and wait_event_type='Lock' and wait_event='advisory'
                 and query like '%pg_advisory_xact_lock%canterlot:limit-pair:%'
                 and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = waiter {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
}

#[tokio::test]
async fn contradiction_during_weekly_go_advisory_wait_preserves_independent_claude() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let owner = hub.installation.owner_id;
    let mut peer = connect(&pool, &hub, wire::GO).await;
    peer.announce(ADDRESS).await;
    peer.catalog(catalog("1.78.1", &[(CLAUDE, OWNER), (GO, ADDRESS)]))
        .await;
    if !peer.frames.iter().any(allowed) {
        peer.until("healthy Go allowing status", allowed).await;
    }
    let at = align_clock(&pool, &mut peer).await;
    for (provider, account, used, plan) in [
        (GO, ADDRESS, 326, "Synthetic Go before"),
        (CLAUDE, OWNER, 441, "Synthetic Claude before"),
    ] {
        peer.send(Up::LimitsReport(quota(
            provider,
            account,
            used,
            Some(196),
            plan,
            at,
        )))
        .await;
        peer.snapshot(provider, account, used).await;
    }
    let before = go_state(&pool).await;
    assert_eq!(before.history.len(), 3);
    assert_eq!(before.plan["plan"], "Synthetic Go before");

    let mut advisory = pool.begin().await.unwrap();
    let holder: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *advisory)
        .await
        .unwrap();
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended(
            'canterlot:limit-pair:' || $1::text || ':' || $2 || ':' || $3, 0))",
    )
    .bind(owner)
    .bind(GO)
    .bind(ADDRESS)
    .execute(&mut *advisory)
    .await
    .unwrap();

    let later = at + TimeDelta::seconds(3);
    let mut mixed = quota(GO, ADDRESS, 974, None, "Disputed Go", later);
    let claude = quota(CLAUDE, OWNER, 537, Some(211), "Current Claude", later);
    mixed.observations.extend(claude.observations);
    mixed.plans.extend(claude.plans);
    peer.send(Up::LimitsReport(mixed)).await;
    let waiter = wait_for_advisory(&pool, holder).await;
    let row = sqlx::query(
        "select provider from provider_limits where provider=$1 and account=$2 for update nowait",
    )
    .bind(GO)
    .bind(ADDRESS)
    .fetch_one(&pool)
    .await
    .expect_err("fixture Go provider row should already be held");
    assert_eq!(
        row.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("55P03"),
    );
    eprintln!("weekly Go advisory waiter {waiter} already holds the Go provider row");

    // Объявление обрабатывается в Control до следующего ответа на heartbeat.
    peer.announce("contradiction").await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    assert_eq!(
        hub.registry.connection_id(peer.machine),
        Some(peer.connection)
    );
    assert_eq!(wait_for_advisory(&pool, holder).await, waiter);
    eprintln!("contradiction fenced on Control while the same report still waited");
    advisory.rollback().await.unwrap();

    peer.snapshot(CLAUDE, OWNER, 537).await;
    let current = limits::current_for(&mut pool.acquire().await.unwrap(), Some((CLAUDE, OWNER)))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(current.weekly.unwrap().used_permille, 537);
    assert_eq!(current.five_hour.unwrap().used_permille, 211);
    let plan: String =
        sqlx::query_scalar("select plan from provider_plans where provider=$1 and account=$2")
            .bind(CLAUDE)
            .bind(OWNER)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(plan, "Current Claude");
    let after = go_state(&pool).await;
    eprintln!(
        "after contradiction: Go weekly {} -> {}, Go plan {} -> {}, Go history {} -> {}; Claude weekly=537 five-hour=211 plan={plan}",
        before.limits["weekly_used_permille"],
        after.limits["weekly_used_permille"],
        before.plan["plan"],
        after.plan["plan"],
        before.history.len(),
        after.history.len(),
    );
    peer.fence(&hub, "same Control after mixed commit").await;
    drop(peer);
    finish(hub).await;
    assert_eq!(
        after, before,
        "disputed Go report changed stored pair or histories"
    );
}

fn metadata(provider: &str, count: u32, at: DateTime<Utc>, days: i64) -> pb::LimitsReport {
    pb::LimitsReport {
        credentials: vec![pb::ProviderCredential {
            provider: provider.into(),
            observed_machine_ms: millis(at),
            expires_at_ms: millis(at + TimeDelta::days(days)),
        }],
        provider_credits: vec![pb::ProviderCredits {
            provider: provider.into(),
            observed_machine_ms: millis(at),
            resets_known: true,
            reset_count: count,
            ..Default::default()
        }],
        ..Default::default()
    }
}

async fn codex_metadata(pool: &PgPool, machine: Uuid) -> (Value, Value) {
    sqlx::query_as(
        "select to_jsonb(r), to_jsonb(c)
           from provider_credits r join provider_credentials c using(machine_id,provider)
          where machine_id=$1 and provider='codex'",
    )
    .bind(machine)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn claude_only_scope_cannot_overwrite_codex_credits_or_credential_expiry() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(
        &pool,
        &hub,
        &["exec_v1", "pilot_v1", CAPABILITY_PROVIDER_CREDITS_V1],
    )
    .await;
    peer.catalog(catalog("1.78.1", &[(CLAUDE, OWNER), (CODEX, OWNER)]))
        .await;
    let at = align_clock(&pool, &mut peer).await;
    let mut positive = metadata(CODEX, 2, at, 4);
    positive
        .observations
        .push(reading(CODEX, OWNER, pb::LimitWindow::Weekly, 361, at));
    peer.send(Up::LimitsReport(positive)).await;
    peer.snapshot(CODEX, OWNER, 361).await;
    let before = codex_metadata(&pool, peer.machine).await;
    assert_eq!(before.0["reset_count"], 2);
    let expected: DateTime<Utc> = serde_json::from_value(before.1["expires_at"].clone()).unwrap();
    assert_eq!(expected, at + TimeDelta::days(4));

    peer.catalog(catalog("1.78.1", &[(CLAUDE, OWNER)])).await;
    let live_catalog: Vec<String> = sqlx::query_scalar(
        "select provider from machine_harnesses where machine_id=$1 order by provider",
    )
    .bind(peer.machine)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(live_catalog, [CLAUDE]);

    let later = at + TimeDelta::seconds(4);
    let mut mixed = metadata(CODEX, 7, later, 11);
    mixed
        .credentials
        .extend(metadata(CLAUDE, 0, later, 8).credentials);
    mixed
        .observations
        .push(reading(CLAUDE, OWNER, pb::LimitWindow::Weekly, 659, later));
    peer.send(Up::LimitsReport(mixed)).await;
    peer.snapshot(CLAUDE, OWNER, 659).await;
    let expiry: DateTime<Utc> = sqlx::query_scalar(
        "select expires_at from provider_credentials where machine_id=$1 and provider=$2",
    )
    .bind(peer.machine)
    .bind(CLAUDE)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(expiry, later + TimeDelta::days(8));
    let after = codex_metadata(&pool, peer.machine).await;
    let credits_preserved = before.0 == after.0;
    let expiry_preserved = before.1 == after.1;
    eprintln!(
        "Claude-only scope: valid Claude expiry and weekly committed; Codex credits {} -> {}, Codex expiry preserved={expiry_preserved}",
        before.0["reset_count"], after.0["reset_count"],
    );
    peer.fence(&hub, "Control after metadata report").await;
    drop(peer);
    finish(hub).await;

    assert!(
        credits_preserved && expiry_preserved,
        "unreported Codex metadata changed: credits preserved={credits_preserved}, expiry preserved={expiry_preserved}",
    );
}
