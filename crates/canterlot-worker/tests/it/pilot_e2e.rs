#![forbid(unsafe_code)]

#[path = "support/pilot.rs"]
mod pilot;
#[path = "support/process_guard.rs"]
mod process_guard;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    time::Duration,
};

use base64::Engine as _;
use canterlot_hub::{
    config::{ActivityConfig, LimitsConfig},
    events::is_client_visible,
    secrets,
    testkit::Method,
};
use canterlot_worker::config::SecretConfig;
use pilot::*;
use serde_json::{Value, json};
use sha2::Digest as _;
use std::sync::{Mutex, OnceLock};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

// ---------------------------------------------------------------- сценарии

#[tokio::test]
async fn pilot_flow_over_http_and_wss() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;

    let machines = p.get("/api/v1/machines").await;
    let list = machines.as_array().unwrap();
    assert_eq!(list.len(), 1);
    let machine = &list[0];
    assert_eq!(machine["id"], p.machine.to_string());
    assert_eq!(machine["availability"], "available");
    assert_eq!(machine["limits_ok"], true);
    assert!(machine["os"].as_str().is_some_and(|os| !os.is_empty()));
    assert_eq!(machine["allowed_roots"], json!([p.work.to_str().unwrap()]));
    let harnesses: BTreeMap<String, String> = machine["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["id"].as_str().unwrap().to_owned(),
                h["provider"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(harnesses["synthetic"], "claude");
    assert_eq!(harnesses["synthetic-codex"], "codex");
    // Профили инструкций воркера убраны планом 2c задачей 3: пресеты хранит хаб,
    // поле `profiles` зарезервировано в proto и отсутствует в представлении.
    assert!(machine.get("profiles").is_none());

    let mut ws = p.ws().await;
    ws.subscribe("list", "conversations").await;
    let id = p.create("synthetic", false).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;
    assert_eq!(
        p.get(&format!("/api/v1/machines/{}/workdirs/recent", p.machine))
            .await["workdirs"],
        json!([p.work.to_str().unwrap()])
    );
    ws.wait_event(
        "conversation_created over WSS",
        "conversations",
        "conversation_created",
        |c| c["id"] == id.to_string(),
    )
    .await;

    let bytes: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let attachment = p.upload(id, "notes.txt", &bytes).await;
    // Обрыв WSS до хода: пропущенное приходит после переподключения с курсора.
    ws.disconnect().await;

    let text = script(json!([
        {"delta": "Начинаю. "},
        {"delay_ms": 700},
        {"model": "synthetic-small"},
        {"delta": "Малой моделью. "},
        {"subagent": {"name": "Explore", "model": "synthetic-small", "task": "Найти файл", "steps": [
            {"delta": "Ищу файл"},
            {"usage": {"input": 30, "output": 7}}
        ]}},
        {"read_attachment": 0},
        {"usage": {"model": "synthetic-large", "agent": "main", "input": 120, "output": 40, "cache_read": 10, "cache_write": 5}},
        {"usage": {"model": "synthetic-small", "agent": "main", "input": 60, "output": 20}}
    ]));
    let submitted = p.submit(id, &text, &[attachment]).await;
    let input = uuid(&submitted["input_id"]);
    let command = uuid(&submitted["command_id"]);
    p.accepted(input).await;
    until("run finished", async || {
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from runs where input_command_id=$1 and finished_at is not null)",
        )
        .bind(command)
        .fetch_one(&pool)
        .await
        .unwrap()
    })
    .await;
    ws.reconnect().await;

    ws.wait_event("run_finished over WSS", &chat, "run_finished", |r| {
        r["input_command_id"] == command.to_string()
    })
    .await;
    let started = ws.payloads(&chat, "block_started");
    let block = |agent: &str, model: &str, kind: &str| {
        started
            .iter()
            .find(|b| b["agent"] == agent && b["model"] == model && b["kind"] == kind)
            .unwrap_or_else(|| panic!("no {kind} block of {agent}/{model} over WSS"))
            .clone()
    };
    assert_eq!(
        block("main", "synthetic-large", "text")["parent_block_id"],
        Value::Null
    );
    let call = block("main", "synthetic-small", "tool_call");
    assert_eq!(call["tool_name"], "Agent");
    assert_eq!(call["summary"], "Найти файл");
    let child = block("Explore", "synthetic-small", "text");
    assert_eq!(child["parent_block_id"], call["block_id"]);
    assert!(
        started
            .iter()
            .all(|b| b["input_command_id"] == command.to_string())
    );
    // Области доставляются отдельно: простой в чате ещё не значит простой в списке.
    until("activity back to idle", async || {
        [chat.as_str(), "conversations"].iter().all(|scope| {
            states(&ws.payloads(scope, "derived_changed"), id).last() == Some(&"idle".to_owned())
        })
    })
    .await;
    for scope in [chat.as_str(), "conversations"] {
        let seen = states(&ws.payloads(scope, "derived_changed"), id);
        let working = seen
            .iter()
            .rposition(|s| s == "working")
            .unwrap_or_else(|| panic!("{scope}: no working state: {seen:?}"));
        assert!(
            seen[working..].iter().any(|s| s == "idle"),
            "{scope}: working never turned idle: {seen:?}"
        );
    }
    let generating = ws.payloads(&chat, "derived_changed").into_iter().any(|d| {
        d["activity"]["state"] == "working" && d["activity"]["evidence"]["phase"] == "generating"
    });
    assert!(generating, "working evidence carries the generating phase");
    ws.wait_event(
        "attachment ready on the machine",
        &chat,
        "attachment_state_changed",
        |a| a["attachment_id"] == attachment.to_string() && a["machine_state"] == "ready",
    )
    .await;
    let upload_states: Vec<_> = ws
        .payloads(&chat, "attachment_state_changed")
        .into_iter()
        .filter(|a| a["attachment_id"] == attachment.to_string() && a.get("state").is_some())
        .map(|a| a["state"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(upload_states.last().map(String::as_str), Some("ready"));

    let run = p
        .get(&format!("/api/v1/conversations/{id}/runs/{command}"))
        .await;
    assert_eq!(run["run_id"], command.to_string());
    assert_eq!(run["input_id"], input.to_string());
    let usage: BTreeSet<(String, String, i64, i64, i64, i64)> = run["usage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| {
            (
                u["model"].as_str().unwrap().to_owned(),
                u["agent"].as_str().unwrap().to_owned(),
                u["input_tokens"].as_i64().unwrap(),
                u["output_tokens"].as_i64().unwrap(),
                u["cache_read_tokens"].as_i64().unwrap(),
                u["cache_write_tokens"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        usage,
        BTreeSet::from([
            ("synthetic-large".into(), "main".into(), 120, 40, 10, 5),
            ("synthetic-small".into(), "main".into(), 60, 20, 0, 0),
            ("synthetic-small".into(), "Explore".into(), 30, 7, 0, 0),
        ])
    );
    let agents: BTreeSet<_> = run["parts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| part["agent"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(agents, BTreeSet::from(["main".into(), "Explore".into()]));
    assert!(run["duration_ms"].as_i64().is_some());

    let tree = p
        .get(&format!("/api/v1/conversations/{id}/delegation"))
        .await;
    let tree = tree.as_array().unwrap();
    assert_eq!(tree.len(), 1);
    assert_eq!(tree[0]["block_id"], call["block_id"]);
    assert_eq!(tree[0]["task"], "Найти файл");
    assert_eq!(tree[0]["state"], "done");
    assert_eq!(
        tree[0]["subagent"],
        json!({"name":"Explore","model":"synthetic-small"})
    );

    let checksum = format!("sha256:{}", sha_hex(&bytes));
    let answer = p.answer(id, command).await;
    assert!(
        answer
            .iter()
            .any(|b| b["agent"] == "main" && b["content"].as_str().unwrap().contains(&checksum)),
        "the agent echoed the checksum of the uploaded file"
    );
    let history = p.history(id).await;
    let input_item = history
        .iter()
        .find(|i| i["kind"] == "input" && i["id"] == input.to_string())
        .expect("input in the feed");
    assert_eq!(
        input_item["attachments"][0]["attachment_id"],
        attachment.to_string()
    );
    assert_eq!(
        input_item["attachments"][0]["sha256"],
        sha_hex(&bytes).as_str()
    );
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let published = p
        .config
        .data_dir
        .join("executions")
        .join(execution.to_string())
        .join("attachments")
        .join(canterlot_worker::attachments::safe_file_name(
            attachment,
            "notes.txt",
        ));
    assert_eq!(fs::read(&published).unwrap(), bytes);
    assert!(!published.starts_with(&p.work));

    // Снимок и хвост, как у PWA: граница снимка, затем подписка строго после неё.
    let snapshot = p.get(&format!("/api/v1/conversations/{id}/snapshot")).await;
    assert_eq!(snapshot["scope"], chat.as_str());
    let boundary = seq(&snapshot["cursor"]);
    let items = snapshot["data"]["history"]["items"].as_array().unwrap();
    assert!(items.iter().any(|i| i["id"] == input.to_string()));
    assert!(items.iter().any(|i| i["id"] == child["block_id"]));
    let list = p.get("/api/v1/snapshot/conversations").await;
    assert_eq!(list["scope"], "conversations");
    let item = list["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == id.to_string())
        .expect("conversation in the list snapshot")
        .clone();
    assert_eq!(item["machine"], json!({"id": p.machine, "name": "pilot"}));
    assert_eq!(item["activity"]["state"], "idle");
    ws.subscribe_after("chat_tail", &chat, boundary).await;
    assert!(p.detail(id).await["unread_count"].as_i64().unwrap() > 0);
    let read = p
        .api
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/read"),
            None,
            Some(json!({"seq": boundary.to_string()})),
        )
        .await;
    assert_eq!(read.status, 204);
    ws.wait_event(
        "unread cleared in the list",
        "conversations",
        "derived_changed",
        |d| d["conversation_id"] == id.to_string() && d["unread_count"] == 0,
    )
    .await;
    until("unread cleared in the tail", async || {
        ws.frames().iter().any(|f| {
            f["id"] == "chat_tail"
                && f["event"]["kind"] == "derived_changed"
                && f["event"]["payload"]["unread_count"] == 0
        })
    })
    .await;
    assert_eq!(p.detail(id).await["unread_count"], 0);

    check_streams(&pool, p.owner, &ws).await;
    assert_eq!(ws.connections, 2);
}

#[tokio::test]
async fn crunch_five_hour_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let mut ws = p.ws().await;
    ws.subscribe("list", "conversations").await;
    let id = p.create("synthetic", true).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;
    let detail = p.detail(id).await;
    let resume_text = LimitsConfig::default().default_resume_text;
    assert_eq!(detail["crunch"]["enabled"], true);
    assert_eq!(detail["crunch"]["resume_text"], resume_text.as_str());
    let cli = p.cli(id).await.expect("CLI of the live execution");

    let submitted = p
        .submit(
            id,
            &script(json!([
                {"delta": "Работаю"},
                {"limit_reached": {"window": "five_hour", "resets_in_ms": 2000}}
            ])),
            &[],
        )
        .await;
    let input = uuid(&submitted["input_id"]);
    p.accepted(input).await;
    ws.wait_event("crunch_held over WSS", &chat, "crunch_held", |h| {
        h["reason"] == "quota_exhausted" && h["window"] == "five_hour" && h["provider"] == "claude"
    })
    .await;
    // Момент пробуждения читается сразу: каждая попытка планировщика переносит `run_at`
    // дальше по отсрочке повтора, и позднее чтение застало бы уже перенесённое будущее
    // вместо исходного сброса. Заявка до сброса не трогается: планировщик берёт только
    // задания с `run_at <= now`.
    let (job, wake_run_at): (Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "select id,run_at from scheduled_jobs where conversation_id=$1 and kind='wake' and state='pending'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    ws.wait_event("limit_reached over WSS", &chat, "limit_reached", |_| true)
        .await;
    let held = p.detail(id).await;
    assert_eq!(held["crunch"]["resume_pending"], true);
    let hold = held["holds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["reason"] == "quota_exhausted")
        .expect("quota hold in the detail")
        .clone();
    assert_eq!(hold["provider"], "claude");
    assert_eq!(hold["window"], "five_hour");
    until("activity quota_paused", async || {
        p.detail(id).await["activity"]["state"] == "quota_paused"
    })
    .await;

    // Сброс по часам прошёл, но без свежего показания пробуждение не подтверждено.
    until("wake retried with a poll", async || {
        let attempts: i32 = sqlx::query_scalar("select attempts from scheduled_jobs where id=$1")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
        let polled: bool =
            sqlx::query_scalar("select exists(select 1 from limit_polls where provider='claude')")
                .fetch_one(&pool)
                .await
                .unwrap();
        attempts >= 1 && polled
    })
    .await;
    assert!(chrono::Utc::now() > wake_run_at);
    assert!(ws.payloads(&chat, "crunch_woken").is_empty());
    assert!(p.wake_inputs(id).await.is_empty());
    assert!(
        p.detail(id).await["holds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["reason"] == "quota_exhausted")
    );

    p.limits_file(
        "claude",
        json!({"five_hour": {"used_permille": 120, "resets_at_ms": now_ms() + 5 * 3_600_000}}),
    );
    ws.wait_event(
        "crunch_woken with the resume input",
        &chat,
        "crunch_woken",
        |w| w["input_id"].is_string() && w["skipped"].is_null(),
    )
    .await;
    let polled: i64 = sqlx::query_scalar(
        "select count(*) from limit_snapshots where provider='claude' and window_kind='five_hour' and source='poll' and used_permille=120",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(polled >= 1);
    let wakes = p.wake_inputs(id).await;
    assert_eq!(wakes.len(), 1);
    let (resume, resume_command, wake_key) = wakes[0].clone();
    assert_eq!(wake_key, format!("wake:{job}"));
    p.accepted(resume).await;
    p.answered(id, resume_command, &resume_text).await;
    let after = p.detail(id).await;
    assert_eq!(after["crunch"]["resume_pending"], false);
    assert!(
        !after["holds"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["reason"] == "quota_exhausted")
    );
    until("activity idle after the resume", async || {
        p.detail(id).await["activity"]["state"] == "idle"
    })
    .await;
    sleep(ms(500)).await;
    assert_eq!(p.wake_inputs(id).await.len(), 1);
    // Лимит и пробуждение не трогают процесс: тот же CLI ответил на текст продолжения.
    assert_eq!(p.cli(id).await, Some(cli));
    let executions: i64 =
        sqlx::query_scalar("select count(*) from executions where conversation_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(executions, 1);
    check_streams(&pool, p.owner, &ws).await;
}

#[tokio::test]
async fn weekly_reserve_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let mut ws = p.ws().await;
    ws.subscribe("list", "conversations").await;
    let a = p.create("synthetic", true).await;
    let b = p.create("synthetic", true).await;
    let c = p.create("synthetic-codex", false).await;
    let scope = |id: Uuid| format!("conversation:{id}");
    for (name, id) in [("a", a), ("b", b), ("c", c)] {
        ws.subscribe(name, &scope(id)).await;
    }
    let holds = async |id: Uuid| -> Vec<String> {
        p.detail(id).await["holds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["reason"].as_str().unwrap().to_owned())
            .collect()
    };

    let a_cli = p.cli(a).await.expect("CLI of A");
    // Недельное показание 96 % посреди хода A; ход доходит до конца, затем лимит пяти часов.
    let first = p
        .submit(
            a,
            &script(json!([
                {"delta": "a1 "},
                {"limit_observed": {"window": "weekly", "used_permille": 960, "resets_in_ms": 3_600_000}},
                {"delay_ms": 700},
                {"delta": "a2"},
                {"limit_reached": {"window": "five_hour", "resets_in_ms": 1000}}
            ])),
            &[],
        )
        .await;
    let first_input = uuid(&first["input_id"]);
    let first_command = uuid(&first["command_id"]);
    until("weekly reserve active for claude only", async || {
        let limits = p.get("/api/v1/limits").await;
        limits
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["provider"] == "claude" && l["weekly_reserve_active"] == true)
    })
    .await;
    assert!(
        !p.get("/api/v1/limits")
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["provider"] == "codex" && l["weekly_reserve_active"] == true)
    );
    for id in [a, b] {
        ws.wait_event("weekly hold over WSS", &scope(id), "crunch_held", |h| {
            h["reason"] == "weekly_reserve" && h["provider"] == "claude"
        })
        .await;
    }
    ws.wait_event(
        "limits_changed in the list",
        "conversations",
        "limits_changed",
        |l| {
            l["provider"] == "claude"
                && l["window"] == "weekly"
                && l["weekly_reserve_active"] == true
        },
    )
    .await;
    p.accepted(first_input).await;
    p.answered(a, first_command, "a1 a2").await;
    ws.wait_event("A's turn completed", &scope(a), "run_finished", |r| {
        r["input_command_id"] == first_command.to_string()
    })
    .await;
    ws.wait_event(
        "A cut by the five-hour limit",
        &scope(a),
        "crunch_held",
        |h| h["reason"] == "quota_exhausted" && h["resume_pending"] == true,
    )
    .await;
    assert!(holds(a).await.contains(&"weekly_reserve".to_owned()));
    assert!(holds(b).await.contains(&"weekly_reserve".to_owned()));
    assert!(holds(c).await.is_empty());
    assert!(ws.payloads(&scope(c), "crunch_held").is_empty());
    ws.wait_event(
        "weekly hold of B in the list item",
        "conversations",
        "derived_changed",
        |d| {
            d["conversation_id"] == b.to_string()
                && d["queue"]["hold_reasons"]
                    .as_array()
                    .is_some_and(|h| h.iter().any(|h| h["reason"] == "weekly_reserve"))
        },
    )
    .await;

    let codex = p.submit(c, "codex работает", &[]).await;
    p.answered(c, uuid(&codex["command_id"]), "codex работает")
        .await;

    let waiting = p.submit(b, "ждёт резерва", &[]).await;
    let waiting_input = uuid(&waiting["input_id"]);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(p.input_state(waiting_input).await, "queued");
    let b_detail = p.detail(b).await;
    assert_eq!(b_detail["activity"]["state"], "quota_paused");
    assert_eq!(b_detail["activity"]["evidence"]["reason"], "weekly_reserve");

    let reserve_path = format!("/api/v1/conversations/{b}/spend-reserve");
    let legacy = p.call(Method::POST, &reserve_path, None).await;
    assert_eq!(legacy.status, 400, "old bodyless client is rejected");
    let view = p.get(&reserve_path).await;
    assert_eq!(view["state"], "ready");
    let proof = view["proof"].clone();
    let spent = p.post(&reserve_path, Some(proof), 200).await;
    assert_eq!(spent, json!("continued"));
    p.answered(b, uuid(&waiting["command_id"]), "ждёт резерва")
        .await;
    let after = p.get(&reserve_path).await;
    assert_eq!(after["state"], "not_held");
    assert!(after["proof"].is_null());
    assert!(p.detail(b).await["crunch"]["reserve_override_until"].is_string());
    let a_holds = holds(a).await;
    assert!(
        a_holds.contains(&"weekly_reserve".to_owned()),
        "{a_holds:?}"
    );
    assert!(p.wake_inputs(a).await.is_empty());

    // Новая неделя по показанию провайдера: резерв снят, A будится текстом продолжения.
    p.limits_file(
        "claude",
        json!({
            "five_hour": {"used_permille": 50, "resets_at_ms": now_ms() + 5 * 3_600_000},
            "weekly": {"used_permille": 100, "resets_at_ms": now_ms() + 7 * 24 * 3_600_000}
        }),
    );
    until("one resume input for A", async || {
        p.wake_inputs(a).await.len() == 1
    })
    .await;
    let (resume, resume_command, _) = p.wake_inputs(a).await[0].clone();
    p.accepted(resume).await;
    let resume_text = LimitsConfig::default().default_resume_text;
    p.answered(a, resume_command, &resume_text).await;
    until("reserve left", async || {
        p.get("/api/v1/limits")
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["provider"] == "claude" && l["weekly_reserve_active"] == false)
    })
    .await;
    assert!(holds(a).await.is_empty());
    assert!(holds(b).await.is_empty());
    let a_detail = p.detail(a).await;
    assert_eq!(a_detail["crunch"]["resume_pending"], false);
    let b_detail = p.detail(b).await;
    assert!(b_detail["crunch"]["reserve_override_until"].is_null());
    ws.wait_event(
        "override cleared over WSS",
        &scope(b),
        "crunch_changed",
        |c| c["reserve_override_until"].is_null(),
    )
    .await;
    sleep(ms(600)).await;
    assert_eq!(p.wake_inputs(a).await.len(), 1);
    assert!(p.wake_inputs(b).await.is_empty());
    assert!(p.wake_inputs(c).await.is_empty());
    assert_eq!(
        p.cli(a).await,
        Some(a_cli),
        "A was continued by its own CLI"
    );
    check_streams(&pool, p.owner, &ws).await;
}

#[tokio::test]
async fn machine_metrics_and_stalled_activity_over_wss() {
    let pool = canterlot_hub::testkit::db().await;
    let interval = ms(500);
    let p = Pilot::new(
        &pool,
        PilotOptions {
            activity: ActivityConfig {
                tick: ms(100),
                debounce: ms(50),
                ..Default::default()
            },
            metrics_interval: interval,
            ..Default::default()
        },
    )
    .await;
    let mut ws = p.ws().await;
    ws.subscribe("machines", "machines").await;
    ws.subscribe("list", "conversations").await;

    let head: Option<i64> = sqlx::query_scalar("select max(scope_seq) from events where scope=$1")
        .bind(internal_scope(p.owner, "machines"))
        .fetch_one(&pool)
        .await
        .unwrap();
    until("machines catch-up", async || {
        ws.cursor("machines") >= head.unwrap_or(0)
    })
    .await;
    let seen = ws.payloads("machines", "machine_metrics").len();
    // Точность такта проверена в session.rs на управляемом времени; здесь только сквозная доставка.
    until("four machine_metrics over WSS", async || {
        ws.payloads("machines", "machine_metrics").len() >= seen + 4
    })
    .await;
    let times: Vec<u64> = ws.payloads("machines", "machine_metrics")[seen..]
        .iter()
        .map(|m| m["machine_time_ms"].as_u64().unwrap())
        .collect();
    assert!(
        times.windows(2).all(|pair| pair[0] < pair[1]),
        "machine_time_ms must grow: {times:?}"
    );
    let sample = ws.payloads("machines", "machine_metrics").pop().unwrap();
    assert_eq!(sample["machine_id"], p.machine.to_string());
    assert!(sample["cpu_cores"].as_u64().unwrap() > 0);
    assert!(sample["mem_total_bytes"].as_u64().unwrap() > 0);
    assert!(!sample["disks"].as_array().unwrap().is_empty());
    let machine = p.get(&format!("/api/v1/machines/{}", p.machine)).await;
    assert!(machine["metrics"].is_object());
    assert!(
        !machine["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w == "metrics_stale")
    );

    let id = p.create("synthetic", false).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;
    let submitted = p
        .submit(
            id,
            &script(json!([{"delta": "думаю"}, {"hang": true}])),
            &[],
        )
        .await;
    let input = uuid(&submitted["input_id"]);
    let command = uuid(&submitted["command_id"]);
    p.accepted(input).await;
    let cli = p.cli(id).await.expect("CLI of the live execution");
    let queue = async || -> (Value, Value, String) {
        sqlx::query_as::<_, (sqlx::types::Json<Value>, sqlx::types::Json<Value>, String)>(
            "select pause_reasons,hold_reasons,run_slot from queue_state where conversation_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .map(|(p, h, s)| (p.0, h.0, s))
        .unwrap()
    };
    until("execution is generating with its first block", async || {
        let phase: Option<String> = sqlx::query_scalar(
            "select phase from executions where conversation_id=$1 order by generation desc limit 1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        let blocks: i64 = sqlx::query_scalar("select count(*) from blocks where conversation_id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        phase.as_deref() == Some("generating") && blocks > 0
    })
    .await;
    // Молчание создаём сдвигом отметок, а не ожиданием: под нагрузкой реальный порог обгонял запуск CLI.
    // Хвост записей журнала ещё может обновить отметку, поэтому сдвиг повторяется до вердикта.
    until("silence is projected as stalled", async || {
        sqlx::query("update executions set phase_at=clock_timestamp()-interval '31 minutes',last_event_at=clock_timestamp()-interval '31 minutes' where conversation_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        // Потоковые блоки тоже свидетельство прогресса: сдвигаем их отметки вместе с ходом.
        sqlx::query("update blocks set updated_at=clock_timestamp()-interval '31 minutes' where conversation_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        // Часы молчания идут от начала хода: сдвигаем и его, иначе слот выглядит только что занятым.
        sqlx::query("update queue_state set run_slot_since=clock_timestamp()-interval '31 minutes' where conversation_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let state: String = sqlx::query_scalar(
            "select activity_state from conversation_derived where conversation_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        state == "stalled"
    })
    .await;
    let before = queue().await;
    for scope in [chat.as_str(), "conversations"] {
        ws.wait_event("stalled over WSS", scope, "derived_changed", |d| {
            d["conversation_id"] == id.to_string() && d["activity"]["state"] == "stalled"
        })
        .await;
    }
    let stalled = ws
        .payloads(&chat, "derived_changed")
        .into_iter()
        .find(|d| d["activity"]["state"] == "stalled")
        .unwrap();
    assert_eq!(stalled["activity"]["evidence"]["phase"], "generating");
    assert_eq!(stalled["activity"]["evidence"]["link"], "available");
    // `stalled` - только подозрение: исполнение, ввод и очередь не тронуты.
    sleep(Duration::from_secs(1)).await;
    assert_eq!(p.detail(id).await["execution"]["state"], "running");
    assert_eq!(p.input_state(input).await, "accepted");
    assert_eq!(queue().await, before);
    let interrupts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind in ('interrupt','stop_execution','withdraw_input')",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(interrupts, 0);
    assert_eq!(p.cli(id).await, Some(cli), "the stalled CLI keeps running");

    let stop = p
        .post(&format!("/api/v1/conversations/{id}/interrupt"), None, 200)
        .await;
    assert!(stop["requested"]["interrupt_command_id"].is_string());
    let interrupts: i64 = sqlx::query_scalar(
        "select count(*) from commands where conversation_id=$1 and kind='interrupt'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(interrupts, 1);
    ws.wait_event(
        "interrupt progress over WSS",
        &chat,
        "interrupt_state_changed",
        |_| true,
    )
    .await;
    ws.wait_event("run finished after interrupt", &chat, "run_finished", |r| {
        r["input_command_id"] == command.to_string()
    })
    .await;
    until("activity leaves stalled", async || {
        states(&ws.payloads(&chat, "derived_changed"), id).last() == Some(&"idle".to_owned())
    })
    .await;
    assert_eq!(p.detail(id).await["execution"]["state"], "running");
    assert_eq!(p.cli(id).await, Some(cli), "interrupt keeps the process");
    check_streams(&pool, p.owner, &ws).await;
}

#[tokio::test]
async fn scheduled_message_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let mut ws = p.ws().await;
    ws.subscribe("list", "conversations").await;
    let id = p.create("synthetic", false).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;

    let run_at = chrono::Utc::now() + chrono::TimeDelta::seconds(2);
    let wire_time = run_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let scheduled = p
        .post(
            &format!("/api/v1/conversations/{id}/scheduled"),
            Some(json!({"run_at": wire_time, "content": [{"type":"text","text":"Отложенное сообщение"}]})),
            201,
        )
        .await;
    let job = uuid(&scheduled["id"]);
    assert_eq!(scheduled["state"], "pending");
    let cancelled = p
        .post(
            &format!("/api/v1/conversations/{id}/scheduled"),
            Some(json!({"run_at": wire_time, "content": [{"type":"text","text":"Не отправится"}]})),
            201,
        )
        .await;
    let cancelled_id = uuid(&cancelled["id"]);
    let response = p
        .call(
            Method::DELETE,
            &format!("/api/v1/scheduled/{cancelled_id}"),
            None,
        )
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json::<Value>()["state"], "cancelled");
    let listed = p
        .get(&format!("/api/v1/conversations/{id}/scheduled"))
        .await;
    let states: BTreeMap<String, String> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["id"].as_str().unwrap().to_owned(),
                m["state"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(states[&job.to_string()], "pending");
    assert_eq!(states[&cancelled_id.to_string()], "cancelled");
    assert!(p.history(id).await.iter().all(|i| i["kind"] != "input"));

    ws.wait_event("scheduled message fired", &chat, "scheduled_changed", |m| {
        m["id"] == job.to_string() && m["state"] == "fired" && m["input_id"].is_string()
    })
    .await;
    let (input, command, key, created): (Uuid, Uuid, String, chrono::DateTime<chrono::Utc>) =
        sqlx::query_as(
            "select id,command_id,idempotency_key,created_at from inputs where conversation_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(key, format!("sched:{job}"));
    assert!(created >= run_at - chrono::TimeDelta::milliseconds(1));
    p.accepted(input).await;
    p.answered(id, command, "Отложенное сообщение").await;
    let fired = p
        .get(&format!("/api/v1/conversations/{id}/scheduled"))
        .await;
    let fired = fired
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == job.to_string())
        .unwrap()
        .clone();
    assert_eq!(fired["state"], "fired");
    assert_eq!(fired["input_id"], input.to_string());
    sleep(ms(500)).await;
    let inputs: i64 = sqlx::query_scalar("select count(*) from inputs where conversation_id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(inputs, 1, "the cancelled message never fired");
    assert!(
        ws.payloads(&chat, "scheduled_changed")
            .iter()
            .any(|m| m["id"] == cancelled_id.to_string() && m["state"] == "cancelled")
    );
    check_streams(&pool, p.owner, &ws).await;
}

#[tokio::test]
async fn internal_kinds_never_leave_the_hub_over_wss_in_the_full_flow() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let mut ws = p.ws().await;
    ws.subscribe("list", "conversations").await;
    ws.subscribe("machines", "machines").await;
    let id = p.create("synthetic", false).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;

    let attachment = p.upload(id, "data.bin", b"pilot attachment").await;
    let first_cli = p.cli(id).await.expect("CLI of the first execution");
    let first = p
        .submit(
            id,
            &script(json!([
                {"delta": "Читаю "},
                {"tool": {"name": "Bash", "summary": "cargo test"}},
                {"subagent": {"name": "Explore", "model": "synthetic-small", "task": "Поиск", "steps": [{"delta": "ищу"}]}},
                {"read_attachment": 0}
            ])),
            &[attachment],
        )
        .await;
    p.accepted(uuid(&first["input_id"])).await;
    until("first run finished", async || {
        ws.payloads(&chat, "run_finished")
            .iter()
            .any(|r| r["input_command_id"] == first["command_id"])
    })
    .await;
    let stop = p
        .post(
            &format!("/api/v1/conversations/{id}/stop"),
            Some(json!({"force": false})),
            200,
        )
        .await;
    assert!(stop["requested"]["command_id"].is_string());
    let first_execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    until("execution stopped", async || {
        sqlx::query_scalar::<_, String>("select state from executions where id=$1")
            .bind(first_execution)
            .fetch_one(&pool)
            .await
            .unwrap()
            == "stopped"
    })
    .await;
    until("supervisor and CLI exited", async || {
        p.guard.members().is_empty()
    })
    .await;
    until("journal closed recorded", async || {
        sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from events where scope=$1 and kind='journal_closed')",
        )
        .bind(&chat)
        .fetch_one(&pool)
        .await
        .unwrap()
    })
    .await;
    ws.reconnect().await;
    let paused = p.detail(id).await["queue"]["pause_reasons"].clone();
    assert!(
        paused
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason"] == "user_stop" || r == "user_stop"),
        "stop pauses the queue: {paused}"
    );
    let resumed = p
        .post(
            &format!("/api/v1/conversations/{id}/resume"),
            Some(json!({"continue_queue": true})),
            201,
        )
        .await;
    assert!(resumed["execution_id"].is_string());
    until("resumed execution running", async || {
        p.detail(id).await["execution"]["state"] == "running"
    })
    .await;
    let second = p.submit(id, "после возобновления", &[]).await;
    p.answered(id, uuid(&second["command_id"]), "после возобновления")
        .await;
    let second_cli = p.cli(id).await.expect("CLI of the resumed execution");
    assert_ne!(second_cli, first_cli);
    let native: Vec<Option<String>> = sqlx::query_scalar(
        "select native_conversation_id from executions where conversation_id=$1 order by generation",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(native.len(), 2);
    assert!(native[0].is_some());
    assert_eq!(
        native[0], native[1],
        "resume continues the native conversation"
    );

    let hidden = check_streams(&pool, p.owner, &ws).await;
    let internal: Vec<String> =
        sqlx::query_scalar("select distinct kind from events where scope=any($1) order by kind")
            .bind(
                ws.subscriptions
                    .iter()
                    .map(|(_, scope, _)| internal_scope(p.owner, scope))
                    .collect::<Vec<_>>(),
            )
            .fetch_all(&pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|kind: &String| !is_client_visible(kind))
            .collect();
    assert!(
        internal.contains(&"journal_closed".to_owned()),
        "the flow produced internal kinds: {internal:?}"
    );
    assert!(hidden >= internal.len());
    let leaked: Vec<String> = ws
        .frames()
        .iter()
        .filter(|f| f["op"] == "event")
        .flat_map(|f| {
            let text = f.to_string();
            internal
                .iter()
                .filter(move |kind| text.contains(&format!("\"{kind}\"")))
                .cloned()
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "internal kinds in WSS frames: {leaked:?}"
    );
    assert_eq!(ws.connections, 2);
}

/// PNG с заголовком IHDR: тип и размеры определяются по сигнатуре и заголовку.
fn png(width: u32, height: u32, tail: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend((0..tail).map(|i| (i % 253) as u8));
    bytes
}

#[tokio::test]
async fn view_image_step_shows_media_on_the_tool_block_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let mut ws = p.ws().await;
    let id = p.create("synthetic", false).await;
    let chat = format!("conversation:{id}");
    ws.subscribe("chat", &chat).await;
    let bytes = png(3, 2, 70_000);
    fs::write(p.work.join("screen.png"), &bytes).unwrap();
    let input = p
        .submit(
            id,
            &script(json!([{"view_image": "screen.png"}, {"delta": "Вижу картинку"}])),
            &[],
        )
        .await;
    let command = uuid(&input["command_id"]);
    p.answered(id, command, "Вижу картинку").await;
    ws.wait_event(
        "media attached over WSS",
        &chat,
        "block_media_attached",
        |_| true,
    )
    .await;

    // WSS: блок `Read` с путём, затем ссылка на опубликованную картинку того же блока.
    let events = ws.events(&chat);
    let started = events
        .iter()
        .find(|e| {
            e["kind"] == "block_started"
                && e["payload"]["kind"] == "tool_call"
                && e["payload"]["tool_name"] == "Read"
        })
        .expect("tool block started")
        .clone();
    assert_eq!(started["payload"]["summary"], "screen.png");
    assert_eq!(started["payload"]["input_command_id"], command.to_string());
    let block = uuid(&started["payload"]["block_id"]);
    let attached = events
        .iter()
        .find(|e| e["kind"] == "block_media_attached")
        .unwrap()
        .clone();
    assert!(seq(&attached["scope_seq"]) > seq(&started["scope_seq"]));
    let media = uuid(&attached["payload"]["media_id"]);
    assert_eq!(
        attached["payload"],
        json!({"block_id": block, "media_id": media, "mime": "image/png", "size": bytes.len(), "width": 3, "height": 2})
    );
    assert_eq!(
        ws.payloads(&chat, "block_media_attached").len(),
        1,
        "one reference per image"
    );

    // Модели чтения: история и снимок несут картинку на блоке инструмента.
    let expected = json!([{"media_id": media, "mime": "image/png", "size": bytes.len(), "width": 3, "height": 2}]);
    let history = p.history(id).await;
    let tool = history
        .iter()
        .find(|i| i["kind"] == "block" && i["id"] == block.to_string())
        .expect("tool block in history");
    assert_eq!(tool["block_kind"], "tool_call");
    assert_eq!(tool["tool_name"], "Read");
    assert_eq!(tool["summary"], "screen.png");
    assert_eq!(tool["media"], expected);
    let result = history
        .iter()
        .find(|i| i["kind"] == "block" && i["parent_block_id"] == block.to_string())
        .expect("tool result in history");
    assert_eq!(result["content"], format!("{} bytes", bytes.len()));
    assert_eq!(result["media"], json!([]));
    let snapshot = p.get(&format!("/api/v1/conversations/{id}/snapshot")).await;
    let in_snapshot = snapshot["data"]["history"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == block.to_string())
        .unwrap()
        .clone();
    assert_eq!(in_snapshot["media"], expected);

    // Выдача браузеру: проверенный тип, показ на месте, ETag равен SHA-256.
    let response = p
        .api
        .send(Method::GET, &format!("/api/v1/media/{media}"), None, None)
        .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.body.as_ref(), bytes.as_slice());
    assert_eq!(response.headers["content-type"], "image/png");
    assert_eq!(response.headers["x-content-type-options"], "nosniff");
    assert_eq!(response.headers["content-disposition"], "inline");
    assert_eq!(response.headers["etag"], format!("\"{}\"", sha_hex(&bytes)));
    let execution: Uuid = sqlx::query_scalar(
        "select id from executions where conversation_id=$1 order by generation desc limit 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let copies = p
        .config
        .data_dir
        .join("executions")
        .join(execution.to_string())
        .join("media");
    until("worker copy removed after publish", async || {
        fs::read_dir(&copies).map_or(true, |mut d| d.next().is_none())
    })
    .await;
    check_streams(&pool, p.owner, &ws).await;
}

/// Натуральные PID synthetic-CLI в рабочем каталоге.
fn synthetic_cli_pids(workdir: &std::path::Path) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if !cmdline
            .split(|&b| b == 0)
            .any(|arg| arg == b"synthetic-cli")
        {
            continue;
        }
        let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        if cwd.as_path() != workdir {
            continue;
        }
        out.push(pid);
    }
    out.sort_unstable();
    out
}

/// Ход с echo-инструкциями; возвращает текст финального блока.
async fn echo_turn(pilot: &Pilot, conversation: Uuid, text: &str) -> (Uuid, String) {
    let submitted = pilot
        .post(
            &format!("/api/v1/conversations/{conversation}/inputs"),
            Some(json!({"content":[{"type":"text","text":text}]})),
            201,
        )
        .await;
    let input: Uuid = submitted["input_id"].as_str().unwrap().parse().unwrap();
    let command: Uuid = submitted["command_id"].as_str().unwrap().parse().unwrap();
    pilot.accepted(input).await;
    let mut out = String::new();
    until("echo final block", async || {
        for block in pilot.answer(conversation, command).await {
            if block["state"] == "final"
                && block["content"]
                    .as_str()
                    .is_some_and(|t| t.contains("instructions "))
            {
                out = block["content"].as_str().unwrap().into();
                return true;
            }
        }
        false
    })
    .await;
    (command, out)
}

#[tokio::test]
async fn preset_change_reaches_the_adapter_from_the_next_turn() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let preset = p
        .post(
            "/api/v1/presets",
            Some(json!({"title": "Исполнитель", "text": "текст A"})),
            201,
        )
        .await;
    let preset_id = preset["id"].as_str().unwrap();
    let created = p
        .post(
            "/api/v1/conversations",
            Some(json!({
                "machine_id": p.machine,
                "harness": "synthetic",
                "workdir": p.work.to_str().unwrap(),
                "model": "synthetic-large",
                "effort": "high",
                "instruction_profile": preset_id,
                "start": true,
            })),
            201,
        )
        .await;
    assert!(created["execution"]["execution_id"].is_string());
    let id: Uuid = created["conversation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    until("execution running", async || {
        p.detail(id).await["execution"]["state"] == "running"
    })
    .await;
    // Ход 1: адаптер видит пресет, ревизия 1.
    let turn1 = json!({"synthetic": [{"echo_instructions": true}]});
    let (_cmd1, echo1) = echo_turn(&p, id, &turn1.to_string()).await;
    assert!(echo1.contains("mode=preset"), "{echo1}");
    assert!(echo1.contains("revision=1"), "{echo1}");
    let pids_before = synthetic_cli_pids(&p.work);
    assert!(!pids_before.is_empty(), "synthetic CLI runs");
    // Правка пресета без повторного применения: следующий ход держит ревизию 1.
    p.call(
        Method::PATCH,
        &format!("/api/v1/presets/{preset_id}"),
        Some(json!({"text": "текст B", "base_revision": 1})),
    )
    .await;
    let turn2 = json!({"synthetic": [{"echo_instructions": true}]});
    let (_cmd2, echo2) = echo_turn(&p, id, &turn2.to_string()).await;
    assert!(echo2.contains("revision=1"), "{echo2}");
    // Повторное применение той же ссылки: перезапуск с ревизией 2 и новым pid.
    p.call(
        Method::PATCH,
        &format!("/api/v1/conversations/{id}/settings"),
        Some(json!({"instruction_profile": preset_id})),
    )
    .await;
    let turn3 = json!({"synthetic": [{"echo_instructions": true}]});
    let (_cmd3, echo3) = echo_turn(&p, id, &turn3.to_string()).await;
    assert!(echo3.contains("revision=2"), "{echo3}");
    let pids_after = synthetic_cli_pids(&p.work);
    assert!(
        !pids_after.iter().any(|pid| pids_before.contains(pid)),
        "CLI restarted: before={pids_before:?} after={pids_after:?}"
    );
    assert!(!pids_after.is_empty());
    // «Без инструкций»: чистый запуск без текста.
    p.call(
        Method::PATCH,
        &format!("/api/v1/conversations/{id}/settings"),
        Some(json!({"instruction_profile": "clean"})),
    )
    .await;
    let turn4 = json!({"synthetic": [{"echo_instructions": true}]});
    let (_cmd4, echo4) = echo_turn(&p, id, &turn4.to_string()).await;
    assert!(echo4.contains("mode=clean"), "{echo4}");
}

#[tokio::test]
async fn permission_decision_reaches_the_agent_and_is_applied() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let id = p.create("synthetic", false).await;
    let submitted = p
        .submit(
            id,
            &script(json!([
                {"request_permission": {"tool_name": "Bash", "command": "cargo test", "args": {}}},
                {"delta": "после разрешения"}
            ])),
            &[],
        )
        .await;
    let command = uuid(&submitted["command_id"]);
    p.accepted(uuid(&submitted["input_id"])).await;
    let mut request = Value::Null;
    until("request opened", async || {
        let snapshot = p.get(&format!("/api/v1/conversations/{id}/snapshot")).await;
        match snapshot["data"]["open_requests"]
            .as_array()
            .and_then(|requests| requests.first())
        {
            Some(open) => {
                request = open.clone();
                true
            }
            None => false,
        }
    })
    .await;
    assert_eq!(request["state"], "open");
    let request_id = uuid(&request["id"]);
    let decided = p
        .post(
            &format!("/api/v1/conversations/{id}/requests/{request_id}/decision"),
            Some(json!({"kind": "permission", "behavior": "allow", "message": null})),
            200,
        )
        .await;
    assert_eq!(decided["state"], "decision_saved");
    let state = async || {
        sqlx::query_scalar::<_, String>("select state from requests where id=$1")
            .bind(request_id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    if timeout(Duration::from_secs(15), async {
        while state().await != "decision_applied" {
            sleep(ms(20)).await;
        }
    })
    .await
    .is_err()
    {
        let command: Option<Value> = sqlx::query_scalar(
            "select result from commands where conversation_id=$1 and kind='deliver_decision'",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        panic!(
            "decision not applied: request {}, command result {command:?}",
            state().await
        );
    }
    p.answered(id, command, "после разрешения").await;
    let delivery: Vec<(String, Option<Value>)> = sqlx::query_as(
        "select delivery_state, result from commands where conversation_id=$1 and kind='deliver_decision'",
    )
    .bind(id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(delivery.len(), 1);
    assert_eq!(delivery[0].0, "completed");
    assert!(
        !delivery[0]
            .1
            .as_ref()
            .is_some_and(|result| result.get("rejected").is_some()),
        "decision command rejected: {:?}",
        delivery[0].1
    );
}

/// Агент через синтетический вызов применяет пресет к своей сессии:
/// вызов `presets.apply` ставит подвешенную смену, следующий ход видит ревизию.
#[tokio::test]
async fn synthetic_agent_call_applies_a_preset_end_to_end() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let preset = p
        .post(
            "/api/v1/presets",
            Some(json!({"title": "Агентский", "text": "текст агента"})),
            201,
        )
        .await;
    let preset_id = preset["id"].as_str().unwrap();
    let created = p
        .post(
            "/api/v1/conversations",
            Some(json!({
                "machine_id": p.machine,
                "harness": "synthetic",
                "workdir": p.work.to_str().unwrap(),
                "model": "synthetic-large",
                "effort": "high",
                "start": true,
            })),
            201,
        )
        .await;
    let id: Uuid = created["conversation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    until("execution running", async || {
        p.detail(id).await["execution"]["state"] == "running"
    })
    .await;
    // Ход 1: агент вызывает presets.apply к своей сессии.
    let call = json!({"synthetic": [{"agent_call": {"tool": "presets.apply", "arguments": {"id": preset_id}}}]});
    let submitted = p
        .post(
            &format!("/api/v1/conversations/{id}/inputs"),
            Some(json!({"content":[{"type":"text","text":call.to_string()}]})),
            201,
        )
        .await;
    let input: Uuid = submitted["input_id"].as_str().unwrap().parse().unwrap();
    p.accepted(input).await;
    // Блок с итогом вызова не привязан к команде ввода.
    until("agent call answered", async || {
        p.history(id).await.iter().any(|item| {
            item["kind"] == "block"
                && item["block_kind"] == "tool_result"
                && item["state"] == "final"
                && item["content"]
                    .as_str()
                    .is_some_and(|t| t.contains("next_turn"))
        })
    })
    .await;
    // Ход 2: подвешенная смена применена, адаптер видит пресет.
    let turn = json!({"synthetic": [{"echo_instructions": true}]});
    let (_cmd, echo) = echo_turn(&p, id, &turn.to_string()).await;
    assert!(echo.contains("mode=preset"), "{echo}");
    assert!(echo.contains("revision=1"), "{echo}");
}

/// Настоящий воркер ведёт очередь, настоящий хаб её отражает: держатель и
/// ожидающий видны в чтении машины, освобождение двигает очередь.
#[tokio::test]
async fn lease_queue_of_a_real_worker_reaches_the_machine_view() {
    let pool = canterlot_hub::testkit::db().await;
    let p = Pilot::new(&pool, PilotOptions::default()).await;
    let socket = p.config.data_dir.join("runtime/canterlot/lease.sock");
    let wrap = |kind: &str, release: &std::path::Path| {
        tokio::process::Command::new(env!("CARGO_BIN_EXE_canterlot-worker"))
            .args(["lease", "run", "--kind", kind, "--label", kind, "--"])
            .args([
                "sh",
                "-c",
                &format!("while [ ! -e {release:?} ]; do sleep 0.05; done"),
            ])
            .env("CANTERLOT_LEASE_SOCKET", &socket)
            .env_remove("CANTERLOT_LEASE_HELD")
            .env_remove("CANTERLOT_NO_LEASE")
            .env_remove("CANTERLOT_EXECUTION_GROUP")
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let lease = async || p.get(&format!("/api/v1/machines/{}", p.machine)).await["lease"].clone();
    until("empty queue mirrored", async || {
        lease().await["holders"]
            .as_array()
            .is_some_and(|h| h.is_empty())
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("build"), dir.path().join("gate"));
    let mut build = wrap("build", &first);
    until("build held", async || {
        lease().await["holders"]
            .as_array()
            .is_some_and(|h| h.len() == 1)
    })
    .await;
    let mut gate = wrap("gate", &second);
    until("gate waits behind the build", async || {
        lease().await["waiters"]
            .as_array()
            .is_some_and(|w| w.len() == 1)
    })
    .await;
    let state = lease().await;
    assert_eq!(state["holders"][0]["kind"], "build");
    assert_eq!(state["holders"][0]["holder"], "owner");
    assert!(state["holders"][0]["since"].is_string());
    assert_eq!(state["waiters"][0]["kind"], "gate");
    assert_eq!(state["waiters"][0]["position"], 1);
    assert!(state["waiters"][0]["since"].is_null());

    fs::write(&first, b"").unwrap();
    assert!(build.wait().await.unwrap().success());
    until("gate granted", async || {
        let state = lease().await;
        state["holders"][0]["kind"] == "gate"
            && state["waiters"].as_array().is_some_and(|w| w.is_empty())
    })
    .await;
    fs::write(&second, b"").unwrap();
    assert!(gate.wait().await.unwrap().success());
    until("queue empty again", async || {
        lease().await["holders"]
            .as_array()
            .is_some_and(|h| h.is_empty())
    })
    .await;
    let events: i64 =
        sqlx::query_scalar("select count(*) from events where kind='machine_lease_changed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(events >= 4, "{events}");
}

// ---------------------------------------------------------------- секретные запросы

const WAIT_LONG: Duration = Duration::from_secs(30);

/// Журнал всего процесса: глобальный подписчик пишет и хаб, и воркер, и тест.
struct LogCapture;

static CAPTURED: OnceLock<Mutex<Vec<u8>>> = OnceLock::new();

fn captured() -> &'static Mutex<Vec<u8>> {
    CAPTURED.get_or_init(|| Mutex::new(Vec::new()))
}

struct CapturedWriter;

impl std::io::Write for CapturedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        captured()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = CapturedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapturedWriter
    }
}

impl LogCapture {
    fn install() -> Self {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Self)
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        // nextest запускает каждый тест отдельным процессом: подписчик один.
        let _ = tracing::subscriber::set_global_default(subscriber);
        Self
    }

    fn read(&self) -> String {
        String::from_utf8_lossy(&captured().lock().unwrap_or_else(|error| error.into_inner()))
            .into_owned()
    }
}

/// База секретов на настоящем tmpfs.
struct SecretBase(std::path::PathBuf);

impl SecretBase {
    fn new() -> Self {
        let path = std::path::PathBuf::from("/dev/shm")
            .join(format!("canterlot-e2e-secret-{}", Uuid::now_v7()));
        Self(path)
    }

    fn config(&self) -> SecretConfig {
        SecretConfig {
            base_dir: Some(self.0.clone()),
        }
    }
}

impl Drop for SecretBase {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else if path.is_file() {
            found.push(path);
        }
    }
    found
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Что искать в чужих файлах: само значение (с хвостовым переводом строки и без),
/// его base64 и hex, а также SHA-256/SHA-1 именно отправленных байт.
fn secret_needles(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let mut needles = vec![
        value.to_owned(),
        hex(bytes),
        base64::engine::general_purpose::STANDARD.encode(bytes),
        hex(&sha2::Sha256::digest(bytes)),
        hex(&sha1_smol::Sha1::from(bytes).digest().bytes()),
    ];
    let trimmed = value.trim_end_matches('\n');
    if trimmed != value && !trimmed.is_empty() {
        needles.push(trimmed.to_owned());
        needles.push(hex(&sha2::Sha256::digest(trimmed.as_bytes())));
    }
    needles.retain(|needle| !needle.is_empty());
    needles
}

fn assert_clean(what: &str, text: &str, needles: &[String]) {
    for needle in needles {
        assert!(
            !text.contains(needle.as_str()),
            "{what} contains {}",
            if needle.len() > 16 {
                "the plaintext or its encoding/hash"
            } else {
                needle.as_str()
            }
        );
    }
}

/// Каждый файл базы секретов, кроме самого значения, обязан читаться и быть чистым.
fn assert_secrets_clean(
    root: &std::path::Path,
    allowed: Option<&std::path::Path>,
    needles: &[String],
) {
    for path in files_under(root) {
        if allowed == Some(path.as_path()) {
            continue;
        }
        let bytes = fs::read(&path).unwrap_or_else(|error| {
            panic!(
                "secret state file {} is unreadable: {error}",
                path.display()
            )
        });
        assert_clean(
            &format!("secret state {}", path.display()),
            &String::from_utf8_lossy(&bytes),
            needles,
        );
    }
}

#[tokio::test]
async fn secret_value_reaches_only_the_file_and_never_the_stores() {
    let pool = canterlot_hub::testkit::db().await;
    let capture = LogCapture::install();
    let base = SecretBase::new();
    let p = Pilot::new(
        &pool,
        PilotOptions {
            secrets: Some(base.config()),
            ..Default::default()
        },
    )
    .await;
    // Настоящая сессия: воркер ведёт этот разговор, иначе доставка справедливо
    // отказывается писать файл.
    let conversation = p.create("synthetic", false).await;
    let marker = format!("canterlot-secret-PROBE-{}", Uuid::now_v7());
    let value = format!("{marker}\n");
    let needles = secret_needles(&value);

    let row = secrets::open(
        &pool,
        p.owner,
        conversation,
        "Пароль от базы",
        "нужен для миграции",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let response = p
        .api
        .send(
            Method::POST,
            &format!("/api/v1/secret-requests/{}/answer", row.id),
            Some(&Uuid::now_v7().to_string()),
            Some(json!({"value": value})),
        )
        .await;
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );

    let dir = base.0.join(conversation.to_string());
    let file = dir.join(row.id.to_string());
    timeout(WAIT_LONG, async {
        while !file.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("file written");
    assert_eq!(fs::read(&file).unwrap(), value.as_bytes(), "exact bytes");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    timeout(WAIT_LONG, async {
        loop {
            let listed: Value = p
                .get(&format!(
                    "/api/v1/conversations/{conversation}/secret-requests"
                ))
                .await;
            if listed["items"][0]["state"] == "delivered" {
                return listed;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("hub learns about the file");
    let delivered: Value = p
        .get(&format!(
            "/api/v1/conversations/{conversation}/secret-requests"
        ))
        .await;
    let item = &delivered["items"][0];
    assert_eq!(item["path"], file.display().to_string());
    assert!(item.get("value").is_none());

    let revoked = p
        .api
        .send(
            Method::POST,
            &format!("/api/v1/secret-requests/{}/revoke", row.id),
            Some(&Uuid::now_v7().to_string()),
            None,
        )
        .await;
    assert_eq!(revoked.status, 200);
    timeout(WAIT_LONG, async {
        while file.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("file revoked");

    // Гарантия: база, outbox, файлы состояния и журналы.
    let tables: Vec<String> = sqlx::query_scalar(
        "select table_name from information_schema.tables
         where table_schema='public' and table_type='BASE TABLE' order by table_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    for table in &tables {
        let sql = format!("select coalesce(to_jsonb(t)::text,'') from \"{table}\" t");
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_clean(&format!("table {table}"), &rows.join("\n"), &needles);
    }
    let payloads: Vec<Value> = sqlx::query_scalar("select payload from commands")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_clean(
        "commands",
        &serde_json::to_string(&payloads).unwrap(),
        &needles,
    );
    let state_files = files_under(&p.config.data_dir);
    let mut state_text = String::new();
    for path in &state_files {
        let bytes = fs::read(path).unwrap_or_else(|error| {
            panic!(
                "worker state file {} is unreadable: {error}",
                path.display()
            )
        });
        state_text.push_str(&String::from_utf8_lossy(&bytes));
    }
    assert_clean("worker state", &state_text, &needles);
    // База секретов после отзыва: остался только метаданный забор `.fences/`, и он чист.
    assert_secrets_clean(&base.0, None, &needles);
    let logs = capture.read();
    assert!(
        !logs.is_empty(),
        "the captured process log must not be empty"
    );
    assert_clean("logs", &logs, &needles);
    // Полный дамп базы: то же, что видит `pg_dump`, а не только отдельные таблицы.
    // Адрес тестовой базы — `DATABASE_URL` с именем базы этого теста.
    let database = pool.connect_options().get_database().map(str::to_owned);
    let url = match (std::env::var("DATABASE_URL").ok(), database) {
        (Some(base), Some(database)) => base
            .rsplit_once('/')
            .map(|(prefix, _)| format!("{prefix}/{database}")),
        _ => None,
    };
    let output = url.as_ref().map(|url| {
        std::process::Command::new("pg_dump")
            .args([
                "--data-only",
                "--no-owner",
                "--no-privileges",
                "--schema=public",
            ])
            .arg("--dbname")
            .arg(url)
            .output()
    });
    match output {
        Some(Ok(output)) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            assert_clean("pg_dump", &text, &needles);
            eprintln!(
                "pg_dump: {} bytes, plaintext + sha256 + sha1 absent",
                text.len()
            );
        }
        // Локальный `pg_dump` может быть старее сервера: тогда остаётся скан таблиц.
        Some(Ok(output)) => eprintln!(
            "pg_dump unusable: {}; the per-table scan above is the fallback",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or("failed")
        ),
        _ => eprintln!("pg_dump unavailable; the per-table scan above is the fallback"),
    }
    // Итог скана виден в выводе теста: таблицы базы, файлы состояния и журналы.
    eprintln!(
        "secret scan: {} tables, {} worker state files, {} log bytes; plaintext + sha256 + sha1 absent",
        tables.len(),
        state_files.len(),
        logs.len()
    );
}

#[tokio::test]
async fn a_declined_request_never_creates_a_file() {
    let pool = canterlot_hub::testkit::db().await;
    let base = SecretBase::new();
    let p = Pilot::new(
        &pool,
        PilotOptions {
            secrets: Some(base.config()),
            ..Default::default()
        },
    )
    .await;
    let conversation = p.create("synthetic", false).await;
    let row = secrets::open(
        &pool,
        p.owner,
        conversation,
        "Токен",
        "проверка отказа",
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let response = p
        .api
        .send(
            Method::POST,
            &format!("/api/v1/secret-requests/{}/answer", row.id),
            Some(&Uuid::now_v7().to_string()),
            Some(json!({"decline": true})),
        )
        .await;
    assert_eq!(response.status, 200);
    // База открывается уборкой и держит только метаданные: `.lock` и `.fences`.
    assert!(
        files_under(&base.0).iter().all(|path| {
            path.file_name() == Some(std::ffi::OsStr::new(".lock"))
                || path
                    .parent()
                    .is_some_and(|parent| parent.ends_with(".fences"))
        }),
        "a decline never creates a value: {:?}",
        files_under(&base.0)
    );
    let prompts: Vec<String> =
        sqlx::query_scalar("select content->0->>'text' from inputs where conversation_id=$1")
            .bind(conversation)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(prompts, vec!["Владелец отказал в секрете «Токен»."]);
}
