use super::*;
use uuid::Uuid;

const A: Pair<'static> = (CLAUDE, FIRST);
const B: Pair<'static> = (CLAUDE, SECOND);
const POLL_CLAIM: &str = "insert into limit_polls%";

async fn publish(pool: &PgPool, hub: &TestHub) -> usize {
    limits::push_limits_snapshot(pool, &hub.registry, A.0, A.1)
        .await
        .unwrap()
}

async fn store_new_a(pool: &PgPool, hub: &TestHub, peer: &Peer, at: DateTime<Utc>) {
    let now = db_now(pool).await;
    let mut tx = pool.begin().await.unwrap();
    let result = limits::record_observation_in_tx(
        &mut tx,
        hub.installation.owner_id,
        &limits::Observation {
            provider: A.0.into(),
            account: A.1.into(),
            window: limits::Window::Weekly,
            used_permille: 582,
            resets_at: Some(at + TimeDelta::days(4)),
            observed_at: at,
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

fn values(frames: &[Down]) -> Vec<Vec<u32>> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Down::LimitsSnapshot(s) if snapshot(frame, A) => {
                Some(s.current.iter().map(|w| w.used_permille).collect())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn stale_live_snapshot_load_cannot_overwrite_returned_pair() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, "snapshot-intake", wire::PILOT).await;
    commit_catalog(&pool, &mut peer, "snapshot-a", &[A]).await;
    observe(&mut peer, "A catalog", |f| snapshot(f, A)).await;
    let at = clock(&pool, &mut peer).await;
    applied(send_reading(&hub, &peer, A, 241, at).await).await;
    peer.snapshot(A.0, A.1, 241).await;
    peer.fence(&hub, "initial A drained").await;

    let pause = hub.testkit_pause_limits_snapshot(A.0, A.1);
    let stale = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        async move { limits::push_limits_snapshot(&pool, &registry, A.0, A.1).await }
    });
    within("old publication read A", pause.entered()).await;
    assert_eq!(weekly(&pool, A).await, Some(241));

    commit_catalog(&pool, &mut peer, "snapshot-b", &[B]).await;
    observe(&mut peer, "B snapshot on same Control", |f| snapshot(f, B)).await;
    assert_eq!(poll(&pool, &hub, A, false).await, PollRequest::NoMachine);
    peer.fence(&hub, "B drained while old A publication waits")
        .await;
    store_new_a(&pool, &hub, &peer, at + TimeDelta::seconds(4)).await;
    commit_catalog(&pool, &mut peer, "snapshot-a-returned", &[A]).await;
    observe(&mut peer, "returned A with newer value", |f| {
        matches!(f, Down::LimitsSnapshot(s) if snapshot(f, A) && s.current.iter().any(|w| w.used_permille == 582))
    }).await;
    peer.fence(&hub, "returned A catalog drained").await;
    assert_eq!(publish(&pool, &hub).await, 1);
    peer.snapshot(A.0, A.1, 582).await;
    peer.fence(
        &hub,
        "new live publication drained before releasing old read",
    )
    .await;

    pause.release();
    let stale_result = within("old publication returned", stale)
        .await
        .unwrap()
        .unwrap();
    let after = peer.fence(&hub, "Control after old publication").await;
    let delivered = values(&after);
    let persisted = history(&pool, A).await;
    eprintln!(
        "released old A enqueue count={stale_result}, wire A={delivered:?}, stored A={persisted:?}"
    );

    applied(send_reading(&hub, &peer, A, 761, at + TimeDelta::seconds(8)).await).await;
    peer.snapshot(A.0, A.1, 761).await;
    assert_eq!(poll(&pool, &hub, A, false).await, PollRequest::Sent);
    peer.until("fresh poll on returned A", |f| poll_for(f, A, false))
        .await;
    let fresh = peer.fence(&hub, "fresh A controls drained").await;
    let latest = values(&fresh);
    finish(hub, peer).await;
    assert_eq!(persisted, vec![241, 582]);
    assert!(
        delivered.iter().all(|windows| windows == &[582]),
        "old A regressed Control: {delivered:?}"
    );
    assert!(
        latest.iter().all(|windows| windows == &[761]),
        "fresh A delivery included obsolete values: {latest:?}"
    );
}

#[tokio::test]
async fn poll_reserved_in_old_catalog_does_not_send_after_a_b_a() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, "poll-intake", wire::PILOT).await;
    commit_catalog(&pool, &mut peer, "poll-a", &[A]).await;
    observe(&mut peer, "initial poll catalog", |f| snapshot(f, A)).await;
    assert_eq!(poll(&pool, &hub, A, false).await, PollRequest::Sent);
    peer.until("healthy initial poll", |f| poll_for(f, A, false))
        .await;
    peer.fence(&hub, "initial poll drained").await;

    let mut lock = pool.begin().await.unwrap();
    let holder = backend(&mut lock).await;
    sqlx::query("select provider from limit_polls where provider=$1 and account=$2 for update")
        .bind(A.0)
        .bind(A.1)
        .fetch_one(&mut *lock)
        .await
        .unwrap();
    // Отбор адресата и резервирование места в очереди уже были. Сам пакет
    // ещё ждёт записи интервала, поэтому цикл Control принимает новые каталоги.
    let old = tokio::spawn({
        let pool = pool.clone();
        let registry = hub.registry.clone();
        let now = db_now(&pool).await;
        async move {
            crunch::request_poll_outcome(&pool, &registry, A.0, A.1, Duration::ZERO, true, now)
                .await
                .unwrap()
        }
    });
    let waiter = blocked(&pool, holder, POLL_CLAIM).await;
    commit_catalog(&pool, &mut peer, "poll-b", &[B]).await;
    observe(&mut peer, "B catalog while claim waits", |f| snapshot(f, B)).await;
    assert_eq!(poll(&pool, &hub, A, false).await, PollRequest::NoMachine);
    peer.fence(&hub, "B still live during old poll claim").await;
    commit_catalog(&pool, &mut peer, "poll-a-returned", &[A]).await;
    observe(&mut peer, "A returned while claim waits", |f| {
        snapshot(f, A)
    })
    .await;
    peer.pulse(millis(db_now(&pool).await)).await;
    assert_eq!(blocked(&pool, holder, POLL_CLAIM).await, waiter);
    lock.rollback().await.unwrap();

    let result = within("old poll request returned", old).await.unwrap();
    let mut frames = peer.fence(&hub, "old claim settled").await;
    assert_eq!(poll(&pool, &hub, A, false).await, PollRequest::Sent);
    peer.until("healthy fresh poll on A", |f| poll_for(f, A, false))
        .await;
    frames.extend(peer.fence(&hub, "fresh poll drained").await);
    let stale = frames.iter().filter(|f| poll_for(f, A, true)).count();
    eprintln!("old claim={result:?}, old owner_refresh packets on returned A={stale}");
    finish(hub, peer).await;
    assert_eq!(stale, 0, "old poll crossed A → B → A");
}
