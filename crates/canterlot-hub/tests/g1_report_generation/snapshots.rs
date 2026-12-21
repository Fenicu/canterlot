use super::*;
use canterlot_hub::limits;
use canterlot_proto::worker::v1::control_down::Msg as Down;

const STATUS_READ: &str = "%from provider_status order by provider%";
const FORECAST_READ: &str = "%from limit_snapshots%";

async fn seed(pool: &PgPool, hub: &TestHub, peer: &Peer, provider: &str, account: &str, used: u16) {
    let now = db_now(pool).await;
    let mut tx = pool.begin().await.unwrap();
    let result = limits::record_observation_in_tx(
        &mut tx,
        hub.installation.owner_id,
        &limits::Observation {
            provider: provider.into(),
            account: account.into(),
            window: limits::Window::Weekly,
            used_permille: used,
            resets_at: Some(now + TimeDelta::days(4)),
            observed_at: now - TimeDelta::minutes(1),
            source: limits::ObservationSource::Poll,
            data_confidence: limits::DataConfidence::Exact,
            machine_id: peer.machine,
            execution_id: None,
        },
        now,
        &Default::default(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(result.snapshot_stored && result.provider_changed);
    tx.commit().await.unwrap();
}

fn is_snapshot(frame: &Down, provider: &str, account: &str) -> bool {
    matches!(frame, Down::LimitsSnapshot(s) if s.provider == provider && s.account == account)
}

async fn keep_owner_offerings(pool: &PgPool, hub: &TestHub) {
    // Уже известные владельцу пары не вызывают чтение статуса внутри
    // транзакции отчёта. Отдельная машина оставляет каталог и отключается.
    let mut standby = connect(pool, hub, wire::PILOT).await;
    standby
        .catalog(catalog("test-standby", &[(CLAUDE, FIRST), (CODEX, SECOND)]))
        .await;
    if !standby
        .frames
        .iter()
        .any(|frame| is_snapshot(frame, CODEX, SECOND))
    {
        standby
            .until("standby catalog delivered", |frame| {
                is_snapshot(frame, CODEX, SECOND)
            })
            .await;
    }
    let sender = hub.registry.command_sender(standby.machine).unwrap();
    drop(standby);
    within("standby Control retired", sender.closed()).await;
}

#[tokio::test]
async fn older_load_cannot_open_new_catalog_while_its_snapshot_is_blocked() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    keep_owner_offerings(&pool, &hub).await;
    let mut peer = connect(&pool, &hub, wire::PILOT).await;
    seed(&pool, &hub, &peer, CODEX, SECOND, 417).await;

    let mut old_lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *old_lock)
        .await
        .unwrap();
    let old_holder = backend(&mut old_lock).await;
    peer.catalog(catalog("test-a", &[(CLAUDE, FIRST)])).await;
    blocked(&pool, old_holder, STATUS_READ).await;

    // У A нет окон. Только B дойдёт до чтения истории под вторым замком.
    let mut new_lock = pool.begin().await.unwrap();
    sqlx::query("lock table limit_snapshots in access exclusive mode")
        .execute(&mut *new_lock)
        .await
        .unwrap();
    let new_holder = backend(&mut new_lock).await;
    peer.catalog(catalog("test-b", &[(CODEX, SECOND)])).await;
    let before_a_finishes = poll(&pool, &hub, CODEX, SECOND).await;

    old_lock.rollback().await.unwrap();
    blocked(&pool, new_holder, FORECAST_READ).await;
    let during_b_load = poll(&pool, &hub, CODEX, SECOND).await;
    let early = peer.fence(&hub, "Control during newer load").await;
    let early_poll = |frame: &Down| matches!(frame, Down::PollLimits(p) if p.provider == CODEX && p.account == SECOND);
    eprintln!(
        "B poll before A completion={before_a_finishes:?}; while B load is parked={during_b_load:?}; early receiver poll={}",
        early.iter().any(early_poll)
    );
    new_lock.rollback().await.unwrap();

    peer.snapshot(CODEX, SECOND, 417).await;
    assert_eq!(poll(&pool, &hub, CODEX, SECOND).await, PollRequest::Sent);
    peer.until("poll after B snapshot", early_poll).await;
    let late = peer.fence(&hub, "Control after newer load").await;
    finish(hub, peer).await;
    assert!(
        !early
            .iter()
            .chain(&late)
            .any(|frame| is_snapshot(frame, CLAUDE, FIRST)),
        "obsolete A snapshot reached the receiver"
    );
    assert_eq!(before_a_finishes, PollRequest::NoMachine);
    assert_eq!(
        (during_b_load, early.iter().any(early_poll)),
        (PollRequest::NoMachine, false),
        "A completion opened B while the B snapshot still waited"
    );
}

#[tokio::test]
async fn returning_to_the_same_label_only_hands_off_its_current_snapshot() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    keep_owner_offerings(&pool, &hub).await;
    let mut peer = connect(&pool, &hub, wire::PILOT).await;
    seed(&pool, &hub, &peer, CLAUDE, FIRST, 243).await;
    peer.catalog(catalog("test-baseline", &[(CLAUDE, FIRST)]))
        .await;
    peer.snapshot(CLAUDE, FIRST, 243).await;
    peer.fence(&hub, "healthy initial snapshot").await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("lock table provider_status in access exclusive mode")
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder = backend(&mut lock).await;
    peer.catalog(catalog("test-a", &[(CLAUDE, FIRST)])).await;
    blocked(&pool, holder, STATUS_READ).await;
    peer.catalog(catalog("test-b", &[(CODEX, SECOND)])).await;
    peer.catalog(catalog("test-a-returned", &[(CLAUDE, FIRST)]))
        .await;

    // Чтение строки A уже состоялось. Новый снимок должен взять новое значение.
    sqlx::query(
        "update provider_limits set weekly_used_permille=588 where provider=$1 and account=$2",
    )
    .bind(CLAUDE)
    .bind(FIRST)
    .execute(&pool)
    .await
    .unwrap();
    lock.rollback().await.unwrap();

    peer.snapshot(CLAUDE, FIRST, 588).await;
    let frames = peer.fence(&hub, "Control after returning to A").await;
    let delivered: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            Down::LimitsSnapshot(s) if s.provider == CLAUDE => Some((
                s.account.as_str(),
                s.current
                    .iter()
                    .map(|o| o.used_permille)
                    .collect::<Vec<_>>(),
            )),
            _ => None,
        })
        .collect();
    eprintln!("snapshot handoffs on return: {delivered:?}");
    finish(hub, peer).await;
    assert!(
        delivered
            .iter()
            .all(|(label, values)| *label == FIRST && values == &[588]),
        "return to the same textual label replayed a snapshot from an older report"
    );
}
