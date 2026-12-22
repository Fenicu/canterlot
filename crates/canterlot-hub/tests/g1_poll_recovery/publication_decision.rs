use super::*;
use uuid::Uuid;

const LATEST_DEADLINE: Duration = Duration::from_secs(3);

fn snapshot_values(frames: &[Down]) -> Vec<(&str, &str, Option<u32>)> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Down::LimitsSnapshot(s) => {
                let value = s
                    .current
                    .iter()
                    .find(|window| window.window == WEEKLY)
                    .map(|window| window.used_permille);
                Some((s.provider.as_str(), s.account.as_str(), value))
            }
            _ => None,
        })
        .collect()
}

fn assert_sync(hub: &TestHub, reader: &Peer, generation: u64, pending: bool) {
    let state = hub
        .registry
        .testkit_report_sync_state(reader.machine, reader.connection);
    eprintln!(
        "reader connection={} generation/pending={state:?}",
        reader.connection
    );
    assert_eq!(state, Some((generation, pending)));
}

async fn publication_after_sync(pool: PgPool, repeat: bool, replace_scope: bool) {
    assert!(A < B);
    let load_pool = ordered_load_pool(&pool).await;
    let hub = start(&load_pool).await;
    let mut writer = connect(&pool, &hub, "decision-writer").await;
    let mut reader = connect(&pool, &hub, "decision-reader").await;
    let mut b_only = connect(&pool, &hub, "decision-b-only").await;
    commit_catalog(&pool, &mut writer, "writer-ready", &[A, B]).await;
    snapshot(&mut writer, A, None).await;
    snapshot(&mut writer, B, None).await;
    let now = db_now(&pool).await;
    pulse(&mut writer, now).await;
    let old = now - TimeDelta::minutes(2);
    record(&hub, &writer, A, SEED, old).await;
    record(&hub, &writer, B, OTHER, old).await;
    snapshot(&mut writer, A, Some(SEED)).await;
    snapshot(&mut writer, B, Some(OTHER)).await;
    writer.fence(&hub, "writer baseline drained").await;
    commit_catalog(&pool, &mut b_only, "b-only-ready", &[B]).await;
    snapshot(&mut b_only, B, Some(OTHER)).await;
    let baseline_b = b_only.fence(&hub, "B-only baseline drained").await;
    assert_eq!(snapshot_values(&baseline_b), [(B.0, B.1, Some(OTHER))]);

    if repeat {
        commit_catalog(&pool, &mut reader, "reader-ready", &[A, B]).await;
        snapshot(&mut reader, A, Some(SEED)).await;
        snapshot(&mut reader, B, Some(OTHER)).await;
        reader.fence(&hub, "reader baseline drained").await;
    }

    let mut lock = pool.begin().await.unwrap();
    let holder = backend(&mut lock).await;
    sqlx::query("select pg_advisory_xact_lock($1)")
        .bind(PLAN_LOCK)
        .execute(&mut *lock)
        .await
        .unwrap();
    commit_catalog(&pool, &mut reader, "reader-ordered-load", &[A, B]).await;
    let waiter = blocked(&pool, holder, PLAN_READ).await;
    assert_eq!(history(&pool, A).await, [SEED as i32]);

    let pause = hub
        .registry
        .testkit_pause_limits_snapshot_decision(reader.machine, A.0, A.1);
    let new = old + TimeDelta::seconds(4);
    let mut completion = submit(&hub, &writer, vec![observation(A, NEW, new)]).await;
    within(
        "writer publication reached reader decision",
        pause.entered(),
    )
    .await;
    assert_eq!(blocked(&pool, holder, PLAN_READ).await, waiter);
    let committed: Vec<(i32, Option<Uuid>)> = sqlx::query_as(
        "select used_permille, machine_id from limit_snapshots
         where provider=$1 and account=$2 order by observed_at, id",
    )
    .bind(A.0)
    .bind(A.1)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        committed,
        [
            (SEED as i32, Some(writer.machine)),
            (NEW as i32, Some(writer.machine)),
        ]
    );
    let generation = if repeat { 2 } else { 1 };
    assert_sync(&hub, &reader, generation, true);
    receipts(&mut reader, now).await;
    assert!(snapshot_values(&reader.frames).is_empty());

    // Снимок B подтверждает завершение синхронизации, пока публикация A ждёт.
    lock.rollback().await.unwrap();
    snapshot(&mut reader, B, Some(OTHER)).await;
    assert_sync(&hub, &reader, generation, false);
    assert!(matches!(
        completion.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    receipts(&mut reader, now).await;
    let mut reader_frames = reader.fence(&hub, "reader synced during pause").await;
    eprintln!(
        "repeat={repeat} replace_scope={replace_scope} history_A=[{SEED}, {NEW}] reader_during_pause={:?}",
        snapshot_values(&reader_frames)
    );

    if replace_scope {
        commit_catalog(&pool, &mut reader, "reader-b-only", &[B]).await;
        snapshot(&mut reader, B, Some(OTHER)).await;
        assert_sync(&hub, &reader, generation + 1, false);
        let replacement = reader.fence(&hub, "replacement scope drained").await;
        assert_eq!(snapshot_values(&replacement), [(B.0, B.1, Some(OTHER))]);
    }

    // После снятия паузы остаются только квитанции и маркеры очереди.
    pause.release();
    within("original writer report completed", completion)
        .await
        .unwrap()
        .unwrap();
    let latest = if !replace_scope {
        let is_latest = |f: &Down| is_snapshot(f, A) && weekly_value(f, A) == Some(NEW);
        reader_frames.iter().any(is_latest)
            || tokio::time::timeout(
                LATEST_DEADLINE,
                reader.receive_until("autonomous latest A", is_latest),
            )
            .await
            .is_ok()
    } else {
        false
    };
    receipts(&mut reader, now).await;
    receipts(&mut writer, now).await;
    receipts(&mut b_only, now).await;
    let after = reader.fence(&hub, "reader progressed after release").await;
    let writer_frames = writer.fence(&hub, "writer progressed after release").await;
    let b_only_frames = b_only
        .fence(&hub, "B-only peer progressed after release")
        .await;
    assert_sync(&hub, &reader, generation + u64::from(replace_scope), false);
    assert_eq!(history(&pool, A).await, [SEED as i32, NEW as i32]);
    assert_eq!(history(&pool, B).await, [OTHER as i32]);
    eprintln!(
        "reader_after_release={:?} writer={:?} b_only={:?} latest_before_deadline={latest}",
        snapshot_values(&after),
        snapshot_values(&writer_frames),
        snapshot_values(&b_only_frames),
    );
    assert_eq!(snapshot_values(&writer_frames), [(A.0, A.1, Some(NEW))]);
    assert!(snapshot_values(&b_only_frames).is_empty());
    if replace_scope {
        assert!(snapshot_values(&after).is_empty());
    }
    reader_frames.extend(after);
    drop((reader, writer, b_only));
    finish(hub).await;

    let observed = snapshot_values(&reader_frames);
    let mut seen_latest = false;
    for &(provider, account, value) in &observed {
        match ((provider, account), value) {
            (A, Some(NEW)) => seen_latest = true,
            (A, Some(SEED)) if !seen_latest => {}
            (B, Some(OTHER)) => {}
            _ => panic!("unexpected reader snapshot sequence: {observed:?}"),
        }
    }
    if !replace_scope {
        assert!(
            latest && seen_latest,
            "reader missed committed A={NEW} without another quota stimulus: {observed:?}"
        );
    }
}

#[tokio::test]
async fn initial_sync_completes_before_publication_decision() {
    let pool = testkit::db().await;
    publication_after_sync(pool, false, false).await;
}

#[tokio::test]
async fn repeat_sync_completes_before_publication_decision() {
    let pool = testkit::db().await;
    publication_after_sync(pool, true, false).await;
}

#[tokio::test]
async fn replaced_scope_excludes_a_before_publication_decision() {
    let pool = testkit::db().await;
    publication_after_sync(pool, false, true).await;
}
