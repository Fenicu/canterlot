//! Проверяем сохранённые заявки через библиотеку, без процесса обновления.
//! Совпадение request_id само по себе не доказывает совпадения намерений.

mod updater_support;

use std::{path::Path, sync::Arc, time::Duration};

use canterlot_ctl::updater::{
    Config, Serve,
    record::{self, RunRecord, State},
};
use updater_support::{FakeDocker, FakeOutput};

const FROM: &str = "1.0.0";
const TARGET: &str = "1.1.0";
const REQUEST: &str = "first-request";
const RUN: &str = "first-run";

fn completed(request: &str, run: &str) -> RunRecord {
    let mut record = RunRecord::new(run, FROM, TARGET);
    record.request_id = Some(request.into());
    record.state = State::Failed;
    record.outcome = Some("failed".into());
    record.error_code = Some("pull_failed".into());
    record.finished_at = Some(record.started_at);
    record
}

fn lookup(state: &Path, request: &str) -> Option<String> {
    record::request_run(state, request).unwrap()
}

#[test]
fn replacing_current_run_preserves_both_request_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let first = completed(REQUEST, RUN);
    let other = completed("second-request", "second-run");
    record::save(state, &first).unwrap();
    record::remember_request(state, REQUEST, RUN).unwrap();
    record::remember_request(state, REQUEST, RUN).unwrap();
    assert_eq!(record::load(state).unwrap(), Some(first));
    record::save(state, &other).unwrap();
    record::remember_request(state, "second-request", &other.id).unwrap();
    assert_eq!(lookup(state, REQUEST).as_deref(), Some(RUN));
    assert_eq!(
        lookup(state, "second-request").as_deref(),
        Some("second-run")
    );
    assert_eq!(lookup(state, "never-accepted"), None);
    assert_eq!(record::load(state).unwrap(), Some(other));
}

#[test]
fn already_bound_request_cannot_be_reassigned_to_a_later_run() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    record::save(state, &completed(REQUEST, RUN)).unwrap();
    record::remember_request(state, REQUEST, RUN).unwrap();
    assert_eq!(lookup(state, REQUEST).as_deref(), Some(RUN));
    let other = completed("second-request", "second-run");
    record::save(state, &other).unwrap();
    record::remember_request(state, "second-request", &other.id).unwrap();
    let reassigned = record::remember_request(state, REQUEST, &other.id);
    assert_eq!(
        lookup(state, "second-request").as_deref(),
        Some("second-run")
    );
    assert_eq!(record::load(state).unwrap(), Some(other));
    assert_eq!(
        lookup(state, REQUEST).as_deref(),
        Some(RUN),
        "request changed its run on disk: {reassigned:?}"
    );
    assert!(
        reassigned.is_err(),
        "conflicting reservation reported success"
    );
}

async fn open(state: &Path, fake: &FakeDocker) -> Arc<Serve> {
    // Двойник сообщает о неподдерживаемой ОС: любая новая установка исключена.
    // Повтор принятой заявки должен работать независимо от готовности к новой.
    let config = Config {
        state: state.into(),
        install: state.join("install"),
        run_dir: state.join("socket"),
        release: updater_support::release_source("http://127.0.0.1:0"),
        docker: fake.docker(),
        host_home: Some(state.join("home")),
        hostname: Some("fixture".into()),
        prepare_timeout: Duration::from_secs(5),
    };
    let service = Arc::new(Serve::open(config).await.unwrap());
    assert_eq!(service.status().reason.as_deref(), Some("not_linux"));
    service
}

async fn check_intent(replace: bool) {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let fake = FakeDocker::new();
    fake.on(&["info"], FakeOutput::ok(r#"{"OSType":"windows"}"#));
    let first = completed(REQUEST, RUN);
    record::save(state, &first).unwrap();
    if replace {
        record::remember_request(state, REQUEST, RUN).unwrap();
    }
    let service = open(state, &fake).await;
    assert_eq!(service.status().run, Some(first.clone()));
    let accepted = service.apply(TARGET, FROM, REQUEST).await.unwrap();
    assert_eq!(accepted.run_id, RUN);
    drop(service);

    let current = if replace {
        let mut other = completed("second-request", "second-run");
        other.started_at = first.started_at;
        other.finished_at = first.finished_at;
        record::save(state, &other).unwrap();
        record::remember_request(state, "second-request", &other.id).unwrap();
        assert_eq!(lookup(state, REQUEST).as_deref(), Some(RUN));
        other
    } else {
        first
    };
    let reopened = open(state, &fake).await;
    assert_eq!(reopened.status().run, Some(current.clone()));
    let replay = reopened.apply(TARGET, FROM, REQUEST).await.unwrap();
    assert_eq!(replay.run_id, RUN);
    let changed = reopened.apply("1.2.0", FROM, REQUEST).await;
    assert_eq!(record::load(state).unwrap(), Some(current));
    assert_eq!(fake.calls_starting(&["info"]).len(), 2);
    assert_eq!(
        fake.calls().len(),
        2,
        "replay attempted more than self-checks"
    );
    let refusal = changed.expect_err("same request_id accepted for a different target");
    assert_ne!(refusal.detail.as_deref(), Some("not_linux"), "{refusal:?}");
}

#[tokio::test]
async fn current_record_does_not_confirm_a_different_target() {
    check_intent(false).await;
}

#[tokio::test]
async fn historical_request_does_not_confirm_a_different_target() {
    check_intent(true).await;
}
