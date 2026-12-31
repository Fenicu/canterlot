//! Обновление хаба на FakeRunner. Подделка ведёт маленький «мир»: базы кластера с oid,
//! строки миграций каждой базы, какой хаб запущен и опубликован ли gRPC. Тесты сверяют
//! порядок шагов, итог операции и фазы записи. Ни Docker, ни PostgreSQL, ни сеть не трогаются.

// Ошибки утилиты несут запись операции, как и в самой библиотеке.
#![allow(clippy::result_large_err)]

mod hub_support;

use std::{fs, path::Path};

use canterlot_ctl::{
    cli::{UpdateArgs, Version},
    error::CtlError,
    hub_update::{UpdateReport, probe, update_hub},
    ops::{self, OpDetails, OpKind, OpRecord, OpResult, Traffic},
    render,
    runner::{Cmd, FakeRunner, Output},
    state::InstallState,
    web,
};
use hub_support::*;
use sha2::{Digest, Sha256};

fn finished(report: UpdateReport) -> OpRecord {
    match report {
        UpdateReport::Finished(rec) => *rec,
        other => panic!("expected a finished operation, got {other:?}"),
    }
}

fn phases(rec: &OpRecord) -> Vec<String> {
    rec.history.iter().map(|(_, p)| p.clone()).collect()
}

#[tokio::test]
async fn update_happy_path_fences_before_stop_and_admits_last() {
    let fx = Fixture::new();
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert_eq!(rec.kind, OpKind::Update);
    assert_eq!(rec.traffic, Traffic::Admitted);
    assert_eq!(rec.previous.as_ref().map(Version::as_str), Some(OLD));
    assert_eq!(rec.target.as_ref().map(Version::as_str), Some(NEW));
    let p = phases(&rec);
    let order = [
        "prepare",
        "fence",
        "dump",
        "candidate",
        "admit",
        "post",
        "done",
    ];
    let mut last = 0;
    for phase in order {
        let at = p
            .iter()
            .position(|x| x == phase)
            .unwrap_or_else(|| panic!("{phase} in {p:?}"));
        assert!(at >= last, "{phase} out of order in {p:?}");
        last = at;
    }
    assert!(!p.iter().any(|x| x.starts_with("rollback")));

    let ev = fx.events();
    // Обслуживание включено и записано до остановки старого хаба.
    let stop = pos(&ev, "stop hub");
    assert!(ev[stop].contains("maintenance=true") && ev[stop].contains("traffic=Fenced"));
    let dump = pos(&ev, "pg_dump");
    let candidate = pos(&ev, &format!("up hub {NEW} fenced"));
    let reload = pos(&ev, "caddy reload");
    let public = pos(&ev, &format!("up hub {NEW} public"));
    assert!(stop < dump && dump < candidate && candidate < reload);
    assert!(reload < public, "{ev:#?}");
    // gRPC публикуется, пока API ещё в обслуживании; флаг снимается последним.
    assert!(ev[candidate].contains("maintenance=true"));
    assert!(ev[public].contains("maintenance=true"), "{ev:#?}");
    // Старый хаб не поднимался, база не восстанавливалась.
    assert!(!ev.iter().any(|e| e.starts_with(&format!("up hub {OLD}"))));
    assert!(!ev.iter().any(|e| e.starts_with("create database")));

    let l = &fx.layout;
    assert!(!web::maintenance_flag(l).exists());
    assert_eq!(
        fs::read_link(l.web_parent().join("build")).unwrap(),
        Path::new("releases").join(NEW)
    );
    assert_eq!(
        fs::read_link(l.hub_current()).unwrap(),
        Path::new("releases").join(NEW)
    );
    assert_eq!(
        fs::read_link(l.root.join("opt/canterlot/hub/previous")).unwrap(),
        Path::new("releases").join(OLD)
    );
    // Старые чанки и их сжатые соседи слиты в новое дерево.
    let new_web = l.web_release(&v(NEW));
    assert!(new_web.join("_app/immutable/old.js").is_file());
    assert!(new_web.join("_app/immutable/old.js.br").is_file());
    assert!(new_web.join("_app/immutable/new.js").is_file());
    let caddy = fs::read_to_string(l.caddy_dir().join("Caddyfile")).unwrap();
    assert!(caddy.contains("connect-src 'self' wss://192.0.2.10 https://new.example"));
    let compose = fs::read_to_string(l.compose_dir().join("compose.yaml")).unwrap();
    assert!(compose.contains(&format!("/opt/canterlot/hub/releases/{NEW}:")));
    let dump = rec.dump.clone().expect("dump path recorded");
    assert!(dump.starts_with(l.backups()) && dump.is_file());
    assert!(rec.db_identity.is_some());
    assert_eq!(rec.details.migrations, ["1 aa 1", "2 bb 1"]);
    assert_no_live_drop(&fx.runner.calls());
    assert!(ops::unfinished(&l.ops_dir()).unwrap().is_none());
}

#[tokio::test]
async fn update_refuses_downgrade() {
    let fx = Fixture::new();
    let older = fx.release("1.2.0");
    let err = fx.update_from(&older).await.unwrap_err();
    assert!(matches!(err, CtlError::DowngradeRefused { .. }), "{err}");
    assert!(fx.events().is_empty(), "{:#?}", fx.events());
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_none());
    // Та же версия — нечего делать, ничего не останавливается.
    let same = fx.release(OLD);
    assert!(matches!(
        fx.update_from(&same).await.unwrap(),
        UpdateReport::UpToDate(_)
    ));
    assert!(fx.events().is_empty());
}

#[tokio::test]
async fn update_refuses_incompatible_migrations() {
    let fx = Fixture::new();
    fx.world().manifest = manifest(&[(1, "aa"), (2, "ff"), (3, "cc")]);
    let err = fx.update().await.unwrap_err();
    assert!(matches!(err, CtlError::MigrationsIncompatible(_)), "{err}");
    assert_untouched(&fx);
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(matches!(
        rec.result,
        Some(OpResult::FailedBeforeChange { .. })
    ));
}

#[tokio::test]
async fn update_refuses_insufficient_space() {
    let fx = Fixture::new();
    {
        let mut w = fx.world();
        w.db_size = 10 * GIB;
        // 2 × база + выпуск + 1 ГиБ не помещается: 20 ГиБ свободно.
        w.free = 20 * GIB;
    }
    let err = fx.update().await.unwrap_err();
    assert!(matches!(err, CtlError::InsufficientSpace(_)), "{err}");
    assert_untouched(&fx);
}

fn assert_untouched(fx: &Fixture) {
    let ev = fx.events();
    assert!(!ev.iter().any(|e| e.starts_with("stop hub")), "{ev:#?}");
    assert!(!ev.iter().any(|e| e.starts_with("pg_dump")), "{ev:#?}");
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(
        fs::read_link(fx.layout.hub_current()).unwrap(),
        Path::new("releases").join(OLD)
    );
}

#[tokio::test]
async fn update_dump_failure_restarts_old_hub() {
    let fx = Fixture::new();
    fx.world().fail.insert("dump");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
    assert_eq!(rec.traffic, Traffic::Admitted);
    let ev = fx.events();
    let stop = pos(&ev, "stop hub");
    let dump = pos(&ev, "pg_dump failed");
    let restart = pos(&ev, &format!("up hub {OLD} public"));
    assert!(stop < dump && dump < restart, "{ev:#?}");
    assert!(!ev.iter().any(|e| e.starts_with(&format!("up hub {NEW}"))));
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    // Недописанный дамп удалён: место на диске возвращено.
    let leftovers: Vec<_> = fs::read_dir(fx.layout.backups())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(
        fs::read_link(fx.layout.web_parent().join("build")).unwrap(),
        Path::new("releases").join(OLD)
    );
}

#[tokio::test]
async fn update_candidate_failure_restores_into_separate_db_and_swaps() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    let rec = finished(fx.update().await.unwrap());
    let Some(OpResult::RolledBack { reason }) = &rec.result else {
        panic!("expected rolled_back, got {rec:#?}");
    };
    assert!(reason.contains("probe"), "{reason}");
    let p = phases(&rec);
    for phase in ["rollback_restore", "rollback_swap", "rollback_start"] {
        assert!(p.iter().any(|x| x == phase), "{phase} in {p:?}");
    }
    let ev = fx.events();
    let restore_db = rec.details.restore_db.clone().unwrap();
    let failed_db = rec.details.failed_db.clone().unwrap();
    let create = pos(&ev, &format!("create database {restore_db}"));
    let restore = pos(&ev, &format!("pg_restore into {restore_db}"));
    let swap = pos(
        &ev,
        &format!("swap canterlot->{failed_db} {restore_db}->canterlot"),
    );
    let old_fenced = pos(&ev, &format!("up hub {OLD} fenced"));
    let old_probe = pos(&ev, &format!("probe ok {OLD}"));
    let old_public = pos(&ev, &format!("up hub {OLD} public"));
    assert!(create < restore && restore < swap && swap < old_fenced);
    assert!(old_fenced < old_probe && old_probe < old_public);
    assert!(ev[old_public].contains("maintenance=true"), "{ev:#?}");

    {
        let w = fx.world();
        // Живая база — восстановленная копия, мигрированная хранится под именем failed.
        assert_eq!(w.dbs["canterlot"], w.dbs_created[&restore_db]);
        assert_eq!(w.dbs[&failed_db], LIVE_OID);
        assert_eq!(w.migrations["canterlot"], ["1 aa 1", "2 bb 1"]);
        assert_eq!(w.hub.as_deref(), Some(OLD));
    }
    assert_no_live_drop(&fx.runner.calls());
    assert!(
        !fx.runner
            .calls()
            .iter()
            .any(|c| stdin(c).to_lowercase().contains("drop database")),
        "rollback must not drop any database"
    );
    // Восстановленная база записана как новое тождество живой базы.
    let identity = rec.db_identity.clone().unwrap();
    assert_eq!(identity.database_oid, fx.world().dbs["canterlot"]);
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(
        fs::read_link(fx.layout.web_parent().join("build")).unwrap(),
        Path::new("releases").join(OLD)
    );
    assert_eq!(
        fs::read_link(fx.layout.hub_current()).unwrap(),
        Path::new("releases").join(OLD)
    );
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(compose.contains(&format!("/opt/canterlot/hub/releases/{OLD}:")));
}

#[tokio::test]
async fn update_restore_failure_leaves_live_db_and_stays_fenced() {
    let fx = Fixture::new();
    {
        let mut w = fx.world();
        w.fail.insert("candidate");
        w.fail.insert("restore");
    }
    let rec = finished(fx.update().await.unwrap());
    let Some(OpResult::NeedsOwner { steps }) = &rec.result else {
        panic!("expected needs_owner, got {rec:#?}");
    };
    let text = steps.join("\n");
    assert!(text.contains("pg_restore"), "{text}");
    assert!(
        text.contains(rec.dump.as_ref().unwrap().to_str().unwrap()),
        "{text}"
    );
    assert_eq!(rec.traffic, Traffic::Fenced);
    assert!(web::maintenance_flag(&fx.layout).exists());
    {
        let w = fx.world();
        assert_eq!(w.dbs["canterlot"], LIVE_OID);
        assert_eq!(w.hub, None, "hub must stay stopped");
    }
    let ev = fx.events();
    assert!(!ev.iter().any(|e| e.starts_with("swap")));
    assert!(!ev.iter().any(|e| e.starts_with(&format!("up hub {OLD}"))));
    let last_stop = ev.iter().rposition(|e| e.starts_with("stop hub")).unwrap();
    let last_up = ev.iter().rposition(|e| e.starts_with("up hub")).unwrap();
    assert!(last_stop > last_up, "{ev:#?}");
    assert_no_live_drop(&fx.runner.calls());

    // Следующий запуск не начинает новое обновление поверх такого состояния.
    let err = fx.update().await.unwrap_err();
    assert!(matches!(err, CtlError::NeedsOwnerPending(_)), "{err}");
}

#[tokio::test]
async fn update_after_admit_is_forward_only() {
    let fx = Fixture::new();
    // Прежний откат оставил базу failed; её удаление после успеха падает.
    let stale = "canterlot_failed_0190000000007000800000000000000a";
    fx.world().dbs.insert(stale.into(), 20000);
    let mut old = OpRecord::new(OpKind::Update, Some(v(NEW)));
    old.id = ops::OpId("01900000-0000-7000-8000-00000000000a".into());
    old.details = OpDetails {
        failed_db: Some(stale.into()),
        ..OpDetails::default()
    };
    old.result = Some(OpResult::RolledBack {
        reason: "test".into(),
    });
    fs::write(
        fx.layout.ops_dir().join(format!("{}.json", old.id)),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    fx.world().fail.insert("drop");

    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert!(
        rec.details.warnings.iter().any(|w| w.contains(stale)),
        "{:?}",
        rec.details.warnings
    );
    let ev = fx.events();
    assert!(ev.iter().any(|e| e.starts_with("drop failed")), "{ev:#?}");
    assert!(!ev.iter().any(|e| e.starts_with("create database")));
    assert!(!ev.iter().any(|e| e.starts_with("swap")));
    assert!(!ev.iter().any(|e| e.starts_with(&format!("up hub {OLD}"))));
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
}

#[tokio::test]
async fn update_retention_drops_only_recorded_scratch_databases() {
    let fx = Fixture::new();
    let stale = "canterlot_failed_0190000000007000800000000000000a";
    let foreign = "canterlot_failed_0190000000007000800000000000000b";
    {
        let mut w = fx.world();
        w.dbs.insert(stale.into(), 20000);
        w.dbs.insert(foreign.into(), 20001);
    }
    let mut old = OpRecord::new(OpKind::Update, Some(v(NEW)));
    old.id = ops::OpId("01900000-0000-7000-8000-00000000000a".into());
    old.details.failed_db = Some(stale.into());
    old.result = Some(OpResult::RolledBack {
        reason: "test".into(),
    });
    fs::write(
        fx.layout.ops_dir().join(format!("{}.json", old.id)),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done));
    {
        let w = fx.world();
        assert!(!w.dbs.contains_key(stale));
        // База, которой нет ни в одной записи, не трогается, даже если имя похоже.
        assert!(w.dbs.contains_key(foreign));
    }
    assert_no_live_drop(&fx.runner.calls());
}

#[tokio::test]
async fn update_resumes_recorded_operation() {
    let fx = Fixture::new();
    // Процесс умирает на первой проверке кандидата: запись остаётся на фазе candidate.
    let crashed = fx
        .update_crashing(|w, cmd| has(cmd, &["probe"]) && w.hub.as_deref() == Some(NEW))
        .await;
    assert!(crashed, "first run must crash");
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "candidate");
    assert_eq!(open.traffic, Traffic::Fenced);
    let dumps_before = fx.count("pg_dump");
    assert_eq!(dumps_before, 1);

    // Статус видит незавершённую операцию.
    let report = canterlot_ctl::status::status(&fx.layout, &fx.runner)
        .await
        .unwrap();
    assert_eq!(
        report.running.as_ref().map(|r| r.id.clone()),
        Some(open.id.0.clone())
    );

    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.id, open.id, "resume continues the same operation");
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert_eq!(fx.count("pg_dump"), 1, "resume must not dump again");
    assert!(!web::maintenance_flag(&fx.layout).exists());

    // Другая версия при незавершённой операции — отказ, а не новая операция.
    let fx = Fixture::new();
    assert!(
        fx.update_crashing(|w, cmd| has(cmd, &["probe"]) && w.hub.as_deref() == Some(NEW))
            .await
    );
    let other = fx.release("1.4.0");
    assert!(matches!(
        fx.update_from(&other).await.unwrap_err(),
        CtlError::Unfinished(_)
    ));
}

#[tokio::test]
async fn update_resumes_interrupted_restore_and_after_swap() {
    // Сбой посреди pg_restore: продолжение заменяет недовосстановленную служебную базу.
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(
            |_, cmd| cmd.program == "sh" && cmd.args.iter().any(|a| a == "--exit-on-error")
        )
        .await
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_restore");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("pg_dump"), 1);
    assert_eq!(fx.count("swap"), 1);
    assert_no_live_drop(&fx.runner.calls());

    // Сбой сразу после обмена имён: продолжение видит обмен по oid и не повторяет его.
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| w.swapped && stdin(cmd).contains("from pg_database"))
            .await
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_swap");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("swap"), 1, "swap must not run twice");
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
}

#[tokio::test]
async fn update_refuses_ambiguous_record() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| w.swapped && stdin(cmd).contains("from pg_database"))
            .await
    );
    // Кто-то тронул базы между запусками: ни «до обмена», ни «после обмена».
    {
        let mut w = fx.world();
        let restored = w.dbs.remove("canterlot").unwrap();
        w.dbs.insert("canterlot_manual".into(), restored);
    }
    let calls_before = fx.runner.calls().len();
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected ambiguous, got {err}");
    };
    assert_eq!(rec.phase, "rollback_swap");
    assert!(
        !rec.details.manual.is_empty(),
        "manual check must be printed"
    );
    let later = &fx.runner.calls()[calls_before..];
    for call in later {
        let sql = stdin(call).to_lowercase();
        assert!(!sql.contains("alter database"), "{call:?}");
        assert!(!sql.contains("drop database"), "{call:?}");
        assert!(!sql.contains("create database"), "{call:?}");
        assert!(!has(call, &["up"]), "{call:?}");
    }
    // Запись не закрыта: следующий запуск снова откажет, а не начнёт новую операцию.
    assert!(ops::unfinished(&fx.layout.ops_dir()).unwrap().is_some());

    // Запись с незнакомой фазой — тоже отказ.
    let fx = Fixture::new();
    let mut rec = OpRecord::new(OpKind::Update, Some(v(NEW)));
    rec.phase = "mystery".into();
    ops::begin(&fx.layout.ops_dir(), rec).unwrap();
    assert!(matches!(
        fx.update().await.unwrap_err(),
        CtlError::Ambiguous(_)
    ));
}

#[tokio::test]
async fn update_args_version_mismatch_with_from_dir_is_refused() {
    let fx = Fixture::new();
    let dir = fx.release(NEW);
    let args = UpdateArgs {
        version: Some(v("1.4.0")),
        from_dir: Some(dir),
        force: false,
        hub_chain: false,
    };
    let err = update_hub(&args, &fx.layout, &fx.runner, &fx.src(), &host())
        .await
        .unwrap_err();
    assert!(err.to_string().starts_with("version_mismatch"), "{err}");
    assert!(fx.events().is_empty());
}

// Compose v5.8.0: `docker compose ps --all --format '{{.State}}' hub` печатает одно
// состояние в строке (без `--all` остановленный контейнер не показан), а не JSON-массив.
fn is_ps_state(cmd: &Cmd) -> bool {
    has(cmd, &["ps", "--all", "--format", "{{.State}}", "hub"])
}

/// Состояние контейнера и его журнал подменяются раньше проверки готовности хаба.
fn failing_candidate(state: &str) -> FakeRunner {
    let runner = FakeRunner::new();
    let state = state.to_owned();
    runner.respond(move |cmd| {
        if is_ps_state(cmd) {
            return Some(Output::ok(state.clone()));
        }
        if has(cmd, &["logs", "--no-color", "--tail", "20", "hub"]) {
            return Some(Output {
                status: 0,
                stdout: Vec::new(),
                stderr: b"migration 0003 failed: relation \"jobs\" already exists\n".to_vec(),
            });
        }
        if has(cmd, &["exec", "-T", "hub"]) && has(cmd, &["probe"]) {
            return Some(Output {
                status: 1,
                stdout: format!("{{\"ready\":false,\"version\":\"{NEW}\"}}\n").into_bytes(),
                stderr: Vec::new(),
            });
        }
        None
    });
    runner
}

#[tokio::test]
async fn probe_stops_when_candidate_container_exited() {
    let fx = Fixture::new();
    let runner = failing_candidate("exited\n");
    let err = probe(&runner, &fx.layout, &host(), &v(NEW))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("exited"), "{text}");
    assert!(text.contains("migration 0003 failed"), "{text}");
    assert_eq!(
        runner.calls().iter().filter(|c| is_ps_state(c)).count(),
        1,
        "must stop after one state check"
    );
    assert!(
        !runner
            .calls()
            .iter()
            .any(|c| has(c, &["exec", "-T", "hub"]) && has(c, &["probe"])),
        "must not exec probe on a dead container"
    );
}

#[tokio::test]
async fn probe_retries_while_container_restarting() {
    let fx = Fixture::new();
    let runner = failing_candidate("restarting\n");
    let err = probe(&runner, &fx.layout, &host(), &v(NEW))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("hub probe exited with 1"), "{text}");
    assert!(!text.contains("container is restarting"), "{text}");
    assert_eq!(
        runner.calls().iter().filter(|c| is_ps_state(c)).count(),
        host().retries as usize,
        "a transient restart must not cut the retry loop short"
    );
}

#[tokio::test]
async fn probe_retries_when_container_is_not_listed() {
    let fx = Fixture::new();
    let runner = failing_candidate("");
    let err = probe(&runner, &fx.layout, &host(), &v(NEW))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("hub probe exited with 1"), "{text}");
    assert_eq!(
        runner.calls().iter().filter(|c| is_ps_state(c)).count(),
        host().retries as usize,
        "an empty ps output means no container yet, not a failure verdict"
    );
}

#[tokio::test]
async fn probe_failure_reason_includes_candidate_log_tail() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    fx.world().hub = Some(NEW.into());
    let runner = failing_candidate("running\n");
    let err = probe(&runner, &fx.layout, &host(), &v(NEW))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("hub probe exited with 1"), "{text}");
    assert!(
        text.contains("migration 0003 failed"),
        "the failed migration must be named: {text}"
    );
}

/// Отредактированный compose не перерисовывается молча: перед окном установщик
/// требует ровно свой прежний рендер, а не «похожий» файл с доверием внутри.
#[tokio::test]
async fn an_edited_compose_before_fence_is_refused_without_any_command() {
    let fx = Fixture::new();
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let mut text = fs::read_to_string(&compose).unwrap();
    text.push_str("      - SSL_CERT_FILE=/srv/private/ca.pem\n");
    fs::write(&compose, &text).unwrap();
    let dir = fx.release("1.76.0");

    let err = fx.update_from(&dir).await.unwrap_err();
    let message = err.to_string();
    assert!(message.contains("compose_trust_unverified"), "{message}");
    assert!(
        !message.contains("/srv/private"),
        "the edit leaked: {message}"
    );
    assert!(fx.events().is_empty(), "{:#?}", fx.events());
    assert!(!web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_eq!(fs::read_to_string(&compose).unwrap(), text);
    let rec = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    assert!(
        matches!(rec.result, Some(OpResult::FailedBeforeChange { .. })),
        "{rec:#?}"
    );
}

/// Сравнение побайтное: даже безобидная правка файла не даёт перейти на новый режим,
/// потому что доказать отсутствие чужого доверия в нём больше нельзя.
#[tokio::test]
async fn a_single_extra_byte_also_stops_the_public_roots_switch() {
    let fx = Fixture::new();
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let mut text = fs::read_to_string(&compose).unwrap();
    text.push('\n');
    fs::write(&compose, &text).unwrap();
    let dir = fx.release("1.76.0");

    let err = fx.update_from(&dir).await.unwrap_err();
    assert!(
        err.to_string().contains("compose_trust_unverified"),
        "{err}"
    );
    assert!(fx.events().is_empty(), "{:#?}", fx.events());
    assert_eq!(fs::read_to_string(&compose).unwrap(), text);
}

/// Прежнего файла нет — доверие установленной версии не доказать; отказ до команд.
#[tokio::test]
async fn a_missing_compose_before_fence_refuses_the_switch() {
    let fx = Fixture::new();
    fs::remove_file(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    let dir = fx.release("1.76.0");

    let err = fx.update_from(&dir).await.unwrap_err();
    assert!(
        err.to_string().contains("tls_trust_evidence_unavailable"),
        "{err}"
    );
    assert!(fx.events().is_empty(), "{:#?}", fx.events());
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

/// Прежний выпуск 1.74 рендерит compose тем же кодом: его байты доказуемы, и переход
/// на 1.75.0 включает маркер публичных корней.
#[tokio::test]
async fn an_untouched_1_74_compose_moves_to_the_public_roots_mode() {
    let fx = Fixture::with_old("1.74.0");
    let dir = fx.release("1.75.0");

    let rec = finished(fx.update_from(&dir).await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    let compose = fs::read_to_string(fx.layout.compose_dir().join("compose.yaml")).unwrap();
    assert!(
        compose.contains("      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n"),
        "{compose}"
    );
}

/// Правка в окне до остановки хаба: запись уходит в ручную проверку, обслуживание и
/// запущенный хаб остаются как были, compose не переписывается.
#[tokio::test]
async fn an_edit_during_the_window_is_ambiguous_and_preserves_the_state() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| has(cmd, &["stop", "hub"]))
            .await,
        "the first run must crash before the hub stops"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "fence");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.count("stop hub"), 0, "no stop on resume");
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Кандидат уже мог применить миграции: правка compose после его запуска не ведёт ни в
/// прежний выпуск, ни в восстановление базы. Всё остаётся на месте для ручной проверки.
#[tokio::test]
async fn an_edit_after_the_candidate_started_is_ambiguous() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |w, cmd| {
            has(cmd, &["exec", "-T", "hub"]) && w.hub.as_deref() == Some("1.76.0")
        })
        .await,
        "the first run must crash after the candidate started"
    );
    assert_eq!(fx.world().hub.as_deref(), Some("1.76.0"));
    assert!(
        fx.events()
            .iter()
            .any(|event| event.starts_with("up hub 1.76.0 fenced")),
        "the candidate container was started: {:#?}",
        fx.events()
    );
    // Кандидат мог применить миграции: продолжение обязано их сохранить.
    fx.world()
        .migrations
        .get_mut("canterlot")
        .unwrap()
        .push("3 cc 1".into());
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = text.replace("      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n", "");
    fs::write(&compose, &edited).unwrap();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "candidate");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(
        fx.world().hub.as_deref(),
        Some("1.76.0"),
        "the candidate hub stays; the old hub is not started"
    );
    assert!(
        fx.world().migrations["canterlot"]
            .iter()
            .any(|row| row.starts_with("3 ")),
        "the migrated database is neither restored nor swapped"
    );
    assert_eq!(fx.count("up hub 1.2.3"), 0);
    assert_eq!(fx.count("pg_restore"), 0);
    assert_eq!(fx.count("swap"), 0);
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
    let dump = rec.dump.clone().expect("the dump path stays in the record");
    assert!(dump.is_file(), "the pre-update dump is kept");
}

/// Пропавший compose после запуска кандидата — та же ручная неоднозначность.
#[tokio::test]
async fn a_compose_missing_after_the_candidate_started_is_ambiguous() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |w, cmd| {
            has(cmd, &["exec", "-T", "hub"]) && w.hub.as_deref() == Some("1.76.0")
        })
        .await
    );
    fx.world()
        .migrations
        .get_mut("canterlot")
        .unwrap()
        .push("3 cc 1".into());
    let compose = fx.layout.compose_dir().join("compose.yaml");
    fs::remove_file(&compose).unwrap();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "candidate");
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.world().hub.as_deref(), Some("1.76.0"));
    assert!(
        fx.world().migrations["canterlot"]
            .iter()
            .any(|row| row.starts_with("3 ")),
        "the migrated database is neither restored nor swapped"
    );
    assert_eq!(fx.count("up hub 1.2.3"), 0);
    assert!(!compose.exists(), "a missing file is not recreated");
}

/// Фиксация не публикуется по непроверенному compose: правка после кандидата оставляет
/// запись на admit, обслуживание включённым, а Caddy не перезагружается.
#[tokio::test]
async fn an_edit_after_the_candidate_stops_admit_before_publication() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| has(cmd, &["exec", "-T", "caddy"]))
            .await,
        "the first run must crash before admit publishes traffic"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = text.replace("      CANTERLOT_INSTALLER_TLS_ROOTS: \"public-v1\"\n", "");
    fs::write(&compose, &edited).unwrap();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "admit");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.count("caddy reload"), 0);
    assert_eq!(fx.count("up hub 1.76.0 public"), 0);
    assert_eq!(fx.world().hub.as_deref(), Some("1.76.0"));
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Старые цели не входят в новый режим: их поведение не меняется правкой compose.
#[tokio::test]
async fn a_legacy_target_ignores_the_compose_evidence() {
    let fx = Fixture::new();
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let mut text = fs::read_to_string(&compose).unwrap();
    text.push_str("# operator edit\n");
    fs::write(&compose, &text).unwrap();
    let dir = fx.release("1.5.0");

    let rec = finished(fx.update_from(&dir).await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert!(
        !fs::read_to_string(&compose)
            .unwrap()
            .contains("CANTERLOT_INSTALLER_TLS_ROOTS")
    );
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Прежний легитимный рендер, восстановленный перед фиксацией, не должен пройти
/// проверку admit по чужому историческому отпечатку: цель обязана быть точной.
#[tokio::test]
async fn a_restored_previous_render_does_not_pass_admit() {
    let fx = Fixture::new();
    let state = InstallState::load(&fx.layout).unwrap().unwrap();
    let previous = render::render_compose(&state, &v(OLD));
    let mut prior = ops::latest(&fx.layout.ops_dir()).unwrap().unwrap();
    prior.details.compose_digest = Some(sha256_hex(previous.as_bytes()));
    ops::checkpoint(&fx.layout.ops_dir(), &prior).unwrap();

    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| has(cmd, &["exec", "-T", "caddy"]))
            .await,
        "the first run must crash before admit publishes traffic"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    fs::write(&compose, &previous).unwrap();
    let events = fx.events().len();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "admit");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.events().len(), events, "no command after the refusal");
    assert_eq!(fs::read_to_string(&compose).unwrap(), previous);
    assert_eq!(fx.world().hub.as_deref(), Some("1.76.0"));
}

/// Продолжение после остановки хаба: правка compose не даёт снять второй дамп и не
/// останавливает хаб ещё раз.
#[tokio::test]
async fn an_edit_after_the_hub_stopped_stops_the_dump_on_resume() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| {
            cmd.program == "sh" && cmd.args.iter().any(|a| a == "pg_dump")
        })
        .await,
        "the first run must crash before the dump"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();
    let stops = fx.count("stop hub");
    let dumps = fx.count("pg_dump");

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert!(rec.result.is_none());
    assert_eq!(fx.count("stop hub"), stops, "no second stop");
    assert_eq!(fx.count("pg_dump"), dumps, "no dump on resume");
    assert_eq!(rec.phase, "dump");
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Продолжение отката с изменённым compose не трогает базы и не переписывает файл.
#[tokio::test]
async fn an_edit_during_rollback_is_ambiguous_without_db_changes() {
    let fx = Fixture::new();
    fx.world().fail.insert("candidate");
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| {
            cmd.program == "sh" && cmd.args.iter().any(|a| a == "--exit-on-error")
        })
        .await,
        "the first run must crash inside the restore"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();
    let events = fx.events().len();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "rollback_restore");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.events().len(), events, "{:#?}", fx.events());
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Сбой дампа уводит запись на возврат; правка compose перед подъёмом не должна
/// запускать прежний хаб и не должна её затирать.
#[tokio::test]
async fn an_edit_before_unfence_does_not_start_the_old_hub() {
    let fx = Fixture::new();
    fx.world().fail.insert("dump");
    let dir = fx.release("1.76.0");
    assert!(
        fx.update_crashing_from(dir.clone(), |_, cmd| has(
            cmd,
            &["up", "-d", "--no-deps", "hub"]
        ))
        .await,
        "the first run must crash before the old hub starts"
    );
    let compose = fx.layout.compose_dir().join("compose.yaml");
    let text = fs::read_to_string(&compose).unwrap();
    let edited = format!("{text}# operator edit\n");
    fs::write(&compose, &edited).unwrap();
    let ups = fx.count("up hub 1.2.3");

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "unfence");
    assert!(rec.result.is_none());
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_eq!(fx.count("up hub 1.2.3"), ups, "no old hub start");
    assert_eq!(fs::read_to_string(&compose).unwrap(), edited);
}

/// Запись без прежней версии не считается старой целью: сверка файлов обязана
/// отказать, а не выключиться на защищённой фазе.
#[tokio::test]
async fn a_record_without_previous_does_not_bypass_the_phase_check() {
    let fx = Fixture::new();
    let dir = fx.release("1.76.0");
    let mut rec = OpRecord::new(OpKind::Update, Some(v("1.76.0")));
    ops::advance(&fx.layout.ops_dir(), &mut rec, "fence").unwrap();

    let err = fx.update_from(&dir).await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous record, got {err}");
    };
    assert_eq!(rec.phase, "fence");
    assert!(rec.result.is_none());
    assert!(fx.events().is_empty(), "{:#?}", fx.events());
}

// --- Управляемый откат после снимка PBS: сохранность очереди вне заменяемой БД ---

fn managed_fixture() -> (Fixture, serde_json::Value) {
    let fx = Fixture::new();
    let binding = managed_binding(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD);
    fx.managed_hold(&binding);
    (fx, binding)
}

fn proof_of(doc: &serde_json::Value) -> &serde_json::Value {
    &doc["details"]["managed_rollback"]
}

fn assert_managed_hold(fx: &Fixture, round: i64, handoff: &str) {
    let key = format!("{INSTALLATION}:{round}");
    let row = fx
        .world()
        .row("canterlot", "maintenance_fences", &key)
        .cloned()
        .unwrap_or_else(|| panic!("maintenance fence {key} missing"));
    assert_eq!(row.get("state").map(String::as_str), Some("held"));
    assert_eq!(row.get("handoff").map(String::as_str), Some(handoff));
}

fn assert_managed_hold_present(fx: &Fixture) {
    assert_managed_hold(fx, 1, "unknown");
}

/// Поздняя заявка владельца без ключа и отмена после снимка PBS попадают в дамп до
/// остановки хаба и переживают автоматический локальный откат ровно один раз.
#[tokio::test]
async fn managed_rollback_preserves_late_owner_job_and_cancellation() {
    let (fx, _binding) = managed_fixture();
    let existing = "01900000-0000-7000-8000-000000000101";
    let late = "01900000-0000-7000-8000-000000000102";
    let canceled = "01900000-0000-7000-8000-000000000103";
    fx.add_job(existing, "echo existing", "waiting_lease");
    fx.add_job(canceled, "echo cancel me", "queued");
    {
        let mut world = fx.world();
        world.fail.insert("candidate");
        let late = late.to_owned();
        let canceled = canceled.to_owned();
        world.stop_hub_hook = Some(Box::new(move |w| {
            w.put_row(
                "canterlot",
                "jobs",
                &late,
                &[
                    ("id", &late),
                    ("owner_id", OWNER),
                    ("conversation_id", ""),
                    ("call_id", ""),
                    ("idempotency_key", ""),
                    ("owner_job", "true"),
                    ("machine_id", MANAGED_CARRIER),
                    ("state", "queued"),
                    ("attempt", "1"),
                    ("shell", "late-secret-payload-do-not-record"),
                    ("created_at", "2026-12-31T05:02:00Z"),
                ],
            );
            w.update_row(
                "canterlot",
                "jobs",
                &canceled,
                &[
                    ("state", "canceled"),
                    ("cancel_requested_at", "2026-12-31T05:01:00Z"),
                    ("cancel_reason", "owner"),
                ],
            );
        }));
    }

    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_eq!(fx.count("pg_dump"), 1);
    assert_eq!(
        fx.events()
            .iter()
            .filter(|e| e.starts_with("pg_restore into"))
            .count(),
        1
    );
    assert_eq!(fx.count("swap"), 1);
    {
        let world = fx.world();
        let late_row = world
            .row("canterlot", "jobs", late)
            .expect("late owner job must survive in the restored database");
        assert_eq!(late_row.get("state").map(String::as_str), Some("queued"));
        assert_eq!(late_row.get("owner_job").map(String::as_str), Some("true"));
        assert_eq!(
            late_row.get("conversation_id").map(String::as_str),
            Some("")
        );
        assert_eq!(late_row.get("call_id").map(String::as_str), Some(""));
        assert_eq!(
            late_row.get("idempotency_key").map(String::as_str),
            Some("")
        );
        let canceled_row = world
            .row("canterlot", "jobs", canceled)
            .expect("cancellation must survive");
        assert_eq!(
            canceled_row.get("state").map(String::as_str),
            Some("canceled")
        );
        assert_eq!(
            canceled_row.get("cancel_reason").map(String::as_str),
            Some("owner")
        );
        assert_eq!(
            world.row_count("canterlot", "jobs"),
            3,
            "late job and canceled job exist once alongside the other rows"
        );
    }
    assert_managed_hold_present(&fx);

    let doc = fx.record_json(&rec.id);
    let proof = proof_of(&doc);
    assert_eq!(
        proof["maintenance_operation_id"].as_str(),
        Some(MANAGED_OPERATION)
    );
    assert_ne!(
        proof["maintenance_operation_id"].as_str(),
        Some(rec.id.0.as_str()),
        "ctl operation id must not be confused with the maintenance operation id"
    );
    assert_eq!(proof["maintenance_round"].as_i64(), Some(1));
    assert_eq!(proof["installation_id"].as_str(), Some(INSTALLATION));
    assert_eq!(proof["restore_generation"].as_str(), Some(GENERATION));
    assert_eq!(proof["target_version"].as_str(), Some(NEW));
    assert_eq!(proof["target_build_identity"].as_str(), Some(MANAGED_BUILD));
    assert_eq!(
        proof["original_database_oid"].as_u64(),
        Some(LIVE_OID as u64)
    );
    assert_eq!(
        proof["dump_sha256"].as_str().map(str::len),
        Some(64),
        "proof must bind the dump bytes"
    );
    let queue = &proof["queue_boundary"];
    assert_eq!(queue["sha256"].as_str().map(str::len), Some(64));
    assert!(
        queue["tables"]
            .as_array()
            .is_some_and(|tables| !tables.is_empty()),
        "proof must bind the accepted queue boundary"
    );
    let serialized = doc.to_string();
    assert!(serialized.contains("managed_rollback"));
    assert!(!serialized.contains("late-secret-payload-do-not-record"));
    assert!(!serialized.contains("echo cancel me"));
    assert!(!rec.details.manual.iter().any(|m| m.contains("late-secret")));
}

/// Старый дамп с формально той же идентичностью и миграциями становится устаревшим,
/// если живая очередь изменилась после снятия дампа: обмен запрещается, живой источник
/// и восстановленная копия сохраняются, удержание остаётся.
#[tokio::test]
async fn managed_rollback_refuses_stale_dump_with_same_identity() {
    let (fx, _binding) = managed_fixture();
    let baseline = "01900000-0000-7000-8000-000000000111";
    let late = "01900000-0000-7000-8000-000000000112";
    fx.add_job(baseline, "echo baseline", "queued");
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|_, cmd| stdin(cmd).contains("-- canterlot lock boundary"))
            .await,
        "first run must stop at the real swap boundary"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_swap");
    let restore = open.details.restore_db.clone().expect("scratch name");
    assert!(fx.world().dbs.contains_key(&restore));

    fx.world().put_row(
        "canterlot",
        "jobs",
        late,
        &[
            ("id", late),
            ("owner_id", OWNER),
            ("conversation_id", ""),
            ("state", "queued"),
            ("shell", "stale-secret-payload-do-not-record"),
        ],
    );
    let swaps = fx.count("swap");
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_swap");
    assert_eq!(fx.count("swap"), swaps, "no swap on a stale dump");
    assert_eq!(fx.world().dbs["canterlot"], LIVE_OID);
    assert_eq!(fx.world().dbs[&restore], rec.details.restore_oid.unwrap());
    assert!(fx.world().hub.is_none());
    assert_eq!(
        fx.world()
            .row("canterlot", "jobs", late)
            .and_then(|row| row.get("state"))
            .map(String::as_str),
        Some("queued"),
        "live source and its late write must stay intact"
    );
    assert_managed_hold_present(&fx);
    assert!(
        fx.world()
            .allow_connections
            .get("canterlot")
            .copied()
            .unwrap_or(true),
        "refusal must restore connections to the preserved live source"
    );
    assert!(!rec.details.manual.is_empty());
    let manual = rec.details.manual.join("\n");
    assert!(manual.contains("jobs"), "{manual}");
    assert!(!manual.contains("stale-secret-payload-do-not-record"));
}

/// Пропавшая или изменённая внешняя запись обслуживания при активном удержании не
/// открывает традиционный путь и не запускает разрушительное восстановление.
#[tokio::test]
async fn managed_rollback_refuses_missing_or_changed_operation() {
    let (fx, _binding) = managed_fixture();
    fs::remove_file(
        fx.layout
            .hub_data()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous managed refusal, got {err}");
    };
    assert_eq!(rec.phase, "prepare");
    assert_eq!(fx.count("stop hub"), 0);
    assert_eq!(fx.count("pg_dump"), 0);
    assert_eq!(fx.count("swap"), 0);
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());

    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000121",
        "echo keep",
        "queued",
    );
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| {
            !w.swapped && has(cmd, &["up", "-d", "--force-recreate", "--no-deps", "hub"])
        })
        .await,
        "first run must stop before starting the candidate"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "candidate");
    let changed = managed_binding(
        "01900000-0000-7000-8000-0000000000f9",
        1,
        NEW,
        MANAGED_BUILD,
    );
    write_external_record(&fx.layout, &changed);
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous changed-operation refusal, got {err}");
    };
    assert_eq!(rec.phase, "candidate");
    assert_eq!(fx.count(&format!("up hub {NEW}")), 0);
    assert_eq!(fx.count("swap"), 0);
    assert!(fx.world().hub.is_none());
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());
}

/// Писатель, вернувшийся к моменту финальной сверки или обмена, останавливает обмен:
/// живая база и восстановленная копия сохраняются, удержание не снимается.
#[tokio::test]
async fn managed_rollback_refuses_writer_race_at_swap_boundary() {
    for mode in ["late_row", "active_session"] {
        let (fx, _binding) = managed_fixture();
        fx.add_job(
            "01900000-0000-7000-8000-000000000131",
            "echo baseline",
            "queued",
        );
        fx.world().fail.insert("candidate");
        let race = "01900000-0000-7000-8000-000000000132";
        {
            let mut world = fx.world();
            if mode == "late_row" {
                let race = race.to_owned();
                world.lock_hook = Some(Box::new(move |w| {
                    w.put_row(
                        "canterlot",
                        "jobs",
                        &race,
                        &[
                            ("id", race.as_str()),
                            ("owner_id", OWNER),
                            ("state", "queued"),
                            ("shell", "writer-race-secret-do-not-record"),
                        ],
                    );
                }));
            } else {
                world.active_sessions = 1;
            }
        }
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{mode}: expected an ambiguous refusal, got {err}");
        };
        assert_eq!(rec.phase, "rollback_swap", "{mode}");
        assert_eq!(fx.count("swap"), 0, "{mode}");
        assert_eq!(fx.world().dbs["canterlot"], LIVE_OID, "{mode}");
        assert!(fx.world().hub.is_none(), "{mode}");
        assert!(
            fx.world()
                .allow_connections
                .get("canterlot")
                .copied()
                .unwrap_or(true),
            "{mode}: live source must be connectable after refusal"
        );
        let restore = rec.details.restore_db.clone().unwrap();
        assert!(fx.world().dbs.contains_key(&restore), "{mode}");
        assert!(!rec.details.manual.is_empty(), "{mode}");
        let manual = rec.details.manual.join("\n");
        assert!(
            !manual.contains("writer-race-secret-do-not-record"),
            "{mode}: {manual}"
        );
        if mode == "late_row" {
            assert!(
                fx.world().row("canterlot", "jobs", race).is_some(),
                "live source keeps the raced row"
            );
            assert!(manual.contains("jobs"), "{manual}");
        }
        assert_managed_hold_present(&fx);
    }
}

/// Прерванное восстановление продолжается один раз, а потерянный ответ после обмена
/// распознаётся по oid: повтор не обменивает базы второй раз.
#[tokio::test]
async fn managed_rollback_resumes_interrupted_restore_and_lost_swap_reply() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000141",
        "echo restore",
        "queued",
    );
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|_, cmd| {
            cmd.program == "sh" && cmd.args.iter().any(|a| a == "--exit-on-error")
        })
        .await
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_restore");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("pg_dump"), 1);
    assert_eq!(
        fx.events()
            .iter()
            .filter(|e| e.starts_with("pg_restore into"))
            .count(),
        1
    );
    assert_eq!(fx.count("swap"), 1);
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_managed_hold_present(&fx);

    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000142",
        "echo swap",
        "queued",
    );
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| w.swapped && stdin(cmd).contains("from pg_database"))
            .await,
        "first run must lose the response after swapping"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_swap");
    assert_eq!(fx.count("swap"), 1);
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("swap"), 1, "resume must not swap again");
    assert_eq!(fx.count("pg_dump"), 1);
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert!(
        fx.world()
            .row("canterlot", "jobs", "01900000-0000-7000-8000-000000000142")
            .is_some()
    );
    assert_managed_hold_present(&fx);
}

/// Перед запуском прежнего хаба шаг rollback_start заново сверяет границу очереди:
/// поздняя запись в восстановленную базу не даёт запустить службу и снять удержание.
#[tokio::test]
async fn managed_rollback_revalidates_before_restarting_previous_hub() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000151",
        "echo start",
        "queued",
    );
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| {
            w.swapped && has(cmd, &["up", "-d", "--force-recreate", "--no-deps", "hub"])
        })
        .await,
        "first run must stop at rollback_start before starting the old hub"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_start");
    assert_eq!(fx.count(&format!("up hub {OLD}")), 0);
    let late = "01900000-0000-7000-8000-000000000152";
    fx.world().put_row(
        "canterlot",
        "jobs",
        late,
        &[
            ("id", late),
            ("owner_id", OWNER),
            ("state", "queued"),
            ("shell", "restart-secret-payload-do-not-record"),
        ],
    );
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous rollback_start refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_start");
    assert_eq!(
        fx.count(&format!("up hub {OLD}")),
        0,
        "previous hub must not start after the boundary changed"
    );
    assert!(fx.world().hub.is_none());
    assert!(fx.world().row("canterlot", "jobs", late).is_some());
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());
    assert!(
        !rec.details
            .manual
            .iter()
            .any(|m| m.contains("restart-secret-payload-do-not-record"))
    );
}

/// Управляемая внешняя запись проверяется по тем же правилам, что и в хабе:
/// подделанные область, состав, поколение допуска, квитанция и попытка не
/// проходят как неуправляемая установка, даже если строки запрета совпадают.
#[tokio::test]
async fn managed_validation_matches_hub_external_contract() {
    let cases = [
        "fake_scope",
        "uppercase_scope",
        "unsorted_members",
        "duplicate_member",
        "carrier_mismatch",
        "two_carriers",
        "negative_generation",
        "missing_receipt",
        "receipt_attempt_mismatch",
        "receipt_notes_mismatch",
        "receipt_started_before_issued",
        "issued_zero",
        "snapshot_digest_bad",
        "volid_bad",
        "attempt_missing",
        "unknown_phase",
    ];
    for case in cases {
        let fx = Fixture::new();
        let base = managed_binding(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD);
        let mut doc = valid_external_document(&base);
        {
            let current = doc["current"].as_object_mut().unwrap();
            match case {
                "fake_scope" => {
                    current["binding"]["scope_digest"] = serde_json::Value::String("ab".repeat(32));
                }
                "uppercase_scope" => {
                    let scope = scope_digest_hex(&current["binding"]["members"]);
                    current["binding"]["scope_digest"] =
                        serde_json::Value::String(scope.to_uppercase());
                }
                "unsorted_members" => {
                    let members = serde_json::json!([
                        {"machine_id": MANAGED_RUNNER, "role": "runner", "admission_generation": 1},
                        {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 1}
                    ]);
                    let scope = scope_digest_hex(&members);
                    current["binding"]["members"] = members;
                    current["binding"]["scope_digest"] = serde_json::Value::String(scope);
                }
                "duplicate_member" => {
                    let members = serde_json::json!([
                        {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 1},
                        {"machine_id": MANAGED_CARRIER, "role": "runner", "admission_generation": 1}
                    ]);
                    let scope = scope_digest_hex(&members);
                    current["binding"]["members"] = members;
                    current["binding"]["scope_digest"] = serde_json::Value::String(scope);
                }
                "carrier_mismatch" => {
                    let members = serde_json::json!([
                        {"machine_id": MANAGED_RUNNER, "role": "carrier", "admission_generation": 1}
                    ]);
                    let scope = scope_digest_hex(&members);
                    current["binding"]["members"] = members;
                    current["binding"]["scope_digest"] = serde_json::Value::String(scope);
                }
                "two_carriers" => {
                    let members = serde_json::json!([
                        {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 1},
                        {"machine_id": MANAGED_RUNNER, "role": "carrier", "admission_generation": 1}
                    ]);
                    let scope = scope_digest_hex(&members);
                    current["binding"]["members"] = members;
                    current["binding"]["scope_digest"] = serde_json::Value::String(scope);
                }
                "negative_generation" => {
                    let members = serde_json::json!([
                        {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": -1}
                    ]);
                    let scope = scope_digest_hex(&members);
                    current["binding"]["members"] = members;
                    current["binding"]["scope_digest"] = serde_json::Value::String(scope);
                }
                "missing_receipt" => {
                    current["receipt"] = serde_json::Value::Null;
                }
                "receipt_attempt_mismatch" => {
                    current["receipt"]["attempt_id"] =
                        serde_json::Value::String("01900000-0000-7000-8000-0000000000a2".into());
                }
                "receipt_notes_mismatch" => {
                    current["receipt"]["identity"]["notes"] =
                        serde_json::Value::String(format!("pre-abcdef012345-{}", MANAGED_ATTEMPT));
                }
                "receipt_started_before_issued" => {
                    current["receipt"]["identity"]["started_unix"] =
                        serde_json::Value::from(1_759_999_999i64);
                    current["receipt"]["identity"]["verified_unix"] =
                        serde_json::Value::from(1_760_000_000i64);
                }
                "issued_zero" => {
                    current["attempt_issued_unix"] = serde_json::Value::from(0);
                }
                "snapshot_digest_bad" => {
                    current["receipt"]["snapshot_record_sha256"] =
                        serde_json::Value::String("zz".repeat(32));
                }
                "volid_bad" => {
                    current["receipt"]["identity"]["volid"] =
                        serde_json::Value::String("bad volid".into());
                }
                "attempt_missing" => {
                    current["attempt_id"] = serde_json::Value::Null;
                }
                "unknown_phase" => {
                    current["phase"] = serde_json::Value::String("mystery".into());
                }
                _ => unreachable!(),
            }
        }
        write_external_document(&fx.layout, &doc);
        install_hold_row(&mut fx.world(), &doc["current"]["binding"]);
        if case == "receipt_notes_mismatch" {
            let notes = doc["current"]["receipt"]["identity"]["notes"]
                .as_str()
                .unwrap();
            let valid_notes = format!("pre-0123456789ab-{MANAGED_ATTEMPT}");
            assert_ne!(
                notes,
                valid_notes.as_str(),
                "mismatch case must differ from the valid receipt notes"
            );
        }
        let err = match fx.update().await {
            Ok(report) => panic!(
                "{case}: expected an ambiguous managed refusal, got unexpected success {report:?}"
            ),
            Err(err) => err,
        };
        let CtlError::Ambiguous(rec) = err else {
            panic!("{case}: expected an ambiguous managed refusal, got {err}");
        };
        assert_eq!(rec.phase, "prepare", "{case}");
        assert_eq!(fx.count("stop hub"), 0, "{case}: {:?}", fx.events());
        assert_eq!(fx.count("pg_dump"), 0, "{case}");
        assert_eq!(fx.count("swap"), 0, "{case}");
        assert_eq!(fx.world().hub.as_deref(), Some(OLD), "{case}");
        assert_managed_hold_present(&fx);
        assert!(!rec.details.manual.is_empty(), "{case}");
    }
}

/// Нулевое поколение допуска допустимо (значение по умолчанию миграции 0126),
/// а упорядоченный одиночный носитель с точным отпечатком области принимается.
#[tokio::test]
async fn managed_rollback_accepts_zero_generation_and_ordered_members() {
    let fx = Fixture::new();
    let members = serde_json::json!([
        {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 0},
        {"machine_id": MANAGED_RUNNER, "role": "runner", "admission_generation": 0}
    ]);
    let binding = managed_binding_with_members(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD, members);
    write_external_document(&fx.layout, &valid_external_document(&binding));
    install_hold_row(&mut fx.world(), &binding);
    fx.world().fail.insert("candidate");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    let doc = fx.record_json(&rec.id);
    let proof = proof_of(&doc);
    assert_eq!(
        proof["maintenance_operation_id"].as_str(),
        Some(MANAGED_OPERATION)
    );
    assert_eq!(
        proof["scope_digest"].as_str(),
        binding["scope_digest"].as_str()
    );
    assert_eq!(
        proof["maintenance_carrier_id"].as_str(),
        Some(MANAGED_CARRIER)
    );
    assert_managed_hold_present(&fx);
}

/// Действительная история доказанной отмены без активной операции — нормальная
/// неуправляемая установка; испорченная или пустая запись — отказ, не старый путь.
#[tokio::test]
async fn managed_valid_aborted_history_is_legacy_but_invalid_is_not() {
    let fx = Fixture::new();
    let binding = managed_binding(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD);
    let doc = serde_json::json!({
        "format": 1,
        "installation_id": INSTALLATION,
        "current": null,
        "last_aborted": {
            "installation_id": INSTALLATION,
            "operation_id": MANAGED_OPERATION,
            "round": 1,
            "coordinator_id": MANAGED_COORDINATOR,
            "coordinator_generation": MANAGED_COORDINATOR_GENERATION,
            "carrier_id": MANAGED_CARRIER,
            "restore_generation": GENERATION,
            "members": binding["members"],
            "scope_digest": binding["scope_digest"],
            "target": {"version": NEW, "build_identity": MANAGED_BUILD}
        }
    });
    write_external_document(&fx.layout, &doc);
    fx.world().maintenance_tables = true;
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert!(rec.details.managed_rollback.is_none());

    for case in ["empty_record", "invalid_aborted_binding"] {
        let fx = Fixture::new();
        let mut bad = doc.clone();
        if case == "empty_record" {
            bad["last_aborted"] = serde_json::Value::Null;
        } else {
            bad["last_aborted"]["scope_digest"] = serde_json::Value::String("ab".repeat(32));
        }
        write_external_document(&fx.layout, &bad);
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{case}: expected an ambiguous refusal, got {err}");
        };
        assert_eq!(rec.phase, "prepare", "{case}");
        assert_eq!(fx.count("stop hub"), 0, "{case}");
        assert_eq!(fx.count("pg_dump"), 0, "{case}");
        assert_eq!(fx.world().hub.as_deref(), Some(OLD), "{case}");
        assert!(!rec.details.manual.is_empty(), "{case}");
    }
}

/// Между фазами привязка квитанции и области точная: новая квитанция или новый
/// состав с тем же владельцем не проходят уже записанное доказательство.
#[tokio::test]
async fn managed_rollback_binds_exact_receipt_and_scope_across_phases() {
    for case in ["receipt", "scope"] {
        let (fx, binding) = managed_fixture();
        fx.add_job(
            "01900000-0000-7000-8000-000000000161",
            "echo keep",
            "queued",
        );
        fx.world().fail.insert("candidate");
        assert!(
            fx.update_crashing(|w, cmd| {
                !w.swapped && has(cmd, &["up", "-d", "--force-recreate", "--no-deps", "hub"])
            })
            .await,
            "{case}: first run must stop before starting the candidate"
        );
        let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
        assert_eq!(open.phase, "candidate", "{case}");
        let mut doc = valid_external_document(&binding);
        if case == "receipt" {
            let new_attempt = "01900000-0000-7000-8000-0000000000a2";
            let current = doc["current"].as_object_mut().unwrap();
            current["attempt_id"] = serde_json::Value::String(new_attempt.into());
            current["attempt_issued_unix"] = serde_json::Value::from(1_760_000_100i64);
            current["receipt"]["attempt_id"] = serde_json::Value::String(new_attempt.into());
            current["receipt"]["snapshot_record_sha256"] =
                serde_json::Value::String("ef".repeat(32));
            current["receipt"]["identity"]["notes"] =
                serde_json::Value::String(format!("pre-0123456789ab-{new_attempt}"));
            current["receipt"]["identity"]["started_unix"] =
                serde_json::Value::from(1_760_000_100i64);
            current["receipt"]["identity"]["verified_unix"] =
                serde_json::Value::from(1_760_000_101i64);
            write_external_document(&fx.layout, &doc);
        } else {
            let members = serde_json::json!([
                {"machine_id": MANAGED_CARRIER, "role": "carrier", "admission_generation": 1},
                {"machine_id": MANAGED_RUNNER, "role": "runner", "admission_generation": 1}
            ]);
            let changed =
                managed_binding_with_members(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD, members);
            write_external_document(&fx.layout, &valid_external_document(&changed));
            install_hold_row(&mut fx.world(), &changed);
        }
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{case}: expected an ambiguous managed refusal, got {err}");
        };
        assert_eq!(rec.phase, "candidate", "{case}");
        assert_eq!(
            fx.count(&format!("up hub {NEW} fenced")),
            0,
            "{case}: candidate must not start with changed evidence"
        );
        assert_eq!(fx.count("swap"), 0, "{case}");
        assert_managed_hold_present(&fx);
        assert!(!rec.details.manual.is_empty(), "{case}");
        let serialized = fx.record_json(&rec.id).to_string();
        assert!(
            !serialized.contains("backup_storage") && !serialized.contains(&"cd".repeat(32)),
            "{case}: snapshot identity must not leak into the op record"
        );
    }
}

/// Запись в восстановленную копию после снятия её границы и до обмена запрещает
/// обмен: запрещать писателей нужно на обеих сторонах, а не только на живой базе.
#[tokio::test]
async fn managed_rollback_refuses_restored_copy_writer_at_swap_boundary() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000171",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    let race = "01900000-0000-7000-8000-000000000172";
    {
        let mut world = fx.world();
        let race = race.to_owned();
        world.lock_hook = Some(Box::new(move |w| {
            let Some(restore) = w
                .dbs
                .keys()
                .find(|name| name.starts_with("canterlot_restore_"))
                .cloned()
            else {
                return;
            };
            w.put_row(
                &restore,
                "jobs",
                &race,
                &[
                    ("id", &race),
                    ("owner_id", OWNER),
                    ("state", "queued"),
                    ("shell", "restore-race-secret-do-not-record"),
                ],
            );
        }));
    }
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_swap");
    assert_eq!(fx.count("swap"), 0, "no swap after a restored-copy write");
    assert_eq!(fx.world().dbs["canterlot"], LIVE_OID);
    let restore = rec.details.restore_db.clone().unwrap();
    assert!(fx.world().dbs.contains_key(&restore));
    assert!(
        fx.world()
            .allow_connections
            .get("canterlot")
            .copied()
            .unwrap_or(true)
    );
    assert!(
        fx.world()
            .allow_connections
            .get(&restore)
            .copied()
            .unwrap_or(true)
    );
    assert!(
        fx.world().row(&restore, "jobs", race).is_some(),
        "the raced restored copy is preserved for reconciliation"
    );
    assert_managed_hold_present(&fx);
    let manual = rec.details.manual.join("\n");
    assert!(manual.contains("jobs"), "{manual}");
    assert!(!manual.contains("restore-race-secret-do-not-record"));
}

/// Прерывание после запрета подключений к обеим базам, но до переименования:
/// продолжение заново открывает проверенную сторону, блокирует обе и сверяет
/// границы перед обменом.
#[tokio::test]
async fn managed_rollback_resumes_after_both_connections_blocked_before_swap() {
    let (fx, _binding) = managed_fixture();
    let baseline = "01900000-0000-7000-8000-000000000181";
    fx.add_job(baseline, "echo baseline", "queued");
    fx.world().fail.insert("candidate");
    let crashed = fx
        .update_crashing(|w, cmd| {
            let restore_locked = w.dbs.keys().any(|name| {
                name.starts_with("canterlot_restore_")
                    && w.allow_connections.get(name) == Some(&false)
            });
            w.allow_connections.get("canterlot") == Some(&false)
                && restore_locked
                && stdin(cmd).starts_with("begin;")
        })
        .await;
    assert!(
        crashed,
        "first run must stop after both databases were locked out"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_swap");
    let restore = open.details.restore_db.clone().unwrap();
    {
        let world = fx.world();
        assert_eq!(world.dbs["canterlot"], LIVE_OID);
        assert_eq!(world.allow_connections.get("canterlot"), Some(&false));
        assert_eq!(world.allow_connections.get(&restore), Some(&false));
    }
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("swap"), 1);
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_eq!(
        fx.world().dbs["canterlot"],
        rec.details.restore_oid.unwrap()
    );
    let failed = rec.details.failed_db.clone().unwrap();
    assert_eq!(fx.world().allow_connections.get("canterlot"), Some(&true));
    assert_eq!(fx.world().allow_connections.get(&failed), Some(&true));
    assert!(
        fx.world().row("canterlot", "jobs", baseline).is_some(),
        "restored queue must survive the resumed swap"
    );
    assert_managed_hold_present(&fx);
}

/// Прерывание после обмена имён, но до возврата подключений к восстановленной
/// живой базе: продолжение проверяет и открывает только доказанные стороны.
#[tokio::test]
async fn managed_rollback_resumes_after_swap_before_access_restored() {
    let (fx, _binding) = managed_fixture();
    let baseline = "01900000-0000-7000-8000-000000000191";
    fx.add_job(baseline, "echo baseline", "queued");
    fx.world().fail.insert("candidate");
    let crashed = fx
        .update_crashing(|w, cmd| {
            w.swapped
                && w.allow_connections.get("canterlot") == Some(&false)
                && stdin(cmd).contains("-- canterlot allow connections")
        })
        .await;
    assert!(
        crashed,
        "first run must stop after swapping before reopening either side"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_swap");
    let restore_oid = open.details.restore_oid.unwrap();
    let failed = open.details.failed_db.clone().unwrap();
    {
        let world = fx.world();
        assert_eq!(world.dbs["canterlot"], restore_oid);
        assert_eq!(world.dbs[&failed], LIVE_OID);
        assert_eq!(world.allow_connections.get("canterlot"), Some(&false));
        assert_eq!(
            world.allow_connections.get(&failed),
            Some(&false),
            "the saved source is still locked out until resumed safely"
        );
    }
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    assert_eq!(fx.count("swap"), 1, "resume must not swap a second time");
    assert_eq!(fx.world().hub.as_deref(), Some(OLD));
    assert_eq!(fx.world().allow_connections.get("canterlot"), Some(&true));
    assert_eq!(fx.world().allow_connections.get(&failed), Some(&true));
    assert!(fx.world().row("canterlot", "jobs", baseline).is_some());
    assert_managed_hold_present(&fx);
}

/// Отказ запрета подключений на восстановленной копии до обмена возвращает
/// доступ проверенным сторонам и не меняет базы.
#[tokio::test]
async fn managed_rollback_restores_access_after_lock_failure_before_swap() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000201",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    fx.world().fail.insert("lock_restore");
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_swap");
    assert_eq!(fx.count("swap"), 0);
    assert_eq!(fx.world().dbs["canterlot"], LIVE_OID);
    let restore = rec.details.restore_db.clone().unwrap();
    assert!(fx.world().dbs.contains_key(&restore));
    assert_eq!(fx.world().allow_connections.get("canterlot"), Some(&true));
    assert_eq!(fx.world().allow_connections.get(&restore), Some(&true));
    assert_eq!(fx.world().hub, None);
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());
}

/// Незнакомый OID под живым именем не открывается и не обменивается; копия и
/// исходные базы остаются для ручной сверки.
#[tokio::test]
async fn managed_rollback_does_not_touch_unrecognized_database_oids() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000211",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    let crashed = fx
        .update_crashing(|w, cmd| {
            let restore_locked = w.dbs.keys().any(|name| {
                name.starts_with("canterlot_restore_")
                    && w.allow_connections.get(name) == Some(&false)
            });
            w.allow_connections.get("canterlot") == Some(&false)
                && restore_locked
                && stdin(cmd).starts_with("begin;")
        })
        .await;
    assert!(crashed, "first run must stop after locking both sides");
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    let restore = open.details.restore_db.clone().unwrap();
    {
        let mut world = fx.world();
        world.dbs.insert("canterlot".into(), 99_999);
        world.allow_connections.insert("canterlot".into(), false);
    }
    let before = fx.events().len();
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_swap");
    assert_eq!(fx.count("swap"), 0);
    assert_eq!(fx.world().dbs["canterlot"], 99_999);
    assert_eq!(fx.world().allow_connections.get("canterlot"), Some(&false));
    assert!(fx.world().dbs.contains_key(&restore));
    assert!(
        !fx.events()[before..]
            .iter()
            .any(|event| event == "allow connections canterlot true"),
        "an unrecognized OID must not be opened: {:?}",
        &fx.events()[before..]
    );
    assert!(!rec.details.manual.is_empty());
}

/// Неполное доказательство границы очереди не разрешает запуск прежнего хаба на
/// восстановленной копии.
#[tokio::test]
async fn managed_rollback_refuses_to_start_with_missing_queue_proof() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000221",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    assert!(
        fx.update_crashing(|w, cmd| {
            w.swapped && has(cmd, &["up", "-d", "--force-recreate", "--no-deps", "hub"])
        })
        .await
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "rollback_start");
    let path = fx.layout.ops_dir().join(format!("{}.json", open.id.0));
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["details"]["managed_rollback"]["queue_boundary"] = serde_json::Value::Null;
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous refusal, got {err}");
    };
    assert_eq!(rec.phase, "rollback_start");
    assert_eq!(fx.count(&format!("up hub {OLD}")), 0);
    assert_eq!(fx.world().hub, None);
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());
}

fn add_stale_rolledback_record(fx: &Fixture) {
    let stale = "canterlot_failed_0190000000007000800000000000000c";
    let mut old = OpRecord::new(OpKind::Update, Some(v(NEW)));
    old.id = ops::OpId("01900000-0000-7000-8000-00000000000c".into());
    old.details = OpDetails {
        failed_db: Some(stale.into()),
        ..OpDetails::default()
    };
    old.result = Some(OpResult::RolledBack {
        reason: "test".into(),
    });
    fs::write(
        fx.layout.ops_dir().join(format!("{}.json", old.id)),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();
}

/// После фиксации сбой чтения доказательств обслуживания не останавливает уже
/// опубликованный хаб и не превращает завершение в ручную аварию.
#[tokio::test]
async fn managed_post_admit_evidence_read_failure_keeps_serving_hub() {
    let (fx, _binding) = managed_fixture();
    add_stale_rolledback_record(&fx);
    assert!(
        fx.update_crashing(|w, cmd| {
            w.hub.as_deref() == Some(NEW) && stdin(cmd).contains("from pg_database")
        })
        .await,
        "first run must stop in post after the new hub is admitted"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "post");
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
    fs::remove_file(
        fx.layout
            .hub_data()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    fx.world().fail.insert("maintenance");
    let stops = fx.count("stop hub");
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
    assert_eq!(fx.count("stop hub"), stops, "post must not stop the hub");
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

/// Неуправляемая установка после фиксации не зависит от чтения обслуживания:
/// временная ошибка чтения не останавливает новый хаб.
#[tokio::test]
async fn unmanaged_post_admit_maintenance_read_failure_finishes() {
    let fx = Fixture::new();
    add_stale_rolledback_record(&fx);
    assert!(
        fx.update_crashing(|w, cmd| {
            w.hub.as_deref() == Some(NEW) && stdin(cmd).contains("from pg_database")
        })
        .await,
        "first run must stop in post after the new hub is admitted"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "post");
    assert!(open.details.managed_rollback.is_none());
    fx.world().fail.insert("maintenance");
    let stops = fx.count("stop hub");
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
    assert_eq!(fx.count("stop hub"), stops, "post must not stop the hub");
}

/// Прерванный admit после публикации нового хаба остаётся движением вперёд:
/// последующий сбой чтения свидетельства не гасит работающий хаб.
#[tokio::test]
async fn interrupted_managed_admit_after_publication_keeps_serving_hub() {
    let (fx, _binding) = managed_fixture();
    assert!(
        fx.update_crashing(|w, cmd| {
            let public = format!("up hub {NEW} public");
            w.hub.as_deref() == Some(NEW)
                && w.events.iter().any(|event| event.starts_with(&public))
                && has(cmd, &["exec", "-T", "hub"])
                && has(cmd, &["probe"])
        })
        .await,
        "first run must stop in admit after publishing the new hub"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "admit");
    assert!(matches!(open.traffic, Traffic::Fenced));
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
    fs::remove_file(
        fx.layout
            .hub_data()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    fx.world().fail.insert("maintenance");
    let stops = fx.count("stop hub");
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert_eq!(fx.world().hub.as_deref(), Some(NEW));
    assert_eq!(
        fx.count("stop hub"),
        stops,
        "interrupted admit must not stop the serving hub"
    );
    assert!(!web::maintenance_flag(&fx.layout).exists());
}

/// Управляемый допуск до публикации остаётся закрытым: испорченное свидетельство
/// на не начатом admit не пропускает хаб в публичное движение.
#[tokio::test]
async fn managed_admission_before_publish_stays_fail_closed() {
    let (fx, _binding) = managed_fixture();
    assert!(
        fx.update_crashing(|_, cmd| has(cmd, &["exec", "-T", "caddy"]))
            .await,
        "first run must stop in admit before publishing traffic"
    );
    let open = ops::unfinished(&fx.layout.ops_dir()).unwrap().unwrap();
    assert_eq!(open.phase, "admit");
    let path = fx.layout.ops_dir().join(format!("{}.json", open.id.0));
    let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    doc["details"]["admit_started"] = serde_json::Value::Bool(false);
    fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
    fs::remove_file(
        fx.layout
            .hub_data()
            .join("maintenance-external-operation.json"),
    )
    .unwrap();
    let publics_before = fx.count(&format!("up hub {NEW} public"));
    let err = fx.update().await.unwrap_err();
    let CtlError::Ambiguous(rec) = err else {
        panic!("expected an ambiguous managed refusal, got {err}");
    };
    assert_eq!(rec.phase, "admit");
    assert_eq!(
        fx.count(&format!("up hub {NEW} public")),
        publics_before,
        "no public publication after failed managed admission evidence"
    );
    assert_eq!(fx.world().hub, None);
    assert!(web::maintenance_flag(&fx.layout).exists());
    assert_managed_hold_present(&fx);
    assert!(!rec.details.manual.is_empty());
}

fn lock_boundary_scripts(fx: &Fixture) -> Vec<String> {
    fx.runner
        .calls()
        .into_iter()
        .map(|call| stdin(&call))
        .filter(|sql| sql.contains("-- canterlot lock boundary"))
        .collect()
}

/// Запрет подключений к целевой базе выдаётся отдельным административным
/// подключением к postgres с проверкой OID, `\if :SHELL_ERROR` и последующей
/// сверкой фактического `datallowconn=false` из исходного сеанса.
#[tokio::test]
async fn managed_lock_seals_connections_through_admin_psql_not_current_database() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000231",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    let scripts = lock_boundary_scripts(&fx);
    assert!(!scripts.is_empty(), "managed rollback must lock both sides");
    for script in scripts {
        for line in script.lines() {
            let trimmed = line.trim_start();
            let lower = trimmed.to_ascii_lowercase();
            assert!(
                !lower.starts_with("alter database"),
                "current-database ALTER must not be emitted: {line}"
            );
            if lower.contains("alter database") {
                assert!(
                    trimmed.starts_with("\\!"),
                    "database access changes only in an administrative psql command: {line}"
                );
            }
        }
        assert!(
            script.contains("\\! psql -X -U postgres -d postgres -v ON_ERROR_STOP=1"),
            "{script}"
        );
        assert!(script.contains("</dev/null"), "{script}");
        assert!(script.contains("\\if :SHELL_ERROR"), "{script}");
        assert!(script.contains("datallowconn"), "{script}");
        assert!(script.contains("allow_connections false"), "{script}");
        if std::env::var_os("CANTERLOT_DUMP_LOCK_SQL").is_some() {
            eprintln!("CANTERLOT_LOCK_SQL_BEGIN\n{script}\nCANTERLOT_LOCK_SQL_END");
        }
    }
}

/// Неудачная административная команда или фактически оставшаяся открытой база
/// не дают считать границу запечатанной: обмен не выполняется, доступ
/// проверенным сторонам возвращается, удержание остаётся.
#[tokio::test]
async fn managed_rollback_refuses_swap_when_admin_seal_fails_or_stays_open() {
    for mode in ["admin", "admin_still_open"] {
        let (fx, _binding) = managed_fixture();
        fx.add_job(
            "01900000-0000-7000-8000-000000000241",
            "echo baseline",
            "queued",
        );
        fx.world().fail.insert("candidate");
        fx.world().fail.insert(mode);
        fx.world()
            .allow_connections
            .insert("canterlot".into(), true);
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{mode}: expected an ambiguous refusal, got {err}");
        };
        let event_prefix = match mode {
            "admin" => "lock admin failed ",
            "admin_still_open" => "lock admin still open ",
            _ => unreachable!(),
        };
        assert!(
            fx.events()
                .iter()
                .any(|event| event.starts_with(event_prefix)),
            "{mode}: expected simulated lock admin event, got {:?}",
            fx.events()
        );
        assert_eq!(rec.phase, "rollback_swap", "{mode}");
        assert_eq!(fx.count("swap"), 0, "{mode}");
        assert_eq!(fx.world().dbs["canterlot"], LIVE_OID, "{mode}");
        let restore = rec.details.restore_db.clone().unwrap();
        assert!(fx.world().dbs.contains_key(&restore), "{mode}");
        assert_eq!(
            fx.world().allow_connections.get("canterlot"),
            Some(&true),
            "{mode}"
        );
        assert_eq!(
            fx.world().allow_connections.get(&restore),
            Some(&true),
            "{mode}"
        );
        assert_eq!(fx.world().hub, None, "{mode}");
        assert_managed_hold_present(&fx);
        assert!(!rec.details.manual.is_empty(), "{mode}");
    }
}

fn later_binding(operation: &str, round: i64) -> serde_json::Value {
    managed_binding(operation, round, NEW, MANAGED_BUILD)
}

/// Терминальная история и новый текущий раунд сосуществуют: старые
/// reconciled-строки не считаются активным запретом, а внешняя запись с
/// последним исходом обновления или отката и текущим handoff_intent принимается.
#[tokio::test]
async fn managed_rollback_accepts_later_current_with_terminal_history() {
    for outcome in ["updated", "rolled_back"] {
        let fx = Fixture::new();
        let prior = later_binding("01900000-0000-7000-8000-0000000000f4", 2);
        let current = later_binding("01900000-0000-7000-8000-0000000000f5", 3);
        let mut doc = valid_external_document(&current);
        doc["last_reconciled"] = reconciled_record(&prior, outcome);
        write_external_document(&fx.layout, &doc);
        install_reconciled_row(&mut fx.world(), &prior, outcome, "unknown");
        install_hold_row(&mut fx.world(), &current);
        fx.world().fail.insert("candidate");
        let rec = finished(fx.update().await.unwrap());
        assert!(
            matches!(rec.result, Some(OpResult::RolledBack { .. })),
            "{outcome}: {rec:#?}"
        );
        let doc = fx.record_json(&rec.id);
        let proof = proof_of(&doc);
        assert_eq!(
            proof["maintenance_operation_id"].as_str(),
            Some("01900000-0000-7000-8000-0000000000f5"),
            "{outcome}"
        );
        assert_eq!(proof["maintenance_round"].as_i64(), Some(3), "{outcome}");
        assert_eq!(
            fx.world()
                .row(
                    "canterlot",
                    "maintenance_fences",
                    &format!("{INSTALLATION}:3")
                )
                .and_then(|row| row.get("state"))
                .map(String::as_str),
            Some("held"),
            "{outcome}"
        );
        assert_eq!(
            fx.world()
                .row(
                    "canterlot",
                    "maintenance_fences",
                    &format!("{INSTALLATION}:2")
                )
                .and_then(|row| row.get("state"))
                .map(String::as_str),
            Some("reconciled"),
            "{outcome}"
        );
    }
}

/// Смешанная история: последняя отменённая привязка и последний терминальный
/// исход сохраняются вместе с текущим раундом, если их раунды строго старше.
#[tokio::test]
async fn managed_rollback_accepts_mixed_aborted_and_terminal_history() {
    let fx = Fixture::new();
    let aborted = later_binding("01900000-0000-7000-8000-0000000000f6", 1);
    let reconciled = later_binding("01900000-0000-7000-8000-0000000000f7", 2);
    let current = later_binding("01900000-0000-7000-8000-0000000000f8", 3);
    let mut doc = valid_external_document(&current);
    doc["last_aborted"] = aborted.clone();
    doc["last_reconciled"] = reconciled_record(&reconciled, "rolled_back");
    write_external_document(&fx.layout, &doc);
    install_reconciled_row(&mut fx.world(), &reconciled, "rolled_back", "unknown");
    install_hold_row(&mut fx.world(), &current);
    fx.world().fail.insert("candidate");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    let doc = fx.record_json(&rec.id);
    let proof = proof_of(&doc);
    assert_eq!(proof["maintenance_round"].as_i64(), Some(3));
}

/// Терминальная история без активной операции не становится управляемым путём
/// и не мешает прежнему одиночному обновлению.
#[tokio::test]
async fn terminal_history_without_active_hold_stays_legacy() {
    let fx = Fixture::new();
    let prior = later_binding("01900000-0000-7000-8000-0000000000f4", 2);
    let mut doc = valid_external_document(&prior);
    doc["current"] = serde_json::Value::Null;
    doc["last_reconciled"] = reconciled_record(&prior, "updated");
    write_external_document(&fx.layout, &doc);
    install_reconciled_row(&mut fx.world(), &prior, "updated", "unknown");
    let rec = finished(fx.update().await.unwrap());
    assert_eq!(rec.result, Some(OpResult::Done), "{rec:#?}");
    assert!(rec.details.managed_rollback.is_none());
}

/// Устаревший терминальный файл при живом удерживаемом запрете без текущей
/// операции (включая held/none) закрывает путь, а не откатывается к старому.
#[tokio::test]
async fn terminal_record_with_held_database_but_no_current_fails_closed() {
    for (handoff, with_terminal) in [("unknown", true), ("none", true), ("none", false)] {
        let fx = Fixture::new();
        let binding = managed_binding(MANAGED_OPERATION, 1, NEW, MANAGED_BUILD);
        if with_terminal {
            let mut doc = valid_external_document(&binding);
            doc["current"] = serde_json::Value::Null;
            doc["last_reconciled"] = reconciled_record(&binding, "rolled_back");
            write_external_document(&fx.layout, &doc);
        }
        install_hold_row(&mut fx.world(), &binding);
        if handoff != "unknown" {
            fx.world().update_row(
                "canterlot",
                "maintenance_fences",
                &format!("{INSTALLATION}:1"),
                &[("handoff", handoff)],
            );
        }
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{handoff}/{with_terminal}: expected ambiguity, got {err}");
        };
        assert_eq!(rec.phase, "prepare", "{handoff}/{with_terminal}");
        assert_eq!(fx.count("stop hub"), 0, "{handoff}/{with_terminal}");
        assert_eq!(fx.count("pg_dump"), 0, "{handoff}/{with_terminal}");
        assert_eq!(fx.count("swap"), 0, "{handoff}/{with_terminal}");
        assert_eq!(
            fx.world().hub.as_deref(),
            Some(OLD),
            "{handoff}/{with_terminal}"
        );
        assert_managed_hold(&fx, 1, handoff);
        assert!(!rec.details.manual.is_empty(), "{handoff}/{with_terminal}");
    }
}

/// Малейшее расхождение в терминальной истории — исход, квитанция, попытка,
/// свидетельство отката, установка, лишние поля или порядок раундов — отказ.
#[tokio::test]
async fn managed_terminal_history_validation_rejects_malformed_or_contradictory() {
    let cases = [
        "bad_outcome",
        "updated_with_rollback",
        "rolled_back_without_rollback",
        "bad_receipt",
        "bad_receipt_notes",
        "nil_attempt",
        "issued_too_large",
        "rollback_phase",
        "rollback_result",
        "rollback_target_mismatch",
        "rollback_oid_zero",
        "rollback_id_nil",
        "round_not_newer",
        "aborted_round_not_newer",
        "installation_mismatch",
        "unknown_field",
    ];
    for case in cases {
        let fx = Fixture::new();
        let prior = later_binding("01900000-0000-7000-8000-0000000000f4", 2);
        let current = later_binding("01900000-0000-7000-8000-0000000000f5", 3);
        let mut doc = valid_external_document(&current);
        doc["last_reconciled"] = reconciled_record(&prior, "rolled_back");
        let mut reconciled = doc["last_reconciled"].take();
        {
            let terminal = reconciled.as_object_mut().unwrap();
            match case {
                "bad_outcome" => {
                    terminal["outcome"] = serde_json::Value::String("cancelled".into());
                }
                "updated_with_rollback" => {
                    terminal["outcome"] = serde_json::Value::String("updated".into());
                }
                "rolled_back_without_rollback" => {
                    terminal["rollback"] = serde_json::Value::Null;
                }
                "bad_receipt" => {
                    terminal["receipt"]["attempt_id"] =
                        serde_json::Value::String(MANAGED_ATTEMPT.into());
                }
                "bad_receipt_notes" => {
                    terminal["receipt"]["identity"]["notes"] =
                        serde_json::Value::String(format!("pre-0123456789ab-{MANAGED_ATTEMPT}"));
                }
                "nil_attempt" => {
                    terminal["attempt_id"] =
                        serde_json::Value::String("00000000-0000-0000-0000-000000000000".into());
                }
                "issued_too_large" => {
                    terminal["issued_unix"] = serde_json::Value::from(10_000_000_000i64);
                }
                "rollback_phase" => {
                    terminal["rollback"]["record_phase"] =
                        serde_json::Value::String("admit".into());
                }
                "rollback_result" => {
                    terminal["rollback"]["record_result"] =
                        serde_json::Value::String("Done".into());
                }
                "rollback_target_mismatch" => {
                    terminal["rollback"]["record_target"] = serde_json::Value::String(OLD.into());
                }
                "rollback_oid_zero" => {
                    terminal["rollback"]["database_oid"] = serde_json::Value::from(0);
                }
                "rollback_id_nil" => {
                    terminal["rollback"]["record_id"] =
                        serde_json::Value::String("00000000-0000-0000-0000-000000000000".into());
                }
                "round_not_newer" => {
                    terminal["binding"]["round"] = serde_json::Value::from(3);
                }
                "aborted_round_not_newer" => {
                    doc["last_aborted"] = current.clone();
                }
                "installation_mismatch" => {
                    terminal["binding"]["installation_id"] =
                        serde_json::Value::String("00000000-0000-7000-8000-000000000099".into());
                }
                "unknown_field" => {
                    terminal.insert("extra".into(), serde_json::Value::from(true));
                }
                _ => panic!("{case}: unknown terminal validation mutation"),
            }
        }
        doc["last_reconciled"] = reconciled;
        write_external_document(&fx.layout, &doc);
        install_hold_row(&mut fx.world(), &current);
        let err = fx.update().await.unwrap_err();
        let CtlError::Ambiguous(rec) = err else {
            panic!("{case}: expected ambiguity, got {err}");
        };
        assert_eq!(rec.phase, "prepare", "{case}");
        assert_eq!(fx.count("stop hub"), 0, "{case}");
        assert_eq!(fx.count("pg_dump"), 0, "{case}");
        assert_eq!(fx.count("swap"), 0, "{case}");
        assert_eq!(fx.world().hub.as_deref(), Some(OLD), "{case}");
        assert_managed_hold(&fx, 3, "unknown");
        assert!(!rec.details.manual.is_empty(), "{case}");
    }
}

/// Оба запроса активного запрета исключают reconciled-строки, но сохраняют
/// held-строки независимо от handoff.
#[tokio::test]
async fn management_hold_queries_exclude_reconciled_rows_in_both_predicates() {
    let (fx, _binding) = managed_fixture();
    fx.add_job(
        "01900000-0000-7000-8000-000000000251",
        "echo baseline",
        "queued",
    );
    fx.world().fail.insert("candidate");
    let rec = finished(fx.update().await.unwrap());
    assert!(
        matches!(rec.result, Some(OpResult::RolledBack { .. })),
        "{rec:#?}"
    );
    let sql = fx
        .runner
        .calls()
        .into_iter()
        .map(|call| stdin(&call))
        .find(|sql| sql.contains("-- canterlot maintenance hold"))
        .expect("maintenance hold query");
    assert_eq!(
        sql.matches("state <> 'reconciled'").count(),
        2,
        "both fence and member predicate must exclude reconciled rows: {sql}"
    );
    assert_eq!(
        sql.matches("(state = 'held' or (state <> 'reconciled' and handoff = 'unknown'))")
            .count(),
        2,
        "{sql}"
    );
}
