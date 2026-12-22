#![forbid(unsafe_code)]

//! Проверки управляющего потока воркера. Старая квота приходит от отдельного
//! loopback-получателя. Именованные попытки с негодным закреплением завершаются
//! при локальной проверке профиля, поэтому не требуют обращения к поставщику.

#[allow(dead_code)]
#[path = "it/support/mod.rs"]
mod support;

#[path = "g2_go_sources/fixture.rs"]
mod fixture;

use std::{
    collections::BTreeSet,
    fs,
    future::Future,
    os::unix::fs::PermissionsExt,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use canterlot_proto::go_declarations::valid_declarations;
use canterlot_proto::worker::v1::{
    GoCatalogState, GoLaunchModel, GoSourceState, GoUsagePoll, GoUsagePollFailureCode,
    GoUsagePollResult, control_down, control_up,
};
use canterlot_worker::machine::{
    go_catalog::{GoCatalogProbeRequest, GoCatalogProber},
    go_discovery::CatalogEvidence,
};
use fixture::{Fixture, LEGACY, create_profile, poll_request};
use tokio::{sync::Notify, time::timeout};

const INDEPENDENT: &str = "beta";

#[derive(Default)]
struct CatalogFixture {
    calls: Mutex<BTreeSet<GoCatalogProbeRequest>>,
    finish_pi: Notify,
}

impl GoCatalogProber for CatalogFixture {
    fn probe<'a>(
        &'a self,
        request: GoCatalogProbeRequest,
    ) -> Pin<Box<dyn Future<Output = CatalogEvidence> + Send + 'a>> {
        Box::pin(async move {
            let evidence = match (request.account.as_str(), request.harness.as_str()) {
                (LEGACY, "pi") => {
                    self.finish_pi.notified().await;
                    CatalogEvidence::Missing
                }
                (LEGACY, "opencode") | (INDEPENDENT, "opencode") => {
                    CatalogEvidence::Ready(vec![GoLaunchModel {
                        model: format!("opencode-go/{}-fixture", request.account),
                        efforts: vec!["normal".to_owned()],
                        default_effort: "normal".to_owned(),
                    }])
                }
                _ => panic!("unexpected catalog probe {request:?}"),
            };
            self.calls.lock().unwrap().insert(request);
            evidence
        })
    }
}

#[tokio::test]
async fn one_source_per_profile_with_independent_catalog_readiness() {
    let prober = Arc::new(CatalogFixture::default());
    let mut fixture = Fixture::start(
        |profiles| {
            create_profile(profiles, LEGACY, &["opencode", "pi"]);
            create_profile(profiles, INDEPENDENT, &["opencode"]);
        },
        Some(prober.clone()),
    )
    .await;

    fixture.legacy_status(false).await;
    // У обоих профилей уже есть ответ OpenCode, но каталог Pi доказать ещё нельзя.
    fixture
        .declarations(|report| {
            report.launches.iter().any(|entry| {
                entry.account == LEGACY
                    && entry.harness == "pi"
                    && entry.catalog_state == GoCatalogState::Stale as i32
            }) && report
                .launches
                .iter()
                .filter(|entry| {
                    entry.harness == "opencode"
                        && entry.catalog_state == GoCatalogState::Ready as i32
                })
                .count()
                >= 2
        })
        .await;
    fixture.complete_legacy_poll("opencode", 17).await;
    prober.finish_pi.notify_one();
    let report = fixture
        .declarations(|report| {
            report.launches.iter().any(|entry| {
                entry.account == LEGACY
                    && entry.harness == "pi"
                    && entry.catalog_state == GoCatalogState::Missing as i32
            })
        })
        .await;

    let profiles = fixture.profiles.status().unwrap().profiles;
    assert_eq!(report.sources.len(), 2);
    assert_eq!(report.launches.len(), 3);
    assert!(valid_declarations(&report));
    // Перестановка двух допустимых закреплений не должна ослабить старый протокол.
    let mut wrong_profile = report.clone();
    wrong_profile.launches[0].profile_id = report
        .sources
        .iter()
        .find(|source| source.account != wrong_profile.launches[0].account)
        .unwrap()
        .profile_id
        .clone();
    assert!(!valid_declarations(&wrong_profile));
    let mut wrong_revision = report.clone();
    wrong_revision.launches[0].binding_revision = report
        .sources
        .iter()
        .find(|source| source.account != wrong_revision.launches[0].account)
        .unwrap()
        .binding_revision
        .clone();
    assert!(!valid_declarations(&wrong_revision));
    assert_ne!(profiles[0].profile_id, profiles[1].profile_id);
    assert_ne!(profiles[0].binding_revision, profiles[1].binding_revision);
    for profile in profiles {
        let sources: Vec<_> = report
            .sources
            .iter()
            .filter(|entry| entry.account == profile.account)
            .collect();
        assert_eq!(
            sources.len(),
            1,
            "one polling identity for {}",
            profile.account
        );
        assert_eq!(sources[0].profile_id, profile.profile_id);
        assert_eq!(sources[0].binding_revision, profile.binding_revision);
        assert_eq!(sources[0].source_state, GoSourceState::Ready as i32);

        let launches: Vec<_> = report
            .launches
            .iter()
            .filter(|entry| entry.account == profile.account)
            .collect();
        assert_eq!(
            launches
                .iter()
                .map(|entry| &entry.harness)
                .collect::<BTreeSet<_>>(),
            profile.harnesses.iter().collect()
        );
        for entry in launches {
            assert_eq!(entry.profile_id, profile.profile_id);
            assert_eq!(entry.binding_revision, profile.binding_revision);
            assert!(
                prober
                    .calls
                    .lock()
                    .unwrap()
                    .contains(&GoCatalogProbeRequest {
                        account: entry.account.clone(),
                        profile_id: entry.profile_id.clone(),
                        binding_revision: entry.binding_revision.clone(),
                        harness: entry.harness.clone(),
                    })
            );
            if entry.harness == "pi" {
                assert_eq!(entry.catalog_state, GoCatalogState::Missing as i32);
                assert!(entry.models.is_empty());
                assert!(entry.model_details.is_empty());
            } else {
                assert_eq!(entry.catalog_state, GoCatalogState::Ready as i32);
                assert_eq!(
                    entry.models,
                    [format!("opencode-go/{}-fixture", profile.account)]
                );
            }
        }
    }
    fixture.complete_legacy_poll("opencode", 19).await;
    fixture.stop().await;
}

#[tokio::test]
async fn committed_suppression_prevents_queued_provider_start() {
    let mut fixture = Fixture::start(|_| {}, None).await;
    fixture.legacy_status(false).await;
    fixture.complete_legacy_poll("opencode", 17).await;

    fixture.poll_legacy("claude").await;
    let in_flight = fixture.provider_call().await;
    assert_eq!(in_flight.provider, "claude");

    // Первый запрос удерживает канал, пока старый опрос Go ждёт очереди.
    fixture.poll_legacy("opencode").await;
    fixture.legacy_status(true).await;
    fixture.poll_legacy("opencode").await;
    in_flight.reply(29).await;
    assert_eq!(fixture.legacy_reading("claude").await.used_permille, 290);

    // Следующий вызов провайдера служит барьером для обоих старых запросов Go.
    fixture.complete_legacy_poll("claude", 31).await;
    fixture.stop().await;
}

fn code(result: &GoUsagePollResult) -> GoUsagePollFailureCode {
    assert!(result.success.is_none());
    result
        .failure
        .as_ref()
        .expect("local poll rejection")
        .code()
}

fn assert_correlation(result: &GoUsagePollResult, request: &GoUsagePoll) {
    assert_eq!(result.account, request.account);
    assert_eq!(result.profile_id, request.profile_id);
    assert_eq!(result.binding_revision, request.binding_revision);
    assert_eq!(result.attempt, request.attempt);
    assert_eq!(result.restore_generation, request.restore_generation);
    assert_eq!(result.connection_id, request.connection_id);
}

async fn results_through(fixture: &mut Fixture, last: &GoUsagePoll) -> Vec<GoUsagePollResult> {
    timeout(Duration::from_secs(10), async {
        let mut results = Vec::new();
        loop {
            let message = fixture.control().await;
            if let control_up::Msg::GoUsagePollResult(result) = message {
                let done = result.attempt == last.attempt;
                if done {
                    assert_correlation(&result, last);
                }
                results.push(result);
                if done {
                    return results;
                }
            }
        }
    })
    .await
    .expect("last correlated named poll result")
}

#[tokio::test]
async fn reconnect_requires_current_poll_identity_and_preserves_legacy_control() {
    let mut fixture = Fixture::start(
        |profiles| {
            create_profile(profiles, LEGACY, &["opencode"]);
            create_profile(profiles, INDEPENDENT, &["opencode"]);
        },
        None,
    )
    .await;
    let first = fixture.hello().await;
    fixture.legacy_status(false).await;
    fixture.complete_legacy_poll("opencode", 17).await;

    // Профиль beta не подходит к alpha даже при одинаковом поставщике.
    let mut stale = poll_request(
        &fixture
            .profiles
            .acquire(INDEPENDENT)
            .unwrap()
            .public_profile(),
        &first,
        1,
    );
    stale.account = LEGACY.into();
    fixture
        .send(control_down::Msg::GoUsagePoll(stale.clone()))
        .await;
    let original = results_through(&mut fixture, &stale).await;
    assert_eq!(code(&original[0]), GoUsagePollFailureCode::RevisionStale);

    fixture.disconnect().await;
    let replacement = fixture.hello().await;
    assert_ne!(first.connection_id, replacement.connection_id);
    assert_eq!(first.restore_generation, replacement.restore_generation);
    fixture.legacy_status(false).await;
    fixture.complete_legacy_poll("opencode", 18).await;

    let fresh = GoUsagePoll {
        attempt: 2,
        connection_id: replacement.connection_id,
        ..stale.clone()
    };
    fixture.send(control_down::Msg::GoUsagePoll(stale)).await;
    fixture
        .send(control_down::Msg::GoUsagePoll(fresh.clone()))
        .await;
    let results = results_through(&mut fixture, &fresh).await;

    fixture.complete_legacy_poll("opencode", 19).await;
    fixture.stop().await;
    assert_eq!(
        results.len(),
        1,
        "prior connection must not answer on reconnection"
    );
    assert_eq!(code(&results[0]), GoUsagePollFailureCode::RevisionStale);
}

#[tokio::test]
async fn settled_poll_replay_does_not_repeat_profile_resolution() {
    let mut fixture = Fixture::start(
        |profiles| {
            create_profile(profiles, LEGACY, &["opencode"]);
        },
        None,
    )
    .await;
    let hello = fixture.hello().await;
    fixture.legacy_status(false).await;
    fixture.complete_legacy_poll("opencode", 17).await;

    let profile = fixture.profiles.acquire(LEGACY).unwrap();
    let key_file = profile.key_file().to_owned();
    let pinned = profile.public_profile();
    drop(profile);
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
    let original = poll_request(&pinned, &hello, 1);
    fixture
        .send(control_down::Msg::GoUsagePoll(original.clone()))
        .await;
    let first_results = results_through(&mut fixture, &original).await;
    assert_eq!(
        code(&first_results[0]),
        GoUsagePollFailureCode::SourceOverpermissive
    );
    fixture.complete_legacy_poll("opencode", 18).await;

    // После ротации этот снимок закрепления годится только для проверки отказа:
    // ни доставленный повтор, ни свежая попытка не могут дойти до внешней сети.
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    fixture
        .profiles
        .rotate(
            LEGACY,
            &pinned.binding_revision,
            true,
            true,
            true,
            b"synthetic-rotated-key-for-alpha",
        )
        .expect("rotate the synthetic binding");
    let fresh = poll_request(&pinned, &hello, 2);
    fixture
        .send(control_down::Msg::GoUsagePoll(original.clone()))
        .await;
    fixture
        .send(control_down::Msg::GoUsagePoll(fresh.clone()))
        .await;
    let results = results_through(&mut fixture, &fresh).await;
    fixture.complete_legacy_poll("opencode", 19).await;
    fixture.stop().await;

    let observed: Vec<_> = results
        .iter()
        .map(|result| (result.attempt, code(result)))
        .collect();
    for result in results
        .iter()
        .filter(|result| result.attempt == original.attempt)
    {
        assert_correlation(result, &original);
        assert!(
            matches!(
                code(result),
                GoUsagePollFailureCode::SourceOverpermissive | GoUsagePollFailureCode::Duplicate
            ),
            "settled attempt 1 must retain its prior rejection or be recognized as a duplicate, observed {observed:?}"
        );
    }
    assert_eq!(
        code(results.last().unwrap()),
        GoUsagePollFailureCode::RevisionStale,
        "new attempt 2 must reach current local validation without being displaced by replay, observed {observed:?}"
    );
}
