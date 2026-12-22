#![forbid(unsafe_code)]

//! Подготовленные входы и источники опроса проверяются через настоящий воркер
//! и управляющий поток v1. Двойники CLI только фиксируют вызовы.

#[path = "go_native_profiles/rig.rs"]
mod rig;
#[path = "it/support/mod.rs"]
#[allow(dead_code)]
mod support;

use canterlot_proto::{
    go_declarations::valid_declarations,
    worker::v1::{GoSourceState, GoUsagePollFailureCode, LimitDataConfidence, LimitWindow},
};
use prost::Message as _;
use rig::{MAIN, Rig, SECONDARY};
use serde_json::json;

#[tokio::test]
async fn legacy_go_and_unrelated_claude_keep_their_own_poll_routes() {
    let rig = Rig::new();
    let mut worker = rig.start("", |_| ()).await;
    for (provider, account, cli_provider, used) in [
        ("opencode", "legacy", "opencodego", 125),
        ("claude", "ordinary", "claude", 600),
    ] {
        let row = worker.legacy_poll(provider, account).await;
        assert_eq!(
            (
                row.provider.as_str(),
                row.account.as_str(),
                row.window,
                row.used_permille,
                row.resets_at_ms,
                row.data_confidence,
            ),
            (
                provider,
                account,
                LimitWindow::FiveHour as i32,
                used,
                1_893_470_706_789,
                LimitDataConfidence::Estimated as i32,
            )
        );
        println!("{provider}/{account}: {used} permille");
        assert!(rig.log("legacy").contains(&json!([
            "usage",
            "--provider",
            cli_provider,
            "--format",
            "json",
            "--no-color"
        ])));
    }

    worker
        .expect_poll_failure(
            "unused",
            (
                "00000000-0000-0000-0000-000000000001",
                "00000000-0000-0000-0000-000000000002",
            ),
            GoUsagePollFailureCode::ProfileNotFound,
        )
        .await;
    worker.stop().await;
    assert_eq!(rig.log("legacy").len(), 2);
    rig.assert_no_profile_cli();
}

#[tokio::test]
async fn usage_only_sources_have_no_launch_or_key_open_on_v1_without_a_poll() {
    let rig = Rig::new();
    rig.remove_login(SECONDARY);
    let mut worker = rig.start(&rig.profiles(), rig::managed_sources).await;
    let declarations = worker.initial_declarations().await;
    let sources = worker.seeded.each_ref();
    for (spec, source) in [MAIN, SECONDARY].into_iter().zip(sources) {
        let row = rig::source(&declarations, spec.account);
        assert_eq!(row.profile_id, source.profile.profile_id);
        assert_eq!(row.binding_revision, source.profile.binding_revision);
    }
    let startup_opens = worker.seeded.each_ref().map(|source| source.opens());

    // Старый хаб предлагает все возможности v1 и даже посылает команды с
    // точными закреплениями источников. У Pi нет входа, а общий вход существует.
    let [main, secondary] = worker
        .seeded
        .each_ref()
        .map(|source| source.profile.clone());
    worker.reject_v1_start(&main, MAIN.harness).await;
    worker.reject_v1_start(&secondary, SECONDARY.harness).await;
    let unrelated = worker.legacy_poll("claude", "ordinary").await;
    assert_eq!(unrelated.used_permille, 600);
    worker.stop().await;
    let after_startup_opens = worker.seeded.each_ref().map(|source| source.opens());

    let logs = rig.log("harness");
    assert!(
        logs.iter().any(|call| {
            call["cli"] == "opencode" && call["markers"]["HOME"] == "fixture-unrelated-login"
        }),
        "the OpenCode recorder must see the unrelated catalog discovery"
    );
    assert!(
        logs.iter().any(|call| {
            call["cli"] == "node"
                && call["argv"][0]
                    .as_str()
                    .is_some_and(|arg| arg.ends_with(".mjs"))
        }),
        "the Pi recorder must see the ordinary launcher"
    );
    assert_eq!(rig.log("legacy").len(), 1);
    rig.assert_no_profile_cli();
    assert!(
        valid_declarations(&declarations),
        "the deployed v1 source/launch equality still applies"
    );
    assert_eq!(declarations.sources.len(), 2);
    assert!(
        declarations.launches.is_empty(),
        "a usage-only source must never supply a v1 launch: {:?}",
        declarations.launches
    );
    let encoded = declarations.encode_to_vec();
    for private in [
        rig.root_marker(),
        "fixture-main-login",
        "fixture-secondary-login",
    ] {
        assert!(
            !encoded
                .windows(private.len())
                .any(|bytes| bytes == private.as_bytes())
        );
    }
    assert_eq!(
        (startup_opens, after_startup_opens),
        ([0, 0], [0, 0]),
        "source key opens by phase (startup through first report, then through v1 rejections and shutdown); no usage poll was sent"
    );
}

#[tokio::test]
async fn usage_poll_resolves_managed_source_pins_before_any_provider_transport() {
    let rig = Rig::new();
    let mut worker = rig
        .start(&rig.profiles(), |data_dir| {
            let sources = rig::managed_sources(data_dir);
            for source in &sources {
                source.make_overpermissive();
            }
            sources
        })
        .await;
    let declarations = worker.initial_declarations().await;
    assert!(valid_declarations(&declarations));
    for (spec, other) in [(MAIN, SECONDARY), (SECONDARY, MAIN)] {
        let source = rig::source(&declarations, spec.account);
        let other_source = rig::source(&declarations, other.account);
        assert_eq!(source.source_state, GoSourceState::Overpermissive as i32);
        assert_eq!(
            (&source.profile_id, &source.binding_revision),
            worker
                .seeded
                .iter()
                .find(|local| local.profile.account == spec.account)
                .map(|local| (&local.profile.profile_id, &local.profile.binding_revision))
                .expect("seeded source")
        );
        worker
            .expect_poll_failure(
                spec.account,
                (&other_source.profile_id, &other_source.binding_revision),
                GoUsagePollFailureCode::RevisionStale,
            )
            .await;
        worker
            .expect_poll_failure(
                spec.account,
                (&source.profile_id, spec.revision),
                GoUsagePollFailureCode::RevisionStale,
            )
            .await;
        worker
            .expect_poll_failure(
                spec.account,
                (&source.profile_id, &source.binding_revision),
                GoUsagePollFailureCode::SourceOverpermissive,
            )
            .await;
    }
    worker.stop().await;
    assert!(
        rig.log("legacy").is_empty(),
        "named polls must not invoke CodexBar"
    );
    rig.assert_no_profile_cli();
}
