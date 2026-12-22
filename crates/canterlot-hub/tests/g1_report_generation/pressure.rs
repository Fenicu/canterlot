use super::*;
use canterlot_hub::{fault_injection::Point, limits};
use canterlot_proto::worker::v1::control_down::Msg as Down;

#[tokio::test]
async fn bounded_backlog_preserves_control_and_recovers_the_latest_go_snapshot() {
    let pool = testkit::db().await;
    let hub = start(&pool).await;
    let mut peer = connect(&pool, &hub, wire::GO).await;
    peer.announce(FIRST).await;
    let scopes = [(CLAUDE, OWNER), (GO, FIRST)];
    peer.catalog(catalog("test-before-pressure", &scopes)).await;
    let initial = |m: &Down| matches!(m, Down::LimitsSnapshot(s) if s.provider == GO);
    if !peer.frames.iter().any(initial) {
        peer.until("initial Go before pressure", initial).await;
    }
    let at = clock(&pool, &mut peer).await;
    applied(
        send_report(
            &hub,
            &peer,
            pb::LimitsReport {
                observations: vec![reading(GO, FIRST, 247, at)],
                ..Default::default()
            },
        )
        .await,
    )
    .await;
    peer.snapshot(GO, FIRST, 247).await;
    peer.fence(&hub, "healthy Control before pressure").await;

    let mut lock = pool.begin().await.unwrap();
    sqlx::query("select id from machines where id=$1 for update")
        .bind(peer.machine)
        .execute(&mut *lock)
        .await
        .unwrap();
    let holder = backend(&mut lock).await;
    peer.send(Up::MachineReport(catalog("test-after-pressure", &scopes)))
        .await;
    let waiter = blocked(
        &pool,
        holder,
        "%select id from machines where id=$1 and owner_id=$2 for no key update%",
    )
    .await;

    // Один настоящий снимок приостановлен перед выдачей. Остальные занимают
    // ровно весь канал, а последний несёт прежнее показание Go.
    let paused = hub.faults.pause_next(Point::BeforeCommandSend);
    assert_eq!(
        limits::push_limits_snapshot(&pool, &hub.registry, CLAUDE, OWNER)
            .await
            .unwrap(),
        1
    );
    let release = within("first held snapshot", paused).await.unwrap();
    let sender = hub.registry.command_sender(peer.machine).unwrap();
    let capacity = sender.max_capacity();
    for _ in 1..capacity {
        assert_eq!(
            limits::push_limits_snapshot(&pool, &hub.registry, CLAUDE, OWNER)
                .await
                .unwrap(),
            1
        );
    }
    assert_eq!(
        limits::push_limits_snapshot(&pool, &hub.registry, GO, FIRST)
            .await
            .unwrap(),
        1
    );
    assert_eq!(sender.capacity(), 0);
    release.send(()).unwrap();

    // Маркер в том же канале следует за всеми поставленными снимками. Heartbeat
    // и квитанция Data нужны до снятия замка, пока отчёт всё ещё применяется.
    peer.pulse(millis(at + TimeDelta::minutes(2))).await;
    let frames = peer
        .fence(&hub, "independent Control frame during pressure")
        .await;
    peer.data
        .as_mut()
        .unwrap()
        .sj(&Uuid::now_v7().to_string(), vec![], 0)
        .await;
    assert_eq!(
        blocked(
            &pool,
            holder,
            "%select id from machines where id=$1 and owner_id=$2 for no key update%"
        )
        .await,
        waiter,
    );
    let early_quota = frames
        .iter()
        .filter(|m| matches!(m, Down::LimitsSnapshot(_) | Down::PollLimits(_)))
        .count();
    eprintln!(
        "Control handed off independent frames and Data receipt with {capacity} queued frames plus one held frame; early quota={early_quota}"
    );

    sqlx::query(
        "update provider_limits set weekly_used_permille=763 where provider=$1 and account=$2",
    )
    .bind(GO)
    .bind(FIRST)
    .execute(&pool)
    .await
    .unwrap();
    lock.rollback().await.unwrap();
    peer.cj(vec![], 0).await;
    peer.snapshot(GO, FIRST, 763).await;
    let frames = peer
        .fence(&hub, "latest snapshot recovered without refresh")
        .await;
    let go_values: Vec<_> = frames
        .iter()
        .filter_map(|m| match m {
            Down::LimitsSnapshot(s) if s.provider == GO && s.account == FIRST => Some(
                s.current
                    .iter()
                    .map(|o| o.used_permille)
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .collect();
    eprintln!("Go snapshots handed off after pressure: {go_values:?}");
    finish(hub, peer).await;

    assert_eq!(
        early_quota, 0,
        "quota frame escaped while the report was parked"
    );
    assert!(
        go_values.iter().all(|values| values == &[763]),
        "old Go snapshot outlived queue pressure"
    );
}
