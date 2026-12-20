//! Адрес owner в старом протоколе имеет смысл только при настроенном OpenCode.
#![cfg(feature = "synthetic-adapter")]

#[path = "it/support/fake_exec.rs"]
mod fake_exec;
#[path = "it/support/process_guard.rs"]
mod process_guard;
#[path = "g1_missing_legacy/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "it/support/mod.rs"]
mod support;

use canterlot_proto::worker::v1::{
    GoLegacySuppression, JournalRangeAck, control_down::Msg as Down,
};
use rig::{CLAUDE, GO, Rig, window};
use uuid::Uuid;

async fn unconfigured(account: &str, populated: bool, suppression: bool) {
    let mut rig = Rig::start(false, suppression).await;
    rig.healthy_claude().await;
    let previous = rig.cache.get(CLAUDE).expect("healthy unrelated cache");
    if suppression {
        rig.send(Down::GoLegacySuppression(GoLegacySuppression {
            account: "owner".into(),
            suppressed: false,
        }))
        .await;
    }

    let observations = if populated {
        vec![window(GO, account, 810)]
    } else {
        Vec::new()
    };
    rig.snapshot(GO, account, observations, true).await;
    rig.poll(GO, account).await;
    rig.poll_and_wait(CLAUDE, "owner").await;
    rig.ordinary_turn().await;
    let cached = rig.cache.get(GO);
    let calls = rig.calls(GO);
    let reports = rig.reports(GO);
    eprintln!(
        "unconfigured OpenCode account={account:?} populated={populated} suppression={suppression}: +         cache={:?} source_calls={calls} wire_observations={reports}; Claude source_calls={} +         wire_observations={}",
        cached
            .as_ref()
            .map(|value| (&value.observations, value.weekly_reserve_active)),
        rig.calls(CLAUDE),
        rig.reports(CLAUDE),
    );
    let current = rig.cache.get(CLAUDE).expect("unrelated cache retained");
    assert_eq!(current.observations, previous.observations);
    assert_eq!(
        current.weekly_reserve_active,
        previous.weekly_reserve_active
    );
    assert_eq!(current.received_at, previous.received_at);
    assert_eq!((rig.calls(CLAUDE), rig.reports(CLAUDE)), (2, 2));
    rig.finish().await;
    assert_eq!(
        (cached.is_some(), calls, reports),
        (false, 0, 0),
        "legacy OpenCode traffic reached an unconfigured address"
    );
}

#[tokio::test]
async fn missing_section_rejects_explicit_owner_with_windows() {
    unconfigured("owner", true, false).await;
}

#[tokio::test]
async fn missing_section_rejects_explicit_owner_without_windows() {
    unconfigured("owner", false, false).await;
}

#[tokio::test]
async fn missing_section_rejects_empty_address_with_legacy_windows() {
    unconfigured("", true, false).await;
}

#[tokio::test]
async fn missing_section_rejects_empty_address_without_windows() {
    unconfigured("", false, false).await;
}

#[tokio::test]
async fn allowing_status_does_not_create_an_unconfigured_owner() {
    unconfigured("owner", true, true).await;
}

#[tokio::test]
async fn actual_owner_accepts_both_addresses_from_a_pilot_only_hub() {
    let mut rig = Rig::start(true, false).await;
    rig.healthy_claude().await;
    for (index, address) in ["owner", ""].into_iter().enumerate() {
        let expected = vec![window(GO, address, 810)];
        rig.snapshot(GO, address, expected.clone(), true).await;
        rig.poll_and_wait(GO, address).await;
        let cached = rig.cache.get(GO).expect("confirmed owner cache");
        assert_eq!(cached.observations.len(), 1);
        let mut observation = cached.observations[0].clone();
        if observation.account.is_empty() {
            observation.account = "owner".into();
        }
        assert_eq!(observation, window(GO, "owner", 810));
        assert!(cached.weekly_reserve_active);
        assert_eq!((rig.calls(GO), rig.reports(GO)), (index + 1, index + 1));

        rig.snapshot(GO, address, Vec::new(), false).await;
        rig.poll_and_wait(CLAUDE, "owner").await;
        assert!(
            rig.cache.get(GO).is_none_or(
                |cached| cached.observations.is_empty() && !cached.weekly_reserve_active
            ),
            "confirmed empty owner snapshot retained observations or reserve"
        );
    }
    rig.ordinary_turn().await;
    rig.finish().await;
}

#[tokio::test]
async fn actual_owner_waits_for_status_and_suppression_is_sticky() {
    let mut rig = Rig::start(true, true).await;
    rig.healthy_claude().await;
    rig.snapshot(GO, "owner", vec![window(GO, "owner", 810)], true)
        .await;
    rig.poll(GO, "owner").await;
    rig.poll_and_wait(CLAUDE, "owner").await;
    assert!(rig.cache.get(GO).is_none());
    assert_eq!((rig.calls(GO), rig.reports(GO)), (0, 0));

    let status = |suppressed| {
        Down::GoLegacySuppression(GoLegacySuppression {
            account: "owner".into(),
            suppressed,
        })
    };
    rig.send(status(false)).await;
    rig.snapshot(GO, "owner", vec![window(GO, "owner", 810)], true)
        .await;
    rig.poll_and_wait(GO, "owner").await;
    let cached = rig.cache.get(GO).expect("legacy owner allowed by status");
    assert_eq!(cached.observations, [window(GO, "owner", 810)]);
    assert!(cached.weekly_reserve_active);
    assert_eq!((rig.calls(GO), rig.reports(GO)), (1, 1));

    rig.send(status(true)).await;
    rig.poll_and_wait(CLAUDE, "owner").await;
    assert!(rig.cache.get(GO).is_none(), "suppression retained a cache");
    rig.send(status(false)).await;
    rig.snapshot(GO, "", vec![window(GO, "", 910)], true).await;
    rig.poll(GO, "").await;
    rig.poll_and_wait(CLAUDE, "owner").await;
    rig.ordinary_turn().await;
    assert!(rig.cache.get(GO).is_none(), "late false reopened the cache");
    assert_eq!((rig.calls(GO), rig.reports(GO)), (1, 1));
    rig.finish().await;
}

#[tokio::test]
async fn missing_section_does_not_hide_foreign_journal_ack() {
    let mut rig = Rig::start(false, false).await;
    let first = rig.connection().to_owned();
    rig.healthy_claude().await;
    rig.ordinary_turn().await;
    rig.send(Down::CjAck(JournalRangeAck {
        journal_id: Uuid::now_v7().to_string(),
        up_to_seq: 1,
    }))
    .await;
    rig.expect_protocol_reconnect(&first).await;
    rig.healthy_claude().await;
    rig.ordinary_turn().await;
    assert_eq!((rig.calls(CLAUDE), rig.reports(CLAUDE)), (2, 2));
    assert_eq!((rig.calls(GO), rig.reports(GO)), (0, 0));
    rig.finish().await;
}
