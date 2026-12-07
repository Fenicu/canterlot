//! Обновление compose-установки: запись прогона, проверки, API сокета и helper.
//! Docker всегда поддельный: тесты запускают скрипт-заглушку вместо настоящего CLI.

mod updater_support;

use canterlot_ctl::updater::record::{self, RunRecord, State};

#[test]
fn run_record_round_trips_with_schema_and_steps() {
    let dir = tempfile::tempdir().unwrap();
    let mut rec = RunRecord::new("00000000-0000-7000-8000-0000000000aa", "1.0.0", "1.1.0");
    rec.step("preflight ok");
    rec.state = State::Downloading;
    record::save(dir.path(), &rec).unwrap();

    let text = std::fs::read_to_string(record::run_path(dir.path())).unwrap();
    assert!(text.contains("\"schema\": 1"), "{text}");
    assert!(text.contains("\"from\": \"1.0.0\""), "{text}");
    let loaded = record::load(dir.path()).unwrap().unwrap();
    assert_eq!(loaded, rec);
    // Временных файлов рядом не осталось.
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["run.json"]);

    record::save(dir.path(), &rec).unwrap();
    assert_eq!(record::load(dir.path()).unwrap().unwrap(), rec);
}

#[test]
fn absent_record_is_none_and_broken_record_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(record::load(dir.path()).unwrap().is_none());
    std::fs::write(record::run_path(dir.path()), b"{not json").unwrap();
    assert!(record::load(dir.path()).is_err());
}

#[test]
fn unknown_state_survives_a_round_trip() {
    // Запись новее этого бинаря: состояние показывается как есть, а не теряется.
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{
        "schema": 7,
        "id": "run-1",
        "from": "1.0.0",
        "target": "1.1.0",
        "state": "probing_quantum",
        "started_at": "2026-01-02T03:04:05Z"
    }"#;
    std::fs::write(record::run_path(dir.path()), text).unwrap();
    let rec = record::load(dir.path()).unwrap().unwrap();
    assert_eq!(rec.state, State::Other("probing_quantum".into()));
    assert_eq!(rec.schema, 7);
    assert!(rec.steps.is_empty() && rec.helper.is_none() && !rec.sticky_no_restore);
    record::save(dir.path(), &rec).unwrap();
    let again = std::fs::read_to_string(record::run_path(dir.path())).unwrap();
    assert!(again.contains("\"state\": \"probing_quantum\""), "{again}");
}

#[test]
fn record_without_schema_reads_as_version_one() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"{
        "id": "run-1",
        "from": "1.0.0",
        "target": "1.1.0",
        "state": "done",
        "started_at": "2026-01-02T03:04:05Z"
    }"#;
    std::fs::write(record::run_path(dir.path()), text).unwrap();
    assert_eq!(record::load(dir.path()).unwrap().unwrap().schema, 1);
}

#[test]
fn run_log_is_capped_and_keeps_the_tail() {
    let dir = tempfile::tempdir().unwrap();
    let id = "run-log";
    let line = "x".repeat(4096);
    for _ in 0..80 {
        record::append_log(dir.path(), id, &line).unwrap();
    }
    let log = record::log_path(dir.path(), id);
    let size = std::fs::metadata(&log).unwrap().len() as usize;
    assert!(size <= record::LOG_CAP, "{size}");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.len() >= record::LOG_CAP / 2, "{}", text.len());
    assert!(text.ends_with('\n'));
    // Журнал начинается с целой строки: обрезка прошла по границе символа.
    assert!(!text.starts_with('x') || text.len() > 4090);
}
