use crate::support::task7 as support;
use axum::http::Method;
use canterlot_hub::{history, testkit};
use serde_json::{Value, json};
use sqlx::PgPool;
use support::*;
use uuid::Uuid;

use crate::support::cases::{Snapshot, restore, run_cases};

async fn timeline(f: &Fixture) -> Vec<i64> {
    let e = f.execution().await;
    let mut wanted = Vec::new();
    for n in 1..=12 {
        let i = f.input(&format!("i{n}")).await;
        let feed = n * 3;
        sqlx::query("update inputs set feed_seq=$2,state='accepted' where id=$1")
            .bind(i.input_id)
            .bind(feed)
            .execute(&f.pool)
            .await
            .unwrap();
        f.block(e, feed + 1, "text", "answer").await;
        wanted.extend([feed, feed + 1]);
    }
    wanted
}
async fn history_pages_by_seq_without_gaps_or_duplicates(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let wanted = timeline(&f).await;
    let mut before = None;
    let mut got = Vec::new();
    loop {
        let p = f
            .get(&f.path(&format!(
                "/history?limit=5{}",
                before.map(|n| format!("&before={n}")).unwrap_or_default()
            )))
            .await;
        let mut k = keys(&p);
        k.extend(got);
        got = k;
        before = p["next_before"].as_str().map(str::to_owned);
        if before.is_none() {
            break;
        }
    }
    assert_eq!(got, wanted);
    assert!(
        f.client
            .send(
                Method::GET,
                &f.path("/history?before=1&after=2"),
                None,
                None
            )
            .await
            .status
            .is_client_error()
    );
}
async fn history_after_pages_forward_without_gaps(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let wanted = timeline(&f).await;
    let mut after = "0".to_owned();
    let mut got = Vec::new();
    loop {
        let p = f
            .get(&f.path(&format!("/history?after={after}&limit=5")))
            .await;
        got.extend(keys(&p));
        let Some(n) = p["next_after"].as_str() else {
            break;
        };
        after = n.into();
    }
    assert_eq!(got, wanted);
}
async fn input_queued_during_a_turn_appears_after_that_turn_in_history(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let m1 = f.input("m1").await;
    let m2 = f.input("m2").await;
    sqlx::query("update inputs set created_seq=case when id=$1 then 9 else 30 end,feed_seq=case when id=$1 then 10 else null end where conversation_id=$2").bind(m1.input_id).bind(f.seed.conversation_id).execute(&f.pool).await.unwrap();
    for n in (11..=25).chain([40]) {
        f.block(e, n, "text", "answer").await;
    }
    let p = f.get(&f.path("/history")).await;
    assert_eq!(keys(&p), (10..=25).chain([40]).collect::<Vec<_>>());
    assert!(
        !p["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == m2.input_id.to_string())
    );
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,40) on conflict(scope) do update set last_seq=40").bind(format!("conversation:{}",f.seed.conversation_id)).execute(&f.pool).await.unwrap();
    sqlx::query("update inputs set state='dispatched' where id=$1")
        .bind(m2.input_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update commands set execution_id=$2,execution_generation=1,dispatch_attempt=1 where id=$1",
    )
    .bind(m2.command_id)
    .bind(e)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update queue_state set run_slot='running',run_slot_input_id=$2,hold_reasons='[]' where conversation_id=$1").bind(f.seed.conversation_id).bind(m2.input_id).execute(&f.pool).await.unwrap();
    canterlot_hub::delivery::receipts::apply_input_receipt(
        &f.pool,
        m2.command_id,
        1,
        canterlot_hub::delivery::receipts::InputReceipt::TransmissionStarted,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let feed: i64 = sqlx::query_scalar("select feed_seq from inputs where id=$1")
        .bind(m2.input_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let event_seq:i64=sqlx::query_scalar("select scope_seq from events where kind='input_state_changed' and payload->>'input_id'=$1 and payload->>'state'='transmitting'").bind(m2.input_id.to_string()).fetch_one(&f.pool).await.unwrap();
    assert_eq!(feed, 41);
    assert_eq!(feed, event_seq);
    let p = f.get(&f.path("/history")).await;
    assert_eq!(keys(&p), (10..=25).chain([40, 41]).collect::<Vec<_>>());
}
#[tokio::test]
async fn first_history_page_reads_via_indexes_only() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    sqlx::query("insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq) select gen_random_uuid(),$1,$2,'text','final',1,n from generate_series(1,10000) n").bind(e).bind(f.seed.conversation_id).execute(&f.pool).await.unwrap();
    sqlx::query("insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state) select gen_random_uuid(),$1,$2,'deliver_input','{}','completed' from generate_series(1,10000)").bind(f.seed.machine_id).bind(f.seed.conversation_id).execute(&f.pool).await.unwrap();
    sqlx::query("insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at,feed_seq,created_seq) select gen_random_uuid(),$1,$2,row_number() over(),id::text,'[]','accepted',id,now(),10000+row_number() over(),10000+row_number() over() from commands").bind(f.seed.conversation_id).bind(f.seed.owner_id).execute(&f.pool).await.unwrap();
    sqlx::query("analyze blocks")
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("analyze inputs")
        .execute(&f.pool)
        .await
        .unwrap();
    let plan: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "explain (format json) {}",
        history::TIMELINE_KEYS_SQL
    )))
    .bind(f.seed.conversation_id)
    .bind(0i64)
    .bind(false)
    .bind(false)
    .bind(101i64)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let text = plan.to_string();
    assert!(!text.contains("Seq Scan"));
    assert!(text.contains("blocks_timeline"));
    assert!(text.contains("inputs_feed"));
    assert_eq!(
        f.get(&f.path("/history")).await["items"]
            .as_array()
            .unwrap()
            .len(),
        100
    );
}
/// Размер и число строк закрытого блока берутся из столбцов, а не пересчитываются по
/// всему тексту: иначе история распаковывала вывод инструмента на каждой странице.
async fn closed_block_size_and_lines_come_from_stored_columns(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let id = f.block(e, 1, "tool_result", "x\ny\n").await;
    sqlx::query("update blocks set content_bytes=4242, line_count=9 where block_id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let p = f.get(&f.path("/history")).await;
    let b = &p["items"][0];
    assert_eq!(b["content_bytes"], 4242);
    assert_eq!(b["line_count"], 9);
    assert_eq!(b["content_truncated"], true);
}

async fn long_tool_output_is_truncated_in_history_and_paged_by_the_block_endpoint(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let text = "line\n".repeat(70000);
    let id = f.block(e, 1, "tool_result", &text).await;
    let p = f.get(&f.path("/history")).await;
    let b = &p["items"][0];
    assert_eq!(b["content"].as_str().unwrap().len(), 4096);
    assert_eq!(b["content_truncated"], true);
    assert_eq!(b["content_bytes"], text.len());
    assert_eq!(b["line_count"], 70000);
    let mut offset = 0;
    let mut got = String::new();
    loop {
        let p = f
            .get(&f.path(&format!("/blocks/{id}?offset={offset}&limit=262144")))
            .await;
        assert!(p["content"].as_str().unwrap().len() <= 262144);
        got.push_str(p["content"].as_str().unwrap());
        let Some(n) = p["next_offset"].as_i64() else {
            break;
        };
        offset = n;
    }
    assert_eq!(got.len(), text.len());
    assert_eq!(
        canterlot_hub::blocks::checksum(&got),
        canterlot_hub::blocks::checksum(&text)
    );
    sqlx::query("update blocks set state='streaming',content='wrong' where block_id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    for (n, t) in [(2, "second"), (1, "first")] {
        sqlx::query("insert into block_chunks values($1,$2,$3)")
            .bind(id)
            .bind(n as i64)
            .bind(t)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    assert_eq!(
        f.get(&f.path(&format!("/blocks/{id}"))).await["content"],
        "firstsecond"
    );
    assert_eq!(
        f.get(&f.path("/history")).await["items"][0]["content"],
        "firstsecond"
    );
}
async fn block_offsets_are_utf8_bytes_on_char_boundaries(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let text = "Я😀中文я";
    let id = f.block(e, 1, "text", text).await;
    for offset in [-1, 1, 3, 100] {
        let r = f
            .client
            .send(
                Method::GET,
                &f.path(&format!("/blocks/{id}?offset={offset}")),
                None,
                None,
            )
            .await;
        assert_eq!(r.status.as_u16(), 400);
        assert_eq!(r.json::<Value>()["error"]["code"], "invalid_offset");
    }
    for limit in [1, 2, 3, 4, 5, 7] {
        let mut offset = 0;
        let mut got = String::new();
        loop {
            let p = f
                .get(&f.path(&format!("/blocks/{id}?offset={offset}&limit={limit}")))
                .await;
            let s = p["content"].as_str().unwrap();
            assert!(text.is_char_boundary(offset as usize + s.len()));
            assert!(s.len() <= limit.max(4) as usize);
            got.push_str(s);
            let Some(n) = p["next_offset"].as_i64() else {
                break;
            };
            assert!(n > offset);
            offset = n;
        }
        assert_eq!(got, text);
    }
}
async fn timeline_items_carry_created_at_and_tool_blocks_started_and_finished_at(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let i = f.input("time").await;
    sqlx::query("update inputs set feed_seq=1 where id=$1")
        .bind(i.input_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let id = f.block(e, 2, "tool_call", "x").await;
    sqlx::query(
        "update blocks set revision_gap=true,incomplete_reason='revision_gap' where block_id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    let p = f.get(&f.path("/history")).await;
    for i in p["items"].as_array().unwrap() {
        assert!(i["created_at"].as_str().unwrap().ends_with('Z'));
    }
    let b = &p["items"][1];
    assert_eq!(b["started_at"], b["created_at"]);
    assert!(b["finished_at"].is_string());
    assert_eq!(b["revision_gap"], true);
    assert_eq!(b["incomplete_reason"], "revision_gap");
}
async fn foreign_conversation_reads_are_not_found(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let other = testkit::seed(&f.pool).await;
    for id in [other.conversation_id, Uuid::now_v7()] {
        for suffix in [
            "/snapshot".into(),
            "/history".into(),
            "/delegation".into(),
            format!("/lanes/{}", Uuid::now_v7()),
            format!("/blocks/{}", Uuid::now_v7()),
            format!("/runs/{}", Uuid::now_v7()),
        ] {
            let r = f
                .client
                .send(
                    Method::GET,
                    &format!("/api/v1/conversations/{id}{suffix}"),
                    None,
                    None,
                )
                .await;
            assert_eq!(r.status.as_u16(), 404);
            assert_eq!(r.json::<Value>()["error"]["code"], "not_found");
        }
        let r = f
            .client
            .send(
                Method::GET,
                &format!("/api/v1/events?scope=conversation:{id}&after=0"),
                None,
                None,
            )
            .await;
        assert_eq!(r.status.as_u16(), 404);
    }
}
async fn run(f: &Fixture) -> (Uuid, Uuid, Uuid) {
    let e = f.execution().await;
    let i = f.input("run").await;
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,finished_at,duration_ms,context_tokens,context_window_tokens,weekly_before_permille,weekly_after_permille) values($1,$2,$3,'claude',clock_timestamp(),1000,123,200000,100,104)").bind(i.command_id).bind(e).bind(f.seed.conversation_id).execute(&f.pool).await.unwrap();
    sqlx::query("insert into run_model_usage values($1,'small','Explore',10,20,3,4)")
        .bind(i.command_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let b = f.block(e, 2, "text", "x").await;
    sqlx::query("update blocks set input_command_id=$2 where block_id=$1")
        .bind(b)
        .bind(i.command_id)
        .execute(&f.pool)
        .await
        .unwrap();
    (i.command_id, i.input_id, b)
}
async fn run_id_equals_input_command_id(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (cmd, i, b) = run(&f).await;
    let r = f.get(&f.path(&format!("/runs/{cmd}"))).await;
    assert_eq!(r["run_id"], cmd.to_string());
    assert_eq!(r["input_id"], i.to_string());
    assert_eq!(
        f.get(&f.path("/history")).await["items"][0]["input_command_id"],
        cmd.to_string()
    );
    assert_eq!(r["parts"][0]["block_id"], b.to_string());
    assert_eq!(
        f.client
            .send(Method::GET, &f.path(&format!("/runs/{i}")), None, None)
            .await
            .status
            .as_u16(),
        404
    );
}
async fn run_info_lists_usage_parts_and_overlap_note(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (cmd, _, _) = run(&f).await;
    let p = f.path(&format!("/runs/{cmd}"));
    let r = f.get(&p).await;
    assert_eq!(r["duration_ms"], 1000);
    assert_eq!(r["context"]["tokens"], 123);
    assert_eq!(r["usage"][0]["output_tokens"], 20);
    assert_eq!(r["limit"]["weekly_delta_permille"], 4);
    assert_eq!(r["limit"]["exact"], true);
    assert!(r["compactions"].is_null());
    for clause in [
        "overlapped=true",
        "overlapped=false,exact=false",
        "exact=true,weekly_after_permille=100",
        "exact=true,weekly_after_permille=110",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "update runs set {clause} where input_command_id=$1"
        )))
        .bind(cmd)
        .execute(&f.pool)
        .await
        .unwrap();
        assert_eq!(f.get(&p).await["limit"]["exact"], false);
    }
}
/// Легаси-строки с нулём — отсутствие измерения, а не расход «0 из 0»; у положительного
/// расхода неположительное или пустое окно остаётся неизвестным.
async fn run_info_context_normalizes_zero_and_unknown_window(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let (cmd, _, _) = run(&f).await;
    let p = f.path(&format!("/runs/{cmd}"));
    for (tokens, window, expected) in [
        (Some(0), Some(0), serde_json::Value::Null),
        (Some(0), Some(200_000), serde_json::Value::Null),
        (None, Some(200_000), serde_json::Value::Null),
        (Some(-1), Some(200_000), serde_json::Value::Null),
        (
            Some(50_000),
            Some(0),
            json!({"tokens": 50_000, "window_tokens": null}),
        ),
        (
            Some(50_000),
            Some(-1),
            json!({"tokens": 50_000, "window_tokens": null}),
        ),
        (
            Some(50_000),
            None,
            json!({"tokens": 50_000, "window_tokens": null}),
        ),
        (
            Some(50_000),
            Some(200_000),
            json!({"tokens": 50_000, "window_tokens": 200_000}),
        ),
    ] {
        sqlx::query(
            "update runs set context_tokens=$2,context_window_tokens=$3 where input_command_id=$1",
        )
        .bind(cmd)
        .bind(tokens)
        .bind(window)
        .execute(&f.pool)
        .await
        .unwrap();
        assert_eq!(
            f.get(&p).await["context"],
            expected,
            "tokens={tokens:?} window={window:?}"
        );
    }
}

async fn delegation_tree_lists_subagent_calls_with_state_name_model_and_task(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let parent = f.block(e, 1, "tool_call", "args").await;
    let child = f.block(e, 2, "text", "answer").await;
    let later = f.block(e, 3, "text", "answer").await;
    sqlx::query("update blocks set agent='Main',model='main-model' where block_id=$1")
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update blocks set parent_block_id=$2 where block_id=any($1)")
        .bind(vec![child, later])
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update blocks set agent='Later',model='large' where block_id=$1")
        .bind(later)
        .execute(&f.pool)
        .await
        .unwrap();
    let p = f.path("/delegation");
    let r = f.get(&p).await;
    assert_eq!(r.as_array().unwrap().len(), 1);
    assert_eq!(r[0]["block_id"], parent.to_string());
    assert_eq!(r[0]["subagent"], json!({"name":"Explore","model":"small"}));
    assert_eq!(r[0]["task"], "task");
    assert_eq!(r[0]["state"], "done");
    for (stored, wire) in [("streaming", "running"), ("incomplete", "incomplete")] {
        sqlx::query("update blocks set state=$2 where block_id=$1")
            .bind(parent)
            .bind(stored)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(f.get(&p).await[0]["state"], wire);
    }
}
/// Фоновый агент: первым ребёнком вызова идёт результат запуска основного агента,
/// настоящее имя и модель субагента приходят с его собственными блоками позже.
async fn delegation_names_the_subagent_not_the_launch_result(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let call = f.block(e, 1, "tool_call", "args").await;
    let launch = f.block(e, 2, "tool_result", "launched").await;
    let inner = f.block(e, 3, "tool_call", "ls").await;
    let later = f.block(e, 4, "text", "answer").await;
    sqlx::query("update blocks set agent='orchestrator',model='opus-main' where block_id=any($1)")
        .bind(vec![call, launch])
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update blocks set summary='async_launched' where block_id=$1")
        .bind(launch)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "update blocks set agent='general-purpose',model='sonnet-sub' where block_id=any($1)",
    )
    .bind(vec![inner, later])
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("update blocks set parent_block_id=$2 where block_id=any($1)")
        .bind(vec![launch, inner, later])
        .bind(call)
        .execute(&f.pool)
        .await
        .unwrap();
    let r = f.get(&f.path("/delegation")).await;
    assert_eq!(
        r[0]["subagent"],
        json!({"name":"general-purpose","model":"sonnet-sub"})
    );
    sqlx::query("delete from blocks where block_id=any($1)")
        .bind(vec![inner, later])
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(f.get(&f.path("/delegation")).await[0]["subagent"].is_null());
}
async fn delegation_does_not_report_a_launch_as_a_finished_child(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let call = f.block(e, 1, "tool_call", "args").await;
    let result = f.block(e, 2, "tool_result", "launch").await;
    let path = f.path("/delegation");
    for (harness, tool, final_state) in [
        ("opencode", "subagent", "incomplete"),
        ("codex", "spawn_agent", "done"),
    ] {
        sqlx::query("update conversations set harness=$2 where id=$1")
            .bind(f.seed.conversation_id)
            .bind(harness)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update blocks set tool_name=$2 where block_id=$1")
            .bind(call)
            .bind(tool)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("update blocks set parent_block_id=null where block_id=$1")
            .bind(result)
            .execute(&f.pool)
            .await
            .unwrap();
        let initial = f.get(&path).await;
        assert_eq!(initial[0]["state"], "incomplete");
        assert!(initial[0]["finished_at"].is_null());
        for (summary, state) in [
            ("async_launched", "incomplete"),
            ("error", "failed"),
            ("", final_state),
        ] {
            sqlx::query("update blocks set parent_block_id=$2,summary=$3 where block_id=$1")
                .bind(result)
                .bind(call)
                .bind(summary)
                .execute(&f.pool)
                .await
                .unwrap();
            assert_eq!(f.get(&path).await[0]["state"], state);
        }
    }
}

async fn adopt(f: &Fixture, parent: Uuid, children: &[Uuid]) {
    sqlx::query("update blocks set parent_block_id=$2 where block_id=any($1)")
        .bind(children)
        .bind(parent)
        .execute(&f.pool)
        .await
        .unwrap();
}
async fn lane_pages_the_whole_subtree_newest_first_without_gaps(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let call = f.block(e, 1, "tool_call", "agent").await;
    let other = f.block(e, 2, "tool_call", "other agent").await;
    let mut lane = Vec::new();
    // Ветка старше окна ленты: шаги, их результаты и вложенный субагент с потомком.
    for n in 0..7 {
        let step = f.block(e, 10 + n * 10, "tool_call", "step").await;
        let result = f.block(e, 11 + n * 10, "tool_result", "out").await;
        adopt(&f, call, &[step]).await;
        adopt(&f, step, &[result]).await;
        lane.extend([step, result]);
    }
    let nested = f.block(e, 100, "tool_call", "nested").await;
    let deep = f.block(e, 101, "text", "deep").await;
    adopt(&f, call, &[nested]).await;
    adopt(&f, nested, &[deep]).await;
    lane.extend([nested, deep]);
    let alien = f.block(e, 50, "text", "other branch").await;
    adopt(&f, other, &[alien]).await;
    let mut before = None::<String>;
    let mut got: Vec<Uuid> = Vec::new();
    let mut pages = 0;
    loop {
        let p = f
            .get(&f.path(&format!(
                "/lanes/{call}?limit=4{}",
                before
                    .as_ref()
                    .map(|n| format!("&before={n}"))
                    .unwrap_or_default()
            )))
            .await;
        assert_eq!(p["root"]["id"], call.to_string());
        assert!(p["items"].as_array().unwrap().len() <= 4);
        let mut ids: Vec<Uuid> = p["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().parse().unwrap())
            .collect();
        ids.extend(got);
        got = ids;
        pages += 1;
        before = p["next_before"].as_str().map(str::to_owned);
        if before.is_none() {
            break;
        }
    }
    assert_eq!(pages, 4);
    assert_eq!(
        got, lane,
        "ascending order, nothing foreign, nothing missing"
    );
    assert!(!got.contains(&call) && !got.contains(&alien));
    let tail = f.get(&f.path(&format!("/lanes/{call}"))).await;
    assert_eq!(tail["items"].as_array().unwrap().len(), 16);
    assert!(tail["next_before"].is_null());
    assert_eq!(tail["items"][15]["id"], deep.to_string());
}
async fn lane_of_a_leaf_is_just_the_root_and_bad_requests_are_rejected(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let leaf = f.block(e, 1, "tool_call", "leaf").await;
    let p = f.get(&f.path(&format!("/lanes/{leaf}"))).await;
    assert_eq!(p["root"]["id"], leaf.to_string());
    assert_eq!(p["items"], json!([]));
    assert!(p["next_before"].is_null());
    for query in [
        "limit=0",
        "limit=201",
        "before=x",
        "before=1&after=2",
        "x=1",
    ] {
        let r = f
            .client
            .send(
                Method::GET,
                &f.path(&format!("/lanes/{leaf}?{query}")),
                None,
                None,
            )
            .await;
        assert_eq!(r.status.as_u16(), 400, "{query}");
    }
    let r = f
        .client
        .send(
            Method::GET,
            &f.path(&format!("/lanes/{}", Uuid::now_v7())),
            None,
            None,
        )
        .await;
    assert_eq!(r.status.as_u16(), 404);
}
async fn input_items_expose_the_idempotency_key_to_the_owner_only(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let i = f.input("owner-key").await;
    sqlx::query("update inputs set feed_seq=1 where id=$1")
        .bind(i.input_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let p = f.get(&f.path("/history")).await;
    assert_eq!(p["items"][0]["idempotency_key"], "owner-key");
    assert!(p["items"][0]["created_seq"].is_string());
    assert_eq!(p["items"][0]["feed_seq"], "1");
    let mut conn = f.pool.acquire().await.unwrap();
    assert!(
        history::page(
            &mut conn,
            Uuid::now_v7(),
            f.seed.conversation_id,
            history::HistoryCursor::Tail,
            100
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[sqlx::test(migrations = false)]
async fn legacy_input_and_block_keys_do_not_collide_after_migration(pool: PgPool) {
    let old = sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            // Всё, кроме проверяемой 0012: текущий код пишет старые строки до её применения.
            .filter(|m| m.version != 12)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let i = f.input("legacy").await;
    sqlx::query("update inputs set state='accepted',created_seq=-1,feed_seq=-1 where id=$1")
        .bind(i.input_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let b = f.block(e, -1, "text", "legacy").await;
    canterlot_hub::db::MIGRATOR.run(&f.pool).await.unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    let mut cursor = history::HistoryCursor::Tail;
    let mut seen = std::collections::BTreeSet::new();
    loop {
        let p = history::page(
            &mut conn,
            f.seed.owner_id,
            f.seed.conversation_id,
            cursor,
            1,
        )
        .await
        .unwrap()
        .unwrap();
        let p = serde_json::to_value(p).unwrap();
        for item in p["items"].as_array().unwrap() {
            assert!(seen.insert(item["id"].as_str().unwrap().parse::<Uuid>().unwrap()));
        }
        let Some(before) = p["next_before"].as_str() else {
            break;
        };
        cursor = history::HistoryCursor::Before(before.parse().unwrap());
    }
    assert_eq!(seen, std::collections::BTreeSet::from([i.input_id, b]));
}

/// Считает запросы, которые sqlx отправил базой, по его событиям журнала.
struct QueryCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl tracing::Subscriber for QueryCounter {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

// Страница истории читает элементы пачками по виду, а у вывода инструмента берёт только
// показываемые 4 КБ: число запросов не зависит от числа блоков.
async fn history_page_reads_items_in_batches(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let big = "строка вывода\n".repeat(20000);
    let mut tool = None;
    for n in 1..=40 {
        let (kind, text) = if n % 2 == 0 {
            ("tool_result", big.as_str())
        } else {
            ("text", "ответ")
        };
        let id = f.block(e, n * 2, kind, text).await;
        tool = tool.or((n % 2 == 0).then_some(id));
    }
    for n in 1..=5 {
        let i = f.input(&format!("i{n}")).await;
        sqlx::query("update inputs set feed_seq=$2,state='accepted' where id=$1")
            .bind(i.input_id)
            .bind(n * 2 + 1)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let streaming = f.block(e, 200, "text", "").await;
    sqlx::query("update blocks set state='streaming' where block_id=$1")
        .bind(streaming)
        .execute(&f.pool)
        .await
        .unwrap();
    for (seq, text) in [(1i64, "по"), (2, "ток")] {
        sqlx::query("insert into block_chunks(block_id,seq,text) values($1,$2,$3)")
            .bind(streaming)
            .bind(seq)
            .bind(text)
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut conn = f.pool.acquire().await.unwrap();
    let page = {
        let _guard =
            tracing::dispatcher::set_default(&tracing::Dispatch::new(QueryCounter(count.clone())));
        history::page(
            &mut conn,
            f.seed.owner_id,
            f.seed.conversation_id,
            history::HistoryCursor::Tail,
            100,
        )
        .await
        .unwrap()
        .unwrap()
    };
    let queries = count.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(page.items.len(), 46);
    assert!(queries <= 8, "{queries} queries for one page");
    let page = serde_json::to_value(&page).unwrap();
    let items = page["items"].as_array().unwrap();
    let tool = items
        .iter()
        .find(|item| item["id"] == tool.unwrap().to_string())
        .unwrap();
    assert_eq!(tool["content_truncated"], true);
    assert!(tool["content"].as_str().unwrap().len() <= 4096);
    assert!(big.starts_with(tool["content"].as_str().unwrap()));
    assert_eq!(tool["content_bytes"], big.len());
    assert_eq!(tool["line_count"], 20000);
    let last = items.last().unwrap();
    assert_eq!(
        (last["content"].as_str(), last["line_count"].as_i64()),
        (Some("поток"), Some(1))
    );
    assert_eq!(items[0]["content"], "ответ");
}

#[allow(clippy::too_many_arguments)]
async fn timed_block(
    f: &Fixture,
    execution: Uuid,
    run: Uuid,
    seq: i64,
    kind: &str,
    start_ms: i64,
    end_ms: i64,
    parent: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq,content,agent,model,input_command_id,parent_block_id,created_at,finished_at) values($1,$2,$3,$4,'final',1,$5,'x','orchestrator','opus',$6,$7,timestamptz '2026-10-27T10:00:00Z'+$8*interval '1 millisecond',timestamptz '2026-10-27T10:00:00Z'+$9*interval '1 millisecond')")
        .bind(id).bind(execution).bind(f.seed.conversation_id).bind(kind).bind(seq).bind(run).bind(parent).bind(start_ms as f64).bind(end_ms as f64).execute(&f.pool).await.unwrap();
    id
}
async fn run_speed_excludes_tool_time_in_the_middle_of_the_turn(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let i = f.input("speed").await;
    let cmd = i.command_id;
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,finished_at,duration_ms,exact) values($1,$2,$3,'claude','2026-10-27T10:00:00Z','2026-10-27T10:01:06Z',66000,true)").bind(cmd).bind(e).bind(f.seed.conversation_id).execute(&f.pool).await.unwrap();
    sqlx::query("insert into run_model_usage values($1,'opus','orchestrator',10,400,0,0)")
        .bind(cmd)
        .execute(&f.pool)
        .await
        .unwrap();
    // Генерация 1–3 с, инструмент до 63 с, ответ 63,5–65,5 с.
    timed_block(&f, e, cmd, 10, "reasoning", 1_000, 2_000, None).await;
    let call = timed_block(&f, e, cmd, 11, "tool_call", 2_000, 3_000, None).await;
    timed_block(&f, e, cmd, 12, "tool_result", 63_000, 63_000, Some(call)).await;
    timed_block(&f, e, cmd, 13, "text", 63_500, 65_500, None).await;
    let p = f.path(&format!("/runs/{cmd}"));
    let r = f.get(&p).await;
    assert_eq!(r["speed"][0]["model"], "opus");
    assert_eq!(r["speed"][0]["output_tokens"], 400);
    assert_eq!(r["speed"][0]["generation_ms"], 4000);
    assert_eq!(r["speed"][0]["tokens_per_second"], 100.0);
    assert_eq!(r["speed"][0]["first_token_ms"], 750);
    // Codex прячет рассуждения: числа нет вовсе.
    sqlx::query("update runs set provider='codex' where input_command_id=$1")
        .bind(cmd)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(f.get(&p).await["speed"], json!([]));
}

/// Происхождение основного текста хранится при блоке: старая строка без признака
/// остаётся неподтверждённой, а история отдаёт только сохранённое значение.
async fn text_provenance_is_read_from_the_stored_flag(pool: PgPool) {
    let f = Fixture::new(pool).await;
    let e = f.execution().await;
    let old = f.block(e, 1, "text", "старый ответ").await;
    let proven = Uuid::now_v7();
    sqlx::query("insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq,content,agent,model,main_assistant_text) values($1,$2,$3,'text','final',1,2,$4,'main','small',true)")
        .bind(proven)
        .bind(e)
        .bind(f.seed.conversation_id)
        .bind("подтверждённый ответ")
        .execute(&f.pool)
        .await
        .unwrap();
    let p = f.get(&f.path("/history")).await;
    let flag = |id: Uuid| {
        p["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id.to_string())
            .and_then(|item| item["main_assistant_text"].as_bool())
            .unwrap_or_else(|| panic!("block {id} in history"))
    };
    assert!(!flag(old));
    assert!(flag(proven));
}

/// Страницы истории без дыр и дублей, ввод посреди хода, длинный вывод инструмента,
/// смещения UTF-8, время элементов, чужой разговор, идентификатор хода.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn timeline_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        history_pages_by_seq_without_gaps_or_duplicates,
        history_after_pages_forward_without_gaps,
        input_queued_during_a_turn_appears_after_that_turn_in_history,
        closed_block_size_and_lines_come_from_stored_columns,
        long_tool_output_is_truncated_in_history_and_paged_by_the_block_endpoint,
        block_offsets_are_utf8_bytes_on_char_boundaries,
        timeline_items_carry_created_at_and_tool_blocks_started_and_finished_at,
        foreign_conversation_reads_are_not_found,
        run_id_equals_input_command_id,
        text_provenance_is_read_from_the_stored_flag,
    );
}

/// Сведения о ходе, дерево делегирования и полоса поддерева, ключ ввода только
/// владельцу, чтение пачками, скорость без времени инструментов.
/// Перед каждым случаем база возвращается к снимку пустой базы.
#[tokio::test]
async fn run_and_delegation_cases() {
    let pool = canterlot_hub::testkit::db().await;
    Snapshot::take(&pool).await;
    run_cases!(pool.clone(), before = restore;
        run_info_lists_usage_parts_and_overlap_note,
        run_info_context_normalizes_zero_and_unknown_window,
        delegation_tree_lists_subagent_calls_with_state_name_model_and_task,
        delegation_names_the_subagent_not_the_launch_result,
        delegation_does_not_report_a_launch_as_a_finished_child,
        lane_pages_the_whole_subtree_newest_first_without_gaps,
        lane_of_a_leaf_is_just_the_root_and_bad_requests_are_rejected,
        input_items_expose_the_idempotency_key_to_the_owner_only,
        history_page_reads_items_in_batches,
        run_speed_excludes_tool_time_in_the_middle_of_the_turn,
    );
}
