use super::*;
use canterlot_hub::session::CAPABILITY_PROVIDER_CREDITS_V1;

const CLAUDE_PAIR: Pair<'static> = (CLAUDE, OWNER);
const GO_PAIR: Pair<'static> = (GO, FIRST);
const CODEX_A: Pair<'static> = (CODEX, FIRST);
const CODEX_B: Pair<'static> = (CODEX, SECOND);
const PAIR_WRITE: &str =
    "%select provider from provider_limits where provider=$1 and account=$2 for update%";
const STATUS_READ: &str = "%from provider_status order by provider%";

fn plan(name: &str, at: DateTime<Utc>) -> pb::ProviderPlan {
    pb::ProviderPlan {
        provider: GO.into(),
        account: FIRST.into(),
        plan: name.into(),
        observed_machine_ms: millis(at),
    }
}

async fn go_plan(pool: &PgPool) -> Option<(String, DateTime<Utc>)> {
    sqlx::query_as("select plan, observed_at from provider_plans where provider=$1 and account=$2")
        .bind(GO)
        .bind(FIRST)
        .fetch_optional(pool)
        .await
        .unwrap()
}

fn allowing(frame: &Down) -> bool {
    matches!(frame, Down::GoLegacySuppression(s) if s.account == FIRST && !s.suppressed)
}

async fn retire(hub: &TestHub, peer: Peer) {
    let sender = hub.registry.command_sender(peer.machine).unwrap();
    drop(peer);
    within("previous peer retired", sender.closed()).await;
}

// Старые окна и план принадлежат обычному маршруту, который уже работал.
async fn legacy_go(pool: &PgPool, hub: &TestHub) {
    let mut previous = connect(pool, hub, "previous-legacy", wire::PILOT).await;
    commit_catalog(pool, &mut previous, "previous", &[CLAUDE_PAIR, GO_PAIR]).await;
    observe(&mut previous, "previous Go catalog", |f| {
        snapshot(f, GO_PAIR)
    })
    .await;
    let at = clock(pool, &mut previous).await - TimeDelta::minutes(1);
    applied(
        send_report(
            hub,
            &previous,
            pb::LimitsReport {
                observations: vec![reading(GO_PAIR, 195, at), reading(CLAUDE_PAIR, 210, at)],
                plans: vec![plan("Synthetic Previous", at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(weekly(pool, GO_PAIR).await, Some(195));
    assert_eq!(go_plan(pool).await.unwrap().0, "Synthetic Previous");
    retire(hub, previous).await;
}

async fn hold_claude(pool: &PgPool) -> (Transaction<'static, Postgres>, i32) {
    let mut tx = pool.begin().await.unwrap();
    let holder = backend(&mut tx).await;
    sqlx::query("select provider from provider_limits where provider=$1 and account=$2 for update")
        .bind(CLAUDE)
        .bind(OWNER)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    (tx, holder)
}

#[tokio::test]
async fn queued_mixed_report_cannot_gain_go_after_its_control_intake() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    legacy_go(&pool, &hub).await;
    let mut peer = connect(&pool, &hub, "go-intake", wire::GO).await;
    commit_catalog(
        &pool,
        &mut peer,
        "before-announcement",
        &[CLAUDE_PAIR, GO_PAIR],
    )
    .await;
    observe(&mut peer, "Claude catalog", |f| snapshot(f, CLAUDE_PAIR)).await;
    let at = clock(&pool, &mut peer).await;
    assert_eq!(
        poll(&pool, &hub, GO_PAIR, true).await,
        PollRequest::NoMachine
    );
    let before = (history(&pool, GO_PAIR).await, go_plan(&pool).await);
    assert_eq!(before.0, vec![195]);

    let (lock, holder) = hold_claude(&pool).await;
    let preceding = send_reading(&hub, &peer, CLAUDE_PAIR, 370, at).await;
    let waiter = blocked(&pool, holder, PAIR_WRITE).await;
    let next = at + TimeDelta::seconds(4);
    let mut entered = hub.limits_report_reached(peer.connection, Some(millis(next)));
    // Смешанный отчёт имеет другой набор ключей и ждёт за уже начатым отчётом.
    let mixed = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE_PAIR, 482, next), reading(GO_PAIR, 725, next)],
            plans: vec![plan("Synthetic Queued", next)],
            ..Default::default()
        },
    )
    .await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    assert!(matches!(
        entered.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    peer.announce(FIRST).await;
    observe(&mut peer, "Go authorized after queued intake", allowing).await;
    observe(&mut peer, "legacy Go snapshot", |f| snapshot(f, GO_PAIR)).await;
    assert_eq!(poll(&pool, &hub, GO_PAIR, true).await, PollRequest::Sent);
    assert_eq!(blocked(&pool, holder, PAIR_WRITE).await, waiter);
    lock.rollback().await.unwrap();

    applied(preceding).await;
    within("mixed report handler after preceding report", entered)
        .await
        .unwrap();
    applied(mixed).await;
    let after = (history(&pool, GO_PAIR).await, go_plan(&pool).await);
    let current = weekly(&pool, GO_PAIR).await;
    let claude = history(&pool, CLAUDE_PAIR).await;
    eprintln!("after mixed report: Claude={claude:?}, Go={after:?}, current Go={current:?}");

    let fresh = next + TimeDelta::seconds(4);
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(GO_PAIR, 810, fresh)],
                plans: vec![plan("Synthetic Fresh", fresh)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    peer.snapshot(GO, FIRST, 810).await;
    assert_eq!(go_plan(&pool).await.unwrap().0, "Synthetic Fresh");
    peer.fence(&hub, "Control after fresh Go").await;
    finish(hub, peer).await;
    assert_eq!(claude, vec![210, 370, 482]);
    assert_eq!(current, Some(195), "queued Go changed the current window");
    assert_eq!(
        after, before,
        "queued Go rewrote historical windows or plan"
    );
}

fn credits(count: u32, at: DateTime<Utc>) -> pb::ProviderCredits {
    pb::ProviderCredits {
        provider: CODEX.into(),
        observed_machine_ms: millis(at),
        reset_count: count,
        resets_known: true,
        ..Default::default()
    }
}

async fn projected_credits(pool: &PgPool, hub: &TestHub, account: &str) -> Option<u32> {
    limits::credits(
        &mut pool.acquire().await.unwrap(),
        hub.installation.owner_id,
        CODEX,
        account,
    )
    .await
    .unwrap()
    .and_then(|c| c.reset_count)
}

async fn stored_credits(pool: &PgPool, peer: &Peer) -> (i64, DateTime<Utc>) {
    sqlx::query_as(
        "select reset_count,observed_at from provider_credits where machine_id=$1 and provider=$2",
    )
    .bind(peer.machine)
    .bind(CODEX)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn queued_codex_metadata_cannot_follow_a_later_relabel() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let caps = &["exec_v1", "pilot_v1", CAPABILITY_PROVIDER_CREDITS_V1];
    let mut peer = connect(&pool, &hub, "codex-intake", caps).await;
    commit_catalog(&pool, &mut peer, "codex-first", &[CLAUDE_PAIR, CODEX_A]).await;
    observe(&mut peer, "old Codex label", |f| snapshot(f, CODEX_A)).await;
    let at = clock(&pool, &mut peer).await;
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(CLAUDE_PAIR, 219, at), reading(CODEX_A, 310, at)],
                provider_credits: vec![credits(2, at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    assert_eq!(projected_credits(&pool, &hub, FIRST).await, Some(2));
    let before = stored_credits(&pool, &peer).await;

    let (lock, holder) = hold_claude(&pool).await;
    let preceding = send_reading(&hub, &peer, CLAUDE_PAIR, 420, at + TimeDelta::seconds(4)).await;
    let waiter = blocked(&pool, holder, PAIR_WRITE).await;
    let next = at + TimeDelta::seconds(8);
    let mut entered = hub.limits_report_reached(peer.connection, Some(millis(next)));
    let mixed = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE_PAIR, 613, next), reading(CODEX_B, 723, next)],
            provider_credits: vec![credits(7, next)],
            ..Default::default()
        },
    )
    .await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    assert!(matches!(
        entered.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    commit_catalog(&pool, &mut peer, "codex-second", &[CLAUDE_PAIR, CODEX_B]).await;
    observe(&mut peer, "live Codex relabel", |f| snapshot(f, CODEX_B)).await;
    assert_eq!(
        poll(&pool, &hub, CODEX_A, true).await,
        PollRequest::NoMachine
    );
    assert_eq!(poll(&pool, &hub, CODEX_B, true).await, PollRequest::Sent);
    assert_eq!(blocked(&pool, holder, PAIR_WRITE).await, waiter);
    lock.rollback().await.unwrap();

    applied(preceding).await;
    within("mixed metadata handler after relabel", entered)
        .await
        .unwrap();
    applied(mixed).await;
    let after = stored_credits(&pool, &peer).await;
    let projected = projected_credits(&pool, &hub, SECOND).await;
    let claude = history(&pool, CLAUDE_PAIR).await;
    let old = history(&pool, CODEX_A).await;
    let new = history(&pool, CODEX_B).await;
    eprintln!(
        "Codex metadata before={before:?} after={after:?}, projected={projected:?}, histories={old:?}/{new:?}"
    );

    let fresh = next + TimeDelta::seconds(4);
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(CODEX_B, 824, fresh)],
                provider_credits: vec![credits(11, fresh)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    peer.snapshot(CODEX, SECOND, 824).await;
    assert_eq!(projected_credits(&pool, &hub, SECOND).await, Some(11));
    peer.fence(&hub, "Control after fresh Codex").await;
    finish(hub, peer).await;
    assert_eq!(claude, vec![219, 420, 613]);
    assert_eq!(old, vec![310]);
    assert!(
        new.is_empty(),
        "queued Codex acquired the new label: {new:?}"
    );
    assert_eq!(
        after, before,
        "queued Codex metadata was written under a new binding"
    );
    assert_ne!(projected, Some(7));
}

async fn pending_catalog(pool: PgPool, repeat: bool) {
    let hub = start(&pool).await;
    // Каталог дублёра оставляет пары известными владельцу. Блокируется загрузка
    // снимка после фиксации, поэтому CJ по-прежнему подтверждает новый каталог.
    legacy_go(&pool, &hub).await;
    let mut peer = connect(&pool, &hub, "pending-intake", wire::GO).await;
    if repeat {
        commit_catalog(&pool, &mut peer, "established", &[CLAUDE_PAIR]).await;
        observe(&mut peer, "established healthy snapshot", |f| {
            snapshot(f, CLAUDE_PAIR)
        })
        .await;
        peer.fence(&hub, "established catalog drained").await;
    }
    let at = clock(&pool, &mut peer).await;
    let mut lock = pool.begin().await.unwrap();
    let holder = backend(&mut lock).await;
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    commit_catalog(
        &pool,
        &mut peer,
        if repeat {
            "repeat-pending"
        } else {
            "first-pending"
        },
        &[CLAUDE_PAIR, GO_PAIR],
    )
    .await;
    let waiter = blocked(&pool, holder, STATUS_READ).await;
    let mut reached = hub.limits_report_reached(peer.connection, Some(millis(at)));
    let mut completion = send_report(
        &hub,
        &peer,
        pb::LimitsReport {
            observations: vec![reading(CLAUDE_PAIR, 535, at), reading(GO_PAIR, 740, at)],
            plans: vec![plan("Synthetic Pending", at)],
            ..Default::default()
        },
    )
    .await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    peer.announce(FIRST).await;
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    assert_eq!(
        poll(&pool, &hub, CLAUDE_PAIR, true).await,
        PollRequest::NoMachine
    );
    assert_eq!(
        poll(&pool, &hub, GO_PAIR, true).await,
        PollRequest::NoMachine
    );
    let early = peer
        .fence(&hub, "unrelated Control command during snapshot load")
        .await;

    // Раннее завершение диагностирует потерю факта в исходной версии. Реализация,
    // дожидающаяся снимка, вправе войти в обработчик или завершиться после снятия замка.
    let mut handled = false;
    let observed = tokio::time::timeout(Duration::from_secs(1), async {
        (&mut reached).await.unwrap();
        handled = true;
        (&mut completion).await.unwrap().unwrap();
    })
    .await
    .is_ok();
    assert_eq!(blocked(&pool, holder, STATUS_READ).await, waiter);
    let pending = (
        history(&pool, CLAUDE_PAIR).await,
        history(&pool, GO_PAIR).await,
    );
    let pending_plan = go_plan(&pool).await.unwrap().0;
    eprintln!(
        "repeat={repeat} handler_before_release={handled} completion_before_release={observed} histories={pending:?}"
    );
    lock.rollback().await.unwrap();

    if !handled {
        within("pending report enters handler after recovery", reached)
            .await
            .unwrap();
    }
    if !observed {
        applied(completion).await;
    }
    observe(
        &mut peer,
        "first snapshot after releasing its database read",
        |f| snapshot(f, CLAUDE_PAIR),
    )
    .await;
    observe(&mut peer, "Go becomes eligible after sync", allowing).await;
    observe(&mut peer, "Go snapshot after pending sync", |f| {
        snapshot(f, GO_PAIR)
    })
    .await;
    let recovered = (
        history(&pool, CLAUDE_PAIR).await,
        history(&pool, GO_PAIR).await,
        go_plan(&pool).await.unwrap().0,
    );
    eprintln!("repeat={repeat} recovered={recovered:?}");

    let fresh = at + TimeDelta::seconds(4);
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![
                    reading(CLAUDE_PAIR, 651, fresh),
                    reading(GO_PAIR, 851, fresh),
                ],
                plans: vec![plan("Synthetic Recovered", fresh)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    peer.snapshot(CLAUDE, OWNER, 651).await;
    observe(&mut peer, "fresh Go after recovery", |f| {
        matches!(f, Down::LimitsSnapshot(s) if snapshot(f, GO_PAIR) && s.current.iter().any(|w| w.used_permille == 851))
    }).await;
    assert_eq!(go_plan(&pool).await.unwrap().0, "Synthetic Recovered");
    assert_eq!(
        poll(&pool, &hub, CLAUDE_PAIR, false).await,
        PollRequest::Sent
    );
    peer.until("fresh poll after recovery", |f| {
        poll_for(f, CLAUDE_PAIR, false)
    })
    .await;
    peer.fence(&hub, "Control after catalog recovery").await;
    finish(hub, peer).await;

    assert!(
        !early
            .iter()
            .any(|f| matches!(f, Down::LimitsSnapshot(_) | Down::PollLimits(_)) || allowing(f))
    );
    assert_eq!(
        pending,
        (vec![210], vec![195]),
        "pending sync changed quota history"
    );
    assert_eq!(pending_plan, "Synthetic Previous");
    assert_eq!(
        recovered.1,
        vec![195],
        "Go acquired authority while waiting for sync"
    );
    assert_eq!(recovered.2, "Synthetic Previous");
    assert_eq!(
        recovered.0,
        vec![210, 535],
        "committed Claude intake was lost during snapshot sync"
    );
}

#[tokio::test]
async fn initial_committed_catalog_preserves_valid_intake_during_snapshot_load() {
    let pool = testkit::db().await;
    pending_catalog(pool, false).await;
}

#[tokio::test]
async fn repeat_committed_catalog_preserves_valid_intake_during_snapshot_load() {
    let pool = testkit::db().await;
    pending_catalog(pool, true).await;
}
