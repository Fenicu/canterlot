use axum::http::Method;
use canterlot_hub::{
    executions,
    http::{self, AppState},
    session::{
        CAPABILITY_CLAUDE_HISTORIES_V1, CAPABILITY_WORKDIR_SUGGEST_V1, MAX_SUGGESTS_PER_MACHINE,
        Registry,
    },
    testkit::{self, TestClient},
};
use canterlot_proto::worker::v1::{
    ClaudeHistories, ClaudeHistory, SuggestWorkdirs, WorkdirSuggestions, control_down,
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

use crate::support::cases::{Snapshot, run_cases};

struct Fixture {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    registry: canterlot_hub::session::Registry,
    _leases: Vec<canterlot_hub::session::TestLease>,
    snapshot: Option<Snapshot>,
    _dir: tempfile::TempDir,
}
impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let registry = deps.registry.clone();
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name,availability) values($1,$2,'Машина','available')").bind(machine).bind(owner).execute(&pool).await.unwrap();
        testkit::seed_catalog(&pool, machine).await;
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        let mut this = Self {
            pool,
            client,
            owner,
            machine,
            registry,
            _leases: Vec::new(),
            snapshot: None,
            _dir: dir,
        };
        // Машина пилота по умолчанию знает снимок инструкций (план 2c, задача 3).
        this.caps(&["pilot_v1", "instructions_v1"]);
        this.snapshot = Some(Snapshot::take(&this.pool).await);
        this
    }

    /// Перед случаем таблицы: база как после `new`, машина снова с прежними способностями.
    async fn reset(&mut self) {
        if let Some(snapshot) = &self.snapshot {
            snapshot.restore(&self.pool).await;
        }
        self.caps(&["pilot_v1", "instructions_v1"]);
    }

    fn caps(&mut self, capabilities: &[&str]) {
        self._leases.clear();
        let lease = self.registry.connect_for_tests(
            self.machine,
            &capabilities
                .iter()
                .map(|c| (*c).to_owned())
                .collect::<Vec<_>>(),
        );
        self._leases.push(lease);
    }

    fn body_with_profile(&self, profile: &str) -> Value {
        let mut body = self.body();
        body["instruction_profile"] = json!(profile);
        body
    }

    async fn patch_settings(&self, id: Uuid, body: Value) -> Value {
        self.request(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}/settings"),
            Some(body),
            200,
        )
        .await
    }

    async fn create_preset(&mut self, title: &str, text: &str) -> Value {
        let r = self
            .client
            .send(
                Method::POST,
                "/api/v1/presets",
                Some(&Uuid::now_v7().to_string()),
                Some(json!({"title": title, "text": text})),
            )
            .await;
        assert_eq!(
            r.status.as_u16(),
            201,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        r.json()
    }
    fn body(&self) -> Value {
        json!({"machine_id":self.machine,"harness":"synthetic","workdir":"/tmp/w","model":"synthetic-small","effort":"high"})
    }
    /// Каталог OpenCode на машине: модели, которые воркер отобрал настройкой.
    async fn opencode_catalog(&self, models: Value) {
        sqlx::query(
            "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
             values($1,'opencode','opencode','OpenCode',$2,$3)
             on conflict (machine_id,harness) do update set models=excluded.models,permission_modes=excluded.permission_modes",
        )
        .bind(self.machine)
        .bind(json!(["bypass"]))
        .bind(models)
        .execute(&self.pool)
        .await
        .unwrap();
    }
    fn opencode_body(&self, model: &str) -> Value {
        json!({"machine_id":self.machine,"harness":"opencode","workdir":"/tmp/w","model":model,"effort":"high"})
    }
    async fn request(&self, method: Method, path: &str, body: Option<Value>, status: u16) -> Value {
        let r = self
            .client
            .send(method, path, Some(&Uuid::now_v7().to_string()), body)
            .await;
        assert_eq!(
            r.status.as_u16(),
            status,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(r.headers["cache-control"], "no-store");
        if r.body.is_empty() {
            Value::Null
        } else {
            r.json()
        }
    }
    async fn create(&self, patch: Value) -> Uuid {
        let mut body = self.body();
        for (k, v) in patch.as_object().unwrap() {
            body[k] = v.clone();
        }
        let r = self
            .request(Method::POST, "/api/v1/conversations", Some(body), 201)
            .await;
        r["conversation_id"].as_str().unwrap().parse().unwrap()
    }
    async fn get(&self, id: Uuid) -> Value {
        self.request(
            Method::GET,
            &format!("/api/v1/conversations/{id}"),
            None,
            200,
        )
        .await
    }
    async fn patch(&self, id: Uuid, body: Value) -> Value {
        self.request(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}"),
            Some(body),
            200,
        )
        .await
    }
    async fn list(&self, query: &str) -> Value {
        self.request(
            Method::GET,
            &format!("/api/v1/conversations{query}"),
            None,
            200,
        )
        .await
    }
    async fn group(&self, name: &str) -> Uuid {
        self.request(
            Method::POST,
            "/api/v1/groups",
            Some(json!({"name":name})),
            201,
        )
        .await["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap()
    }
    async fn events(&self, kind: &str) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload from events where scope=$1 and kind=$2 order by scope_seq",
        )
        .bind(format!("owner:{}:conversations", self.owner))
        .bind(kind)
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }
}

async fn create_validates_against_machine_catalog_with_distinct_codes(f: &mut Fixture) {
    for (field, value, code) in [
        ("machine_id", json!(Uuid::now_v7()), "machine_not_found"),
        ("harness", json!("missing"), "harness_unknown"),
        ("model", json!("missing"), "model_unknown"),
        ("effort", json!("missing"), "effort_not_allowed"),
        (
            "permission_mode",
            json!("missing"),
            "permission_mode_unknown",
        ),
        ("instruction_profile", json!("missing"), "profile_unknown"),
        ("workdir", json!("/etc"), "workdir_not_allowed"),
        ("group_ids", json!([Uuid::now_v7()]), "group_not_found"),
    ] {
        let mut b = f.body();
        b[field] = value;
        let r = f
            .client
            .send(
                Method::POST,
                "/api/v1/conversations",
                Some("validation"),
                Some(b),
            )
            .await;
        assert!(r.status.is_client_error());
        assert_eq!(r.json::<Value>()["error"]["code"], code);
    }
    sqlx::query("update machines set capabilities='{}' where id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    let r = f
        .request(Method::POST, "/api/v1/conversations", Some(f.body()), 409)
        .await;
    assert_eq!(r["error"]["code"], "capability_missing");
    testkit::seed_catalog(&f.pool, f.machine).await;
    sqlx::query("update machines set availability='unavailable' where id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut b = f.body();
    b["start"] = json!(true);
    assert_eq!(
        f.request(Method::POST, "/api/v1/conversations", Some(b), 409)
            .await["error"]["code"],
        "machine_unavailable"
    );
    f.create(json!({})).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from idempotency_keys where key='validation'"
        )
        .fetch_one(&f.pool)
        .await
        .unwrap(),
        0
    );
}
async fn opencode_start_outside_the_machine_catalog_is_refused(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    let before: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let refused = f
        .request(
            Method::POST,
            "/api/v1/conversations",
            Some(f.opencode_body("opencode-go/outside")),
            409,
        )
        .await;
    assert_eq!(refused["error"]["code"], "model_not_in_catalog");
    assert_eq!(refused["error"]["details"]["model"], "opencode-go/outside");
    assert_eq!(
        refused["error"]["details"]["machine"],
        f.machine.to_string()
    );
    let after: i64 = sqlx::query_scalar("select count(*) from conversations")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(after, before, "отказ ничего не создаёт");
}

async fn opencode_start_inside_the_machine_catalog_works(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    f.request(
        Method::POST,
        "/api/v1/conversations",
        Some(f.opencode_body("opencode-go/known")),
        201,
    )
    .await;
}

async fn opencode_start_with_no_catalog_is_not_blocked(f: &mut Fixture) {
    f.opencode_catalog(json!([])).await;
    f.request(
        Method::POST,
        "/api/v1/conversations",
        Some(f.opencode_body("opencode-go/never-reported")),
        201,
    )
    .await;
}

async fn opencode_model_switch_outside_the_catalog_is_refused(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    let id = f
        .create(json!({"harness":"opencode","model":"opencode-go/known"}))
        .await;
    let refused = f
        .request(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}/settings"),
            Some(json!({"model":"opencode-go/outside"})),
            409,
        )
        .await;
    assert_eq!(refused["error"]["code"], "model_not_in_catalog");
    assert_eq!(refused["error"]["details"]["model"], "opencode-go/outside");
}

async fn opencode_settings_change_works_after_the_model_left_the_catalog(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    let id = f
        .create(json!({"harness":"opencode","model":"opencode-go/known"}))
        .await;
    f.opencode_catalog(json!([opencode_model("opencode-go/other")]))
        .await;
    // Смена не модели: действующая модель вне каталога не мешает.
    let changed = f
        .patch_settings(id, json!({"permission_mode":"bypass"}))
        .await;
    assert_eq!(changed["effective"]["permission_mode"], "bypass");
}

async fn opencode_resume_after_the_model_left_the_catalog_works(f: &mut Fixture) {
    use canterlot_hub::executions;
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    let id = f
        .create(json!({"harness":"opencode","model":"opencode-go/known","start":true}))
        .await;
    f.opencode_catalog(json!([opencode_model("opencode-go/other")]))
        .await;
    sqlx::query("update executions set state='stopped',native_conversation_id='native-test' where conversation_id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    testkit::seed_recorded_turn(&f.pool, id).await;
    let mut tx = f.pool.begin().await.unwrap();
    executions::start_in_tx(&mut tx, f.owner, id, Uuid::now_v7())
        .await
        .unwrap();
    tx.rollback().await.unwrap();
}

fn opencode_model(id: &str) -> Value {
    json!({"id": id, "title": id, "efforts": ["low", "high"]})
}
/// Пометка воркера: вход `opencode-go` на машине потерян.
async fn mark_opencode_lost(f: &mut Fixture) {
    sqlx::query(
        "update machine_harnesses set auth_required=$2
          where machine_id=$1 and harness='opencode'",
    )
    .bind(f.machine)
    .bind(json!([{"provider": "opencode-go", "reason": ""}]))
    .execute(&f.pool)
    .await
    .unwrap();
}

async fn opencode_create_on_a_lost_sign_in_is_refused(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    mark_opencode_lost(f).await;
    let refused = f
        .request(
            Method::POST,
            "/api/v1/conversations",
            Some(f.opencode_body("opencode-go/known")),
            409,
        )
        .await;
    assert_eq!(refused["error"]["code"], "harness_auth_required");
    // Другой провайдер той же машины пометкой не задет.
    f.request(Method::POST, "/api/v1/conversations", Some(f.body()), 201)
        .await;
}

async fn opencode_resume_on_a_lost_sign_in_is_refused(f: &mut Fixture) {
    f.opencode_catalog(json!([opencode_model("opencode-go/known")]))
        .await;
    let id = f
        .create(json!({"harness":"opencode","model":"opencode-go/known"}))
        .await;
    mark_opencode_lost(f).await;
    let refused = f
        .request(
            Method::POST,
            &format!("/api/v1/conversations/{id}/resume"),
            Some(json!({"continue_queue":false})),
            409,
        )
        .await;
    assert_eq!(refused["error"]["code"], "harness_auth_required");
    let refused = f
        .request(
            Method::POST,
            &format!("/api/v1/conversations/{id}/executions"),
            None,
            409,
        )
        .await;
    assert_eq!(refused["error"]["code"], "harness_auth_required");
}

async fn create_is_idempotent_by_key(f: &mut Fixture) {
    let a = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some("create"),
            Some(f.body()),
        )
        .await;
    let b = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some("create"),
            Some(f.body()),
        )
        .await;
    assert_eq!(a.status, 201);
    assert_eq!(a.body, b.body);
    let mut changed = f.body();
    changed["title"] = json!("Другая");
    let c = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some("create"),
            Some(changed),
        )
        .await;
    assert_eq!(c.status, 409);
    assert_eq!(c.json::<Value>()["error"]["code"], "idempotency_conflict");
    assert_eq!(f.list("").await["items"].as_array().unwrap().len(), 1);
    assert_eq!(f.events("conversation_created").await.len(), 1);
}
async fn create_with_start_queues_start_execution_with_settings(f: &mut Fixture) {
    let id = f
        .create(json!({"start":true,"permission_mode":"bypass"}))
        .await;
    let payload: Value = sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    for (k, v) in [
        ("model", json!("synthetic-small")),
        ("effort", json!("high")),
        ("permission_mode", json!("bypass")),
    ] {
        assert_eq!(payload[k], v);
    }
    assert!(payload.get("instruction_profile").is_none());
    assert_eq!(payload["instructions"]["mode"], "clean");
    assert!(payload.get("capabilities").is_none());
    assert!(!f.get(id).await["execution"].is_null());
    let created = f.events("conversation_created").await;
    assert_eq!(created[0]["model"], "synthetic-small");
    assert_eq!(created[0]["counts"]["all"], 1);
}
async fn new_conversation_has_queue_state_and_no_live_execution_hold(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    let hold: Value =
        sqlx::query_scalar("select hold_reasons from queue_state where conversation_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(hold, json!([{"reason":"no_live_execution"}]));
    let d = f.get(id).await;
    assert_eq!(d["activity"]["state"], "idle");
    assert!(d["execution"].is_null());
    assert_eq!(d["settings"]["effective"]["permission_mode"], "bypass");
}
async fn new_conversation_defaults_to_bypass_and_keeps_an_explicit_choice(f: &mut Fixture) {
    let default = f.create(json!({})).await;
    assert_eq!(f.get(default).await["permission_mode"], "bypass");
    sqlx::query("update machine_harnesses set permission_modes='[\"owner\",\"bypass\"]'")
        .execute(&f.pool)
        .await
        .unwrap();
    let chosen = f.create(json!({"permission_mode":"owner"})).await;
    assert_eq!(f.get(chosen).await["permission_mode"], "owner");
}
async fn session_without_a_chosen_mode_starts_as_owner_and_keeps_its_stored_value(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    sqlx::query("update conversations set permission_mode='' where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    f.request(
        Method::POST,
        &format!("/api/v1/conversations/{id}/executions"),
        None,
        201,
    )
    .await;
    let payload: Value = sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["permission_mode"], "owner");
    let stored: String =
        sqlx::query_scalar("select permission_mode from conversations where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(stored, "");
}
async fn pin_color_archive_title_roundtrip_and_emit_list_events(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    let d = f
        .patch(id, json!({"title":"Название","color":"teal","pinned":true}))
        .await;
    assert_eq!(d["title"], "Название");
    assert_eq!(d["title_source"], "user");
    assert_eq!(d["color"], "teal");
    assert_eq!(d["pinned"], true);
    f.patch(id, json!({"color":null,"archived":true})).await;
    assert_eq!(f.get(id).await["color"], Value::Null);
    assert_eq!(f.get(id).await["archived"], true);
    f.patch(id, json!({"archived":false,"pinned":false})).await;
    assert_eq!(f.events("conversation_updated").await.len(), 3);
}
async fn conversation_updated_carries_attributes_and_counts_and_never_volatile_fields(
    f: &mut Fixture,
) {
    let id = f.create(json!({})).await;
    f.patch(id, json!({"title":"Ручное"})).await;
    let p = &f.events("conversation_updated").await[0];
    assert_eq!(p["id"], id.to_string());
    assert_eq!(p["title"], "Ручное");
    assert_eq!(p["counts"]["all"], 1);
    for k in [
        "activity",
        "unread_count",
        "queue",
        "crunch",
        "last_activity_at",
        "model",
        "effort",
        "permission_mode",
        "settings",
    ] {
        assert!(p.get(k).is_none(), "{k}");
    }
    let chat: Value = sqlx::query_scalar(
        "select payload from events where scope=$1 and kind='conversation_updated'",
    )
    .bind(format!("conversation:{id}"))
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(*p, chat);
}
async fn archived_conversations_leave_default_list_and_appear_in_archive(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    f.patch(id, json!({"pinned":true,"archived":true})).await;
    assert!(f.list("").await["items"].as_array().unwrap().is_empty());
    assert!(
        f.list("?filter=pinned").await["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let archived = f.list("?filter=archived").await;
    assert_eq!(archived["items"][0]["id"], id.to_string());
    assert_eq!(archived["counts"]["archived"], 1);
    assert_eq!(archived["counts"]["all"], 0);
}
async fn archiving_with_active_crunch_or_schedule_answers_409_unless_forced(f: &mut Fixture) {
    let id = f.create(json!({"crunch":{"enabled":true}})).await;
    f.request(Method::POST,&format!("/api/v1/conversations/{id}/scheduled"),Some(json!({"run_at":Utc::now()+TimeDelta::hours(1),"content":[{"type":"text","text":"scheduled"}]})),201).await;
    let path = format!("/api/v1/conversations/{id}");
    let r = f
        .request(Method::PATCH, &path, Some(json!({"archived":true})), 409)
        .await;
    assert_eq!(r["error"]["code"], "archive_active");
    assert_eq!(
        r["error"]["details"]["reasons"],
        json!(["crunch", "scheduled"])
    );
    let d = f.patch(id, json!({"archived":true,"force":true})).await;
    assert_eq!(d["archived"], true);
    assert_eq!(d["crunch"]["enabled"], false);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from scheduled_jobs where state='pending'")
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        0
    );
    assert_eq!(sqlx::query_scalar::<_,i64>("select count(*) from events where scope=$1 and kind='scheduled_changed' and payload->>'state'='cancelled'").bind(format!("conversation:{id}")).fetch_one(&f.pool).await.unwrap(),1);
}

async fn set_phase(f: &Fixture, id: Uuid, phase: &str) {
    sqlx::query("update executions set state='running',phase=$2 where conversation_id=$1")
        .bind(id)
        .bind(phase)
        .execute(&f.pool)
        .await
        .unwrap();
}

async fn archive_refusal(f: &Fixture, id: Uuid) -> Value {
    let path = format!("/api/v1/conversations/{id}");
    let r = f
        .request(Method::PATCH, &path, Some(json!({"archived":true})), 409)
        .await;
    assert_eq!(r["error"]["code"], "archive_active");
    r["error"]["details"]["reasons"].clone()
}

async fn idle_process_archives_without_a_warning_and_stays_alive(f: &mut Fixture) {
    let id = f.create(json!({"start":true})).await;
    set_phase(f, id, "awaiting_input").await;
    let archived = f.patch(id, json!({"archived":true})).await;
    assert_eq!(archived["archived"], true);
    let state: String = sqlx::query_scalar("select state from executions where conversation_id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "running");
}

async fn a_turn_in_progress_still_asks_before_archiving(f: &mut Fixture) {
    for phase in [
        "generating",
        "running_tool",
        "context_maintenance",
        "awaiting_permission",
        "awaiting_answer",
    ] {
        let id = f.create(json!({"start":true})).await;
        set_phase(f, id, phase).await;
        assert_eq!(
            archive_refusal(f, id).await,
            json!(["live_execution"]),
            "{phase}"
        );
        f.patch(id, json!({"archived":true,"force":true})).await;
    }
    let held = f.create(json!({"start":true})).await;
    set_phase(f, held, "awaiting_input").await;
    sqlx::query(
        "update queue_state set run_slot='running',run_slot_input_id=$2 where conversation_id=$1",
    )
    .bind(held)
    .bind(Uuid::now_v7())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(archive_refusal(f, held).await, json!(["live_execution"]));
    let asked = f.create(json!({"start":true})).await;
    set_phase(f, asked, "awaiting_input").await;
    sqlx::query(
        "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload)
         select $1,$2,e.id,e.generation,'question','archive','open','{}' from executions e where e.conversation_id=$2",
    )
    .bind(Uuid::now_v7())
    .bind(asked)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(archive_refusal(f, asked).await, json!(["live_execution"]));
}

async fn the_lost_owner_is_no_turn_and_a_repeated_archive_answers_the_same(f: &mut Fixture) {
    let id = f.create(json!({"start":true})).await;
    sqlx::query(
        "update executions set state='owner_lost',phase='generating' where conversation_id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    let path = format!("/api/v1/conversations/{id}");
    let key = Uuid::now_v7().to_string();
    let body = json!({"archived":true});
    let first = f
        .client
        .send(Method::PATCH, &path, Some(&key), Some(body.clone()))
        .await;
    let second = f
        .client
        .send(Method::PATCH, &path, Some(&key), Some(body))
        .await;
    assert_eq!(first.status.as_u16(), 200);
    assert_eq!(second.status.as_u16(), 200);
    assert_eq!(first.body, second.body);
}
async fn title_search_is_case_insensitive_and_escapes_like_wildcards(f: &mut Fixture) {
    for title in ["Ёлка", "Сборка", "100%_done\\", "100xxdone"] {
        f.create(json!({"title":title})).await;
    }
    for (query, title) in [
        ("%D1%91%D0%BB%D0%BA%D0%B0", "Ёлка"),
        ("%D1%81%D0%B1%D0%BE%D1%80%D0%BA%D0%B0", "Сборка"),
        ("%25%5F", "100%_done\\"),
        ("%5C", "100%_done\\"),
    ] {
        let p = f.list(&format!("?q={query}")).await;
        assert_eq!(p["items"].as_array().unwrap().len(), 1);
        assert_eq!(p["items"][0]["title"], title);
    }
}
async fn groups_are_many_to_many_and_counted(f: &mut Fixture) {
    let a = f.group("А").await;
    let b = f.group("Б").await;
    let id = f.create(json!({"group_ids":[a,b]})).await;
    f.create(json!({"group_ids":[a]})).await;
    assert_eq!(f.get(id).await["groups"], json!([a, b]));
    let page = f.list(&format!("?filter=group:{a}")).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let counts = page["counts"]["groups"].as_array().unwrap();
    assert_eq!(
        counts.iter().find(|c| c["id"] == a.to_string()).unwrap()["count"],
        2
    );
    f.request(
        Method::PUT,
        &format!("/api/v1/conversations/{id}/groups"),
        Some(json!({"group_ids":[b]})),
        200,
    )
    .await;
    assert_eq!(
        f.list(&format!("?filter=group:{a}")).await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
async fn group_names_are_unique_case_insensitively(f: &mut Fixture) {
    let a = f.group("Ёлка").await;
    let b = f.group("Другая").await;
    let r = f
        .request(
            Method::POST,
            "/api/v1/groups",
            Some(json!({"name":"ёлка"})),
            409,
        )
        .await;
    assert_eq!(r["error"]["code"], "group_name_taken");
    f.request(
        Method::PATCH,
        &format!("/api/v1/groups/{b}"),
        Some(json!({"name":"ёлка"})),
        409,
    )
    .await;
    f.request(
        Method::PATCH,
        &format!("/api/v1/groups/{a}"),
        Some(json!({"name":"Сборка","position":2})),
        200,
    )
    .await;
    let groups = f.request(Method::GET, "/api/v1/groups", None, 200).await;
    assert_eq!(groups[1]["name"], "Сборка");
    f.request(
        Method::POST,
        "/api/v1/groups",
        Some(json!({"name":""})),
        400,
    )
    .await;
}
async fn group_icon_is_set_on_create_changed_by_patch_and_checked(f: &mut Fixture) {
    let pool = f.pool.clone();
    let work = f
        .request(
            Method::POST,
            "/api/v1/groups",
            Some(json!({"name":"Работа","icon":"briefcase"})),
            201,
        )
        .await;
    assert_eq!(work["icon"], "briefcase");
    let plain = f.group("Без значка").await;
    let groups = f.request(Method::GET, "/api/v1/groups", None, 200).await;
    assert_eq!(groups[1]["id"], plain.to_string());
    assert_eq!(groups[1]["icon"], Value::Null);
    let id = work["id"].as_str().unwrap();
    let patched = f
        .request(
            Method::PATCH,
            &format!("/api/v1/groups/{id}"),
            Some(json!({"icon":"home"})),
            200,
        )
        .await;
    assert_eq!(patched["icon"], "home");
    assert_eq!(patched["name"], "Работа");
    // Без поля значок прежний, `null` возвращает папку по умолчанию.
    let renamed = f
        .request(
            Method::PATCH,
            &format!("/api/v1/groups/{id}"),
            Some(json!({"name":"Дом"})),
            200,
        )
        .await;
    assert_eq!(renamed["icon"], "home");
    let cleared = f
        .request(
            Method::PATCH,
            &format!("/api/v1/groups/{id}"),
            Some(json!({"icon":null})),
            200,
        )
        .await;
    assert_eq!(cleared["icon"], Value::Null);
    let changed = f.events("group_changed").await;
    assert_eq!(changed.last().unwrap()["group"]["icon"], Value::Null);
    assert_eq!(changed[changed.len() - 2]["group"]["icon"], "home");
    for body in [
        json!({"name":"Череп","icon":"skull"}),
        json!({"name":"Число","icon":7}),
    ] {
        f.request(Method::POST, "/api/v1/groups", Some(body), 400)
            .await;
    }
    f.request(
        Method::PATCH,
        &format!("/api/v1/groups/{id}"),
        Some(json!({"icon":"Folder"})),
        400,
    )
    .await;
    let check = sqlx::query("update conversation_groups set icon='skull' where id=$1")
        .bind(plain)
        .execute(&pool)
        .await
        .unwrap_err();
    assert!(
        check.to_string().contains("conversation_groups_icon"),
        "{check}"
    );
}
async fn deleting_a_group_keeps_its_conversations(f: &mut Fixture) {
    let g = f.group("Группа").await;
    let id = f.create(json!({"group_ids":[g]})).await;
    f.request(Method::DELETE, &format!("/api/v1/groups/{g}"), None, 204)
        .await;
    assert_eq!(f.get(id).await["groups"], json!([]));
    assert_eq!(f.list("").await["counts"]["all"], 1);
}
async fn group_deletion_emits_conversation_updated_for_former_members_with_counts(f: &mut Fixture) {
    let g = f.group("Группа").await;
    let ids = vec![
        f.create(json!({"group_ids":[g]})).await,
        f.create(json!({"group_ids":[g]})).await,
    ];
    f.request(Method::DELETE, &format!("/api/v1/groups/{g}"), None, 204)
        .await;
    let events = f.events("conversation_updated").await;
    assert_eq!(events.len(), 2);
    for (e, id) in events.iter().zip(ids) {
        assert_eq!(e["id"], id.to_string());
        assert_eq!(e["groups"], json!([]));
        assert_eq!(e["counts"]["groups"], json!([]));
        assert_eq!(e["counts"]["all"], 2);
    }
    assert_eq!(
        f.events("group_changed").await.last().unwrap()["counts"]["all"],
        2
    );
}
async fn list_pages_by_cursor_without_gaps(f: &mut Fixture) {
    let mut ids = Vec::new();
    for i in 0..9 {
        let id = f.create(json!({})).await;
        ids.push(id);
        sqlx::query("update conversations set last_activity_at=clock_timestamp()+$2 * interval '1 second' where id=$1").bind(id).bind(i).execute(&f.pool).await.unwrap();
    }
    let first = f.list("?limit=3").await;
    let mut seen: Vec<String> = first["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_owned())
        .collect();
    sqlx::query(
        "update conversations set last_activity_at=clock_timestamp()-interval '1 day' where id=$1",
    )
    .bind(seen[0].parse::<Uuid>().unwrap())
    .execute(&f.pool)
    .await
    .unwrap();
    let mut cursor = first["next_cursor"].as_str().map(str::to_owned);
    while let Some(c) = cursor {
        let p = f.list(&format!("?limit=3&cursor={c}")).await;
        for item in p["items"].as_array().unwrap() {
            let id = item["id"].as_str().unwrap().to_owned();
            assert!(!seen.contains(&id));
            seen.push(id);
        }
        cursor = p["next_cursor"].as_str().map(str::to_owned);
    }
    assert_eq!(seen.len(), ids.len());
}
async fn list_item_machine_is_id_and_name_only(f: &mut Fixture) {
    f.create(json!({})).await;
    let m = f.list("").await["items"][0]["machine"].clone();
    assert_eq!(m, json!({"id":f.machine,"name":"Машина"}));
}
async fn list_item_carries_working_time_without_owner_waits(f: &mut Fixture) {
    let pool = f.pool.clone();
    let id = f.create(json!({})).await;
    let execution = executions::start(&pool, f.owner, id, Uuid::now_v7())
        .await
        .unwrap();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
    )
    .bind(command)
    .bind(f.machine)
    .bind(id)
    .bind(execution.execution_id)
    .bind(execution.generation)
    .execute(&pool)
    .await
    .unwrap();
    let finished = Utc::now();
    let started = finished - TimeDelta::minutes(10);
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at,duration_ms)
         values($1,$2,$3,$4,$5,600000)",
    )
    .bind(command)
    .bind(execution.execution_id)
    .bind(id)
    .bind(started)
    .bind(finished)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload,created_at,updated_at)
         values($1,$2,$3,$4,'permission','wait:1','decision_applied','{}',$5,$6)",
    )
    .bind(Uuid::now_v7())
    .bind(id)
    .bind(execution.execution_id)
    .bind(execution.generation)
    .bind(started + TimeDelta::minutes(1))
    .bind(started + TimeDelta::minutes(6))
    .execute(&pool)
    .await
    .unwrap();

    let page = f.list("").await;
    let item = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id.to_string())
        .expect("created conversation is listed");
    assert_eq!(item["working_ms"], json!(300_000));
}

async fn list_item_merges_overlapping_owner_waits(f: &mut Fixture) {
    let pool = f.pool.clone();
    let id = f.create(json!({})).await;
    let execution = executions::start(&pool, f.owner, id, Uuid::now_v7())
        .await
        .unwrap();
    let command = Uuid::now_v7();
    sqlx::query(
        "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state)
         values($1,$2,$3,$4,$5,'deliver_input','{}','completed')",
    )
    .bind(command)
    .bind(f.machine)
    .bind(id)
    .bind(execution.execution_id)
    .bind(execution.generation)
    .execute(&pool)
    .await
    .unwrap();
    let finished = Utc::now();
    let started = finished - TimeDelta::minutes(10);
    sqlx::query(
        "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at,duration_ms)
         values($1,$2,$3,$4,$5,600000)",
    )
    .bind(command)
    .bind(execution.execution_id)
    .bind(id)
    .bind(started)
    .bind(finished)
    .execute(&pool)
    .await
    .unwrap();
    // Два пересекающихся ожидания: 1..6 и 4..8 минут. Сумма времён — 9 минут,
    // объединение — 7, поэтому рабочих остаётся 3 минуты, а не одна.
    for (from, to) in [(1, 6), (4, 8)] {
        sqlx::query(
            "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload,created_at,updated_at)
             values($1,$2,$3,$4,'permission',$5,'decision_applied','{}',$6,$7)",
        )
        .bind(Uuid::now_v7())
        .bind(id)
        .bind(execution.execution_id)
        .bind(execution.generation)
        .bind(format!("wait:{from}"))
        .bind(started + TimeDelta::minutes(from))
        .bind(started + TimeDelta::minutes(to))
        .execute(&pool)
        .await
        .unwrap();
    }

    let page = f.list("").await;
    let item = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id.to_string())
        .expect("created conversation is listed");
    assert_eq!(item["working_ms"], json!(180_000));
}

async fn foreign_conversation_ids_are_not_found(f: &mut Fixture) {
    let foreign = testkit::seed(&f.pool).await;
    let g = Uuid::now_v7();
    sqlx::query("insert into conversation_groups(id,owner_id,name) values($1,$2,'Чужая')")
        .bind(g)
        .bind(foreign.owner_id)
        .execute(&f.pool)
        .await
        .unwrap();
    for (method, suffix, body) in [
        (Method::GET, "", None),
        (Method::PATCH, "", Some(json!({"title":"чужая"}))),
        (Method::PUT, "/groups", Some(json!({"group_ids":[]}))),
        (Method::PUT, "/crunch", Some(json!({"enabled":true}))),
        (Method::POST, "/read", Some(json!({"seq":"100"}))),
        (Method::GET, "/scheduled", None),
        (
            Method::POST,
            "/scheduled",
            Some(
                json!({"run_at":Utc::now()+TimeDelta::hours(1),"content":[{"type":"text","text":"foreign"}]}),
            ),
        ),
    ] {
        let r = f
            .request(
                method,
                &format!("/api/v1/conversations/{}{suffix}", foreign.conversation_id),
                body,
                404,
            )
            .await;
        assert_eq!(r["error"]["code"], "not_found");
    }
    for path in [
        format!("/api/v1/machines/{}", foreign.machine_id),
        format!("/api/v1/machines/{}/workdirs/recent", foreign.machine_id),
        format!(
            "/api/v1/machines/{}/workdirs/suggest?path=/tmp",
            foreign.machine_id
        ),
    ] {
        f.request(Method::GET, &path, None, 404).await;
    }
    for (method, body) in [
        (Method::PATCH, Some(json!({"name":"другая"}))),
        (Method::DELETE, None),
    ] {
        f.request(method, &format!("/api/v1/groups/{g}"), body, 404)
            .await;
    }
    f.request(
        Method::GET,
        &format!("/api/v1/conversations?filter=group:{g}"),
        None,
        404,
    )
    .await;
}
async fn unread_marker_is_monotonic(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    for seq in ["20", "10", "30", "0"] {
        f.request(
            Method::POST,
            &format!("/api/v1/conversations/{id}/read"),
            Some(json!({"seq":seq})),
            204,
        )
        .await;
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select last_read_seq from conversations where id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        30
    );
    f.request(
        Method::POST,
        &format!("/api/v1/conversations/{id}/read"),
        Some(json!({"seq":5})),
        400,
    )
    .await;
}
async fn read_marker_on_one_device_updates_unread_on_another_via_derived_changed(f: &mut Fixture) {
    let id = f.create(json!({"start":true})).await;
    sqlx::query("insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq) select $1,id,$2,'text','final',1,5 from executions where conversation_id=$2").bind(Uuid::now_v7()).bind(id).execute(&f.pool).await.unwrap();
    canterlot_hub::activity::refresh(
        &f.pool,
        id,
        Utc::now(),
        &canterlot_hub::activity::Thresholds::from(&Default::default()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(f.get(id).await["unread_count"], 1);
    let other = f.client.clone();
    let r = other
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/read"),
            None,
            Some(json!({"seq":"5"})),
        )
        .await;
    assert_eq!(r.status, 204);
    assert_eq!(
        f.events("derived_changed").await.last().unwrap()["unread_count"],
        0
    );
    assert_eq!(f.get(id).await["unread_count"], 0);
}
async fn sibling_with_common_prefix_is_not_under_the_root(f: &mut Fixture) {
    sqlx::query("update machines set allowed_roots='[\"/home/a\"]' where id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    for path in ["/home/ab", "/home/a/../b", "relative", "/home/a/\u{0}x"] {
        let mut b = f.body();
        b["workdir"] = json!(path);
        let r = f
            .request(Method::POST, "/api/v1/conversations", Some(b), 422)
            .await;
        assert_eq!(r["error"]["code"], "workdir_not_allowed");
    }
    f.create(json!({"workdir":"/home/a/sub"})).await;
}

/// Путь из псевдослучайных символов: сжатие индекса его не уменьшает.
fn incompressible_workdir(bytes: usize) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut path = String::from("/tmp");
    while path.len() < bytes {
        let segment = path.len() % 200 == 4;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        if segment && path.len() + 1 < bytes {
            path.push('/');
        } else {
            path.push(ALPHABET[(state % ALPHABET.len() as u64) as usize] as char);
        }
    }
    path
}

async fn workdir_length_is_capped_with_a_validation_error(f: &mut Fixture) {
    use canterlot_hub::conversations::MAX_WORKDIR_BYTES;
    for bytes in [3000, MAX_WORKDIR_BYTES + 1, 4096] {
        let mut b = f.body();
        b["workdir"] = json!(incompressible_workdir(bytes));
        let r = f
            .request(Method::POST, "/api/v1/conversations", Some(b), 422)
            .await;
        assert_eq!(r["error"]["code"], "workdir_not_allowed");
    }
    let longest = incompressible_workdir(MAX_WORKDIR_BYTES);
    assert_eq!(longest.len(), MAX_WORKDIR_BYTES);
    let id = f.create(json!({"workdir":longest})).await;
    assert_eq!(f.get(id).await["workdir"], longest);
}
async fn recent_workdirs_shows_last_three_from_remembered_table(f: &mut Fixture) {
    for i in 0..23 {
        f.create(json!({"workdir":format!("/tmp/{i}")})).await;
    }
    // Пересоздание освежает метку: /tmp/4 снова самый свежий.
    let id = f.create(json!({"workdir":"/tmp/4"})).await;
    let r = f
        .request(
            Method::GET,
            &format!("/api/v1/machines/{}/workdirs/recent", f.machine),
            None,
            200,
        )
        .await;
    // Экран новой сессии показывает последние 3, свежие первыми.
    assert_eq!(r["workdirs"], json!(["/tmp/4", "/tmp/22", "/tmp/21"]));
    // Хранится не больше 20: самые старые вытеснены.
    let count: i64 = sqlx::query_scalar(
        "select count(*) from machine_workdirs where owner_id=$1 and machine_id=$2",
    )
    .bind(f.owner)
    .bind(f.machine)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(count, 20);
    let pruned: i64 = sqlx::query_scalar(
        "select count(*) from machine_workdirs where owner_id=$1 and machine_id=$2
         and workdir in ('/tmp/0','/tmp/1','/tmp/2')",
    )
    .bind(f.owner)
    .bind(f.machine)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(pruned, 0);

    // Разговор чужой машины, записанный напрямую, не запоминается.
    let other_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'Другая')")
        .bind(other_machine)
        .bind(f.owner)
        .execute(&f.pool)
        .await
        .unwrap();
    let other = testkit::seed_conversation(&f.pool, f.owner, other_machine).await;
    sqlx::query("update conversations set workdir='/other-machine' where id=$1")
        .bind(other)
        .execute(&f.pool)
        .await
        .unwrap();
    // Удалённый каталог всё равно в списке: хаб файловую систему воркера не проверяет.
    f.create(json!({"workdir":"/tmp/gone"})).await;
    let r = f
        .request(
            Method::GET,
            &format!("/api/v1/machines/{}/workdirs/recent", f.machine),
            None,
            200,
        )
        .await;
    assert_eq!(r["workdirs"], json!(["/tmp/gone", "/tmp/4", "/tmp/22"]));
    assert!(
        !r["workdirs"]
            .as_array()
            .unwrap()
            .contains(&json!("/other-machine"))
    );

    assert_eq!(f.get(id).await["workdir"], "/tmp/4");
    assert_eq!(f.list("").await["items"][0]["workdir"], "/tmp/0");
}
async fn metrics(f: &Fixture, free: u64, ms: u64) {
    use canterlot_proto::worker::v1::{DiskUsage, MachineMetrics};
    canterlot_hub::machine_info::apply_metrics(
        &f.pool,
        f.owner,
        f.machine,
        &MachineMetrics {
            // Свежесть считается по времени выборки, а `ms` задаёт её порядок.
            machine_time_ms: Utc::now().timestamp_millis() as u64 + ms,
            cpu_cores: 4,
            cpu_permille: 123,
            mem_total_bytes: 10000,
            mem_available_bytes: 5000,
            disks: vec![DiskUsage {
                label: "data".into(),
                total_bytes: 100_000_000_000,
                free_bytes: free,
            }],
            ..Default::default()
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
}
async fn machines_endpoint_lists_catalog_os_metrics_and_disk_warning(f: &mut Fixture) {
    let id = f.create(json!({"title":"Сессия"})).await;
    metrics(f, 30_500_000_000, 1).await;
    let path = format!("/api/v1/machines/{}", f.machine);
    let m = f.request(Method::GET, &path, None, 200).await;
    assert_eq!(m["os"], "linux");
    assert_eq!(m["capabilities"], json!(["pilot_v1", "instructions_v1"]));
    assert_eq!(m["allowed_roots"], json!(["/tmp"]));
    assert_eq!(
        m["harnesses"][0]["models"][0]["efforts"],
        json!(["low", "high"])
    );
    assert!(m.get("profiles").is_none());
    assert_eq!(m["metrics"]["cpu_permille"], 123);
    assert_eq!(m["sessions"][0]["conversation_id"], id.to_string());
    assert_eq!(m["sessions"][0]["title"], "Сессия");
    assert_eq!(m["sessions"][0]["activity_state"], "idle");
    assert_eq!(m["availability"], "available");
    assert_eq!(m["warnings"], json!([]));
    metrics(f, 30_000_000_000, 2).await;
    let m = f.request(Method::GET, &path, None, 200).await;
    assert_eq!(m["warnings"], json!(["disk_usage_high"]));
    assert_eq!(
        f.request(Method::GET, "/api/v1/machines", None, 200).await[0]["id"],
        f.machine.to_string()
    );
    assert!(m.get("availability_since").is_some());
    assert!(m.get("heartbeat_age_ms").is_some());
}
async fn machines_endpoint_flags_limits_mismatch_and_stale_metrics(f: &mut Fixture) {
    metrics(f, 30_500_000_000, 1).await;
    sqlx::query("update machines set limits_ok=false where id=$1")
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("update machine_metrics set observed_at=clock_timestamp()-interval '2 minutes'")
        .execute(&f.pool)
        .await
        .unwrap();
    let m = f
        .request(
            Method::GET,
            &format!("/api/v1/machines/{}", f.machine),
            None,
            200,
        )
        .await;
    assert_eq!(m["warnings"], json!(["metrics_stale", "limits_mismatch"]));
}
async fn machines_endpoint_shows_a_journal_stop_until_its_cursor_passes(f: &mut Fixture) {
    metrics(f, 30_500_000_000, 1).await;
    let (cj, sj) = (Uuid::now_v7(), Uuid::now_v7());
    for (journal, kind) in [(cj, "cj"), (sj, "sj")] {
        sqlx::query(
            "insert into journal_stops(journal_id,machine_id,kind,seq,reason)
             values($1,$2,$3,5,'unknown_record')",
        )
        .bind(journal)
        .bind(f.machine)
        .bind(kind)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let path = format!("/api/v1/machines/{}", f.machine);
    let warnings = |m: Value| m["warnings"].clone();
    assert_eq!(
        warnings(f.request(Method::GET, &path, None, 200).await),
        json!(["cj_journal_stopped", "sj_journal_stopped"])
    );
    // Журнал удалённого разговора больше не придёт: стоять нечему.
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq,closed,discarded)
         values($1,$2,'sj',1,true,true)",
    )
    .bind(f.machine)
    .bind(sj)
    .execute(&f.pool)
    .await
    .unwrap();
    // Курсор и строка стопа не в одной транзакции: сбой между ними не оставит ложного стопа.
    sqlx::query(
        "insert into journal_cursors(machine_id,journal_id,kind,committed_seq)
         values($1,$2,'cj',5)",
    )
    .bind(f.machine)
    .bind(cj)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        warnings(f.request(Method::GET, &path, None, 200).await),
        json!([])
    );
}
/// Сброс локального состояния машины снимает запечатанные журналы: новых журналов
/// прежние стопы и точки потерь не касаются, и предупреждение исчезает без удаления
/// разговоров.
async fn machines_endpoint_clears_sealed_warnings_after_a_local_state_reset(f: &mut Fixture) {
    metrics(f, 30_500_000_000, 1).await;
    let (cj, sj) = (Uuid::now_v7(), Uuid::now_v7());
    for (journal, kind) in [(cj, "cj"), (sj, "sj")] {
        sqlx::query(
            "insert into journal_stops(journal_id,machine_id,kind,seq,reason)
             values($1,$2,$3,6,'storage_lost_data')",
        )
        .bind(journal)
        .bind(f.machine)
        .bind(kind)
        .execute(&f.pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into journal_losses(journal_id,machine_id,last_intact_seq,committed_seq)
             values($1,$2,5,6)",
        )
        .bind(journal)
        .bind(f.machine)
        .execute(&f.pool)
        .await
        .unwrap();
    }
    let path = format!("/api/v1/machines/{}", f.machine);
    let warnings = |m: Value| m["warnings"].clone();
    assert_eq!(
        warnings(f.request(Method::GET, &path, None, 200).await),
        json!(["cj_journal_sealed", "sj_journal_sealed"])
    );
    canterlot_hub::machines::rotate_token(&f.pool, f.machine, true, true)
        .await
        .unwrap();
    assert_eq!(
        warnings(f.request(Method::GET, &path, None, 200).await),
        json!([])
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from journal_losses where machine_id = $1")
            .bind(f.machine)
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        0
    );
}
async fn limits_fixture(f: &Fixture) {
    let id = f.create(json!({"start":true})).await;
    sqlx::query("insert into provider_limits(provider,weekly_used_permille,weekly_observed_at,five_hour_used_permille,five_hour_observed_at,weekly_reserve_active) values('claude',954,clock_timestamp(),123,clock_timestamp(),true) on conflict(provider,account) do update set weekly_used_permille=excluded.weekly_used_permille,weekly_observed_at=excluded.weekly_observed_at,five_hour_used_permille=excluded.five_hour_used_permille,five_hour_observed_at=excluded.five_hour_observed_at,weekly_reserve_active=true").execute(&f.pool).await.unwrap();
    sqlx::query("insert into limit_snapshots(provider,window_kind,used_permille,observed_at,source,machine_id) values('claude','weekly',954,'2026-10-26T22:00:00Z','poll',$1),('claude','five_hour',123,'2026-10-26T22:00:00Z','poll',$1)").bind(f.machine).execute(&f.pool).await.unwrap();
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,weekly_before_permille,weekly_after_permille) select id,execution_id,conversation_id,'claude','2026-10-26T22:00:00Z',950,954 from commands where conversation_id=$1").bind(id).execute(&f.pool).await.unwrap();
    sqlx::query("insert into run_model_usage(input_command_id,model,agent,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens) select input_command_id,'synthetic-small',agent,10,20,0,0 from runs cross join (values('main'),('helper')) a(agent)").execute(&f.pool).await.unwrap();
}
const HISTORY: &str = "/api/v1/limits/history?provider=claude&from=2026-10-26T00%3A00%3A00Z&to=2026-10-28T00%3A00%3A00Z&tz=Europe%2FMoscow";
async fn limits_endpoint_returns_current_reserve_flag_and_history_grouped_by_day_session_model(
    f: &mut Fixture,
) {
    limits_fixture(f).await;
    let current = f.request(Method::GET, "/api/v1/limits", None, 200).await;
    assert_eq!(current[0]["weekly_reserve_active"], true);
    assert_eq!(current[0]["weekly"]["used_permille"], 954);
    assert_eq!(current[0]["weekly"]["used_pct"], 95.4);
    let h = f.request(Method::GET, HISTORY, None, 200).await;
    assert_eq!(h["usage"][0]["day"], "2026-10-27");
    assert_eq!(h["usage"][0]["model"], "synthetic-small");
    assert_eq!(h["usage"][0]["input_tokens"], 10);
    assert_eq!(h["usage"][0]["output_tokens"], 20);
    assert_eq!(
        h["usage"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["weekly_delta_permille"].as_i64().unwrap())
            .sum::<i64>(),
        4
    );
    assert!(h["usage"][0]["conversation_id"].is_string());
    f.request(Method::GET, &format!("{HISTORY}bad"), None, 400)
        .await;
}
async fn limits_history_has_five_hour_series_and_agent_breakdown(f: &mut Fixture) {
    limits_fixture(f).await;
    let h = f.request(Method::GET, HISTORY, None, 200).await;
    assert_eq!(h["series"][0]["five_hour"][0]["used_permille"], 123);
    assert_eq!(h["series"][0]["weekly"][0]["used_permille"], 954);
    let mut agents: Vec<_> = h["usage"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["agent"].as_str().unwrap())
        .collect();
    agents.sort();
    assert_eq!(agents, vec!["helper", "main"]);
}
async fn limits_history_reports_median_speed_per_model_for_today_and_the_period(f: &mut Fixture) {
    limits_fixture(f).await;
    let h = f.request(Method::GET, HISTORY, None, 200).await;
    assert_eq!(h["speed"], json!([]));
    sqlx::query("update runs set finished_at=started_at+interval '10 seconds',exact=true")
        .execute(&f.pool)
        .await
        .unwrap();
    // Первый кадр через секунду, 20 выходных токенов за две секунды генерации.
    sqlx::query("insert into blocks(block_id,execution_id,conversation_id,kind,state,rev,created_seq,agent,model,input_command_id,created_at,finished_at) select gen_random_uuid(),execution_id,conversation_id,'text','final',1,1,'main','synthetic-small',input_command_id,started_at+interval '1 second',started_at+interval '3 seconds' from runs").execute(&f.pool).await.unwrap();
    let runs: i64 = sqlx::query_scalar("select count(*) from runs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let h = f.request(Method::GET, HISTORY, None, 200).await;
    let speed = &h["speed"][0];
    assert_eq!(speed["provider"], "claude");
    assert_eq!(speed["model"], "synthetic-small");
    assert_eq!(speed["period"]["tokens_per_second"], 10.0);
    assert_eq!(speed["period"]["first_token_ms"], 1000);
    assert_eq!(speed["period"]["runs"], runs);
    // Конец диапазона в Москве уже 28-е, а ходы были 27-го.
    assert_eq!(speed["today"]["runs"], 0);
    assert!(speed["today"]["tokens_per_second"].is_null());
    let today = HISTORY.replace("2026-10-28T00", "2026-10-27T20");
    let h = f.request(Method::GET, &today, None, 200).await;
    assert_eq!(h["speed"][0]["today"]["tokens_per_second"], 10.0);
    assert_eq!(h["speed"][0]["today"]["runs"], runs);
    let codex = HISTORY.replace("provider=claude", "provider=codex");
    assert_eq!(
        f.request(Method::GET, &codex, None, 200).await["speed"],
        json!([])
    );
}

async fn forced_archive_skips_claimed_jobs_and_rolls_back_every_effect(f: &mut Fixture) {
    let id = f.create(json!({"crunch":{"enabled":true}})).await;
    let message=f.request(Method::POST,&format!("/api/v1/conversations/{id}/scheduled"),Some(json!({"run_at":Utc::now()+TimeDelta::hours(1),"content":[{"type":"text","text":"scheduled"}]})),201).await;
    let job: Uuid = message["id"].as_str().unwrap().parse().unwrap();
    let mut claim = f.pool.begin().await.unwrap();
    sqlx::query("select id from scheduled_jobs where id=$1 for update")
        .bind(job)
        .fetch_one(&mut *claim)
        .await
        .unwrap();
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        f.client.send(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}"),
            Some("archive-locked"),
            Some(json!({"archived":true,"force":true})),
        ),
    )
    .await
    .unwrap();
    assert_eq!(r.status, 409);
    assert_eq!(
        r.json::<Value>()["error"]["details"]["reasons"],
        json!(["scheduled"])
    );
    let d = f.get(id).await;
    assert_eq!(d["archived"], false);
    assert_eq!(d["crunch"]["enabled"], true);
    claim.commit().await.unwrap();
    let r = f
        .client
        .send(
            Method::PATCH,
            &format!("/api/v1/conversations/{id}"),
            Some("archive-locked"),
            Some(json!({"archived":true,"force":true})),
        )
        .await;
    assert_eq!(r.status, 200);
}

async fn projector_materialises_settings_and_crunch_without_attribute_event(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    f.request(
        Method::PUT,
        &format!("/api/v1/conversations/{id}/crunch"),
        Some(json!({"enabled":true})),
        200,
    )
    .await;
    canterlot_hub::activity::refresh(
        &f.pool,
        id,
        Utc::now(),
        &canterlot_hub::activity::Thresholds::from(&Default::default()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let p = f.events("derived_changed").await.pop().unwrap();
    assert_eq!(
        p["settings"],
        json!({"model":"synthetic-small","effort":"high","permission_mode":"bypass"})
    );
    assert_eq!(p["crunch"]["enabled"], true);
    assert!(f.events("conversation_updated").await.is_empty());
    assert_eq!(f.list("").await["items"][0]["crunch"]["enabled"], true);
    assert_eq!(
        f.get(id).await["crunch"]["resume_text"],
        canterlot_hub::config::LimitsConfig::default().default_resume_text
    );
}
async fn missing_derived_rows_remain_listable_and_refresh_upserts(f: &mut Fixture) {
    let id = testkit::seed_conversation(&f.pool, f.owner, f.machine).await;
    assert_eq!(f.get(id).await["activity"]["state"], "idle");
    assert_eq!(f.list("").await["items"][0]["id"], id.to_string());
    canterlot_hub::activity::refresh(
        &f.pool,
        id,
        Utc::now(),
        &canterlot_hub::activity::Thresholds::from(&Default::default()),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from conversation_derived where conversation_id=$1"
        )
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap(),
        1
    );
}
async fn start_in_tx_preserves_resume_native_id_and_outbox_settings(f: &mut Fixture) {
    use canterlot_hub::{executions, outbox};
    use canterlot_proto::worker::v1::command;
    let id = f
        .create(json!({"start":true,"permission_mode":"bypass"}))
        .await;
    let row = sqlx::query_as::<_, outbox::CommandRow>(
        "select * from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let message = outbox::to_proto(&row).unwrap();
    let Some(command::Kind::StartExecution(start)) = message.kind else {
        panic!("start")
    };
    assert_eq!(start.model, "synthetic-small");
    assert_eq!(start.effort, "high");
    assert_eq!(start.permission_mode, "bypass");
    let instructions = start
        .instructions
        .expect("start carries instructions snapshot");
    assert_eq!(instructions.mode, "clean");
    assert!(instructions.text.is_empty());
    assert!(start.capabilities.is_empty());
    sqlx::query("update executions set state='stopped',native_conversation_id='native-test' where conversation_id=$1").bind(id).execute(&f.pool).await.unwrap();
    testkit::seed_recorded_turn(&f.pool, id).await;
    let mut tx = f.pool.begin().await.unwrap();
    let started = executions::start_in_tx(&mut tx, f.owner, id, Uuid::now_v7())
        .await
        .unwrap();
    let payload: Value = sqlx::query_scalar("select payload from commands where id=$1")
        .bind(started.command_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(payload["native_conversation_id"], "native-test");
    assert_eq!(started.generation, 2);
    tx.rollback().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from executions where conversation_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap(),
        1
    );
}

async fn machine_api_exposes_the_reported_home_and_an_old_worker_leaves_it_empty(f: &mut Fixture) {
    use canterlot_proto::worker::v1::MachineReport;
    let path = format!("/api/v1/machines/{}", f.machine);
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await["home_dir"],
        Value::Null
    );
    let mut report = MachineReport {
        home_dir: "/home/owner".into(),
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report(&f.pool, f.owner, f.machine, &report, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await["home_dir"],
        "/home/owner"
    );
    let published: Value = sqlx::query_scalar(
        "select payload from events where kind='machine_report_updated' order by scope_seq desc limit 1",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(published["home_dir"], "/home/owner");
    report.home_dir.clear();
    canterlot_hub::machine_info::apply_report(&f.pool, f.owner, f.machine, &report, Uuid::now_v7())
        .await
        .unwrap();
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await["home_dir"],
        Value::Null
    );
}

fn suggested(session: &mut testkit::FakeSession) -> Option<SuggestWorkdirs> {
    match session.commands.try_recv().ok()?.msg {
        Some(control_down::Msg::SuggestWorkdirs(request)) => Some(request),
        other => panic!("{other:?}"),
    }
}

fn answer(machine: Uuid, directories: &[&str], request: SuggestWorkdirs, registry: &Registry) {
    registry.finish_suggest(
        machine,
        WorkdirSuggestions {
            request_id: request.request_id,
            directories: directories.iter().map(|d| (*d).to_owned()).collect(),
        },
    );
}

async fn workdir_suggestions_come_from_the_live_worker(f: &mut Fixture) {
    f._leases.clear();
    let mut session = testkit::fake_session(
        &f.registry,
        f.machine,
        &[CAPABILITY_WORKDIR_SUGGEST_V1],
        true,
    );
    let (registry, machine) = (f.registry.clone(), f.machine);
    let worker = tokio::spawn(async move {
        let down = session.commands.recv().await.unwrap();
        let Some(control_down::Msg::SuggestWorkdirs(request)) = down.msg else {
            panic!("{down:?}")
        };
        assert_eq!(request.path, "/srv/can ary");
        answer(machine, &["/srv/can ary-one"], request, &registry);
        session
    });
    let body = f
        .request(
            Method::GET,
            &format!(
                "/api/v1/machines/{}/workdirs/suggest?path=%2Fsrv%2Fcan%20ary",
                f.machine
            ),
            None,
            200,
        )
        .await;
    assert_eq!(body, json!({"workdirs":["/srv/can ary-one"]}));
    worker.await.unwrap();
}

async fn workdir_suggestions_are_empty_without_a_capable_live_worker(f: &mut Fixture) {
    let path = format!("/api/v1/machines/{}/workdirs/suggest?path=/tmp/", f.machine);
    f._leases.clear();
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await,
        json!({"workdirs":[]}),
        "offline machine"
    );
    let mut old = testkit::fake_session(&f.registry, f.machine, &["pilot_v1"], true);
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await,
        json!({"workdirs":[]}),
        "worker without the capability"
    );
    assert!(suggested(&mut old).is_none(), "old worker gets no request");
    drop(old);
    let mut session = testkit::fake_session(
        &f.registry,
        f.machine,
        &[CAPABILITY_WORKDIR_SUGGEST_V1],
        true,
    );
    let long = "a".repeat(canterlot_proto::limits::MAX_WORKDIR_BYTES);
    assert_eq!(
        f.request(
            Method::GET,
            &format!(
                "/api/v1/machines/{}/workdirs/suggest?path=/{long}",
                f.machine
            ),
            None,
            200
        )
        .await,
        json!({"workdirs":[]}),
        "oversized path"
    );
    assert!(
        suggested(&mut session).is_none(),
        "oversized path stays here"
    );
    let missing = f
        .request(
            Method::GET,
            &format!("/api/v1/machines/{}/workdirs/suggest", f.machine),
            None,
            400,
        )
        .await;
    assert_eq!(missing["error"]["code"], "invalid_request");
}

async fn suggestion_wait_is_bounded_and_answers_match_the_asking_machine(f: &mut Fixture) {
    f._leases.clear();
    let mut session = testkit::fake_session(
        &f.registry,
        f.machine,
        &[CAPABILITY_WORKDIR_SUGGEST_V1],
        true,
    );
    let wait = Duration::from_millis(40);
    assert!(
        f.registry
            .suggest_workdirs(f.machine, "/tmp/", wait)
            .await
            .is_empty(),
        "silent worker"
    );
    let late = suggested(&mut session).unwrap();
    answer(f.machine, &["/tmp/late"], late, &f.registry);

    let registry = f.registry.clone();
    let machine = f.machine;
    let asking =
        tokio::spawn(async move { registry.suggest_workdirs(machine, "/tmp/", wait).await });
    let request = session.commands.recv().await.unwrap();
    let Some(control_down::Msg::SuggestWorkdirs(request)) = request.msg else {
        panic!("{request:?}")
    };
    answer(Uuid::now_v7(), &["/tmp/foreign"], request, &f.registry);
    assert!(asking.await.unwrap().is_empty(), "foreign machine ignored");

    let many: Vec<_> = (0..MAX_SUGGESTS_PER_MACHINE)
        .map(|_| {
            let registry = f.registry.clone();
            let machine = f.machine;
            tokio::spawn(async move {
                registry
                    .suggest_workdirs(machine, "/tmp/", Duration::from_secs(30))
                    .await
            })
        })
        .collect();
    let mut requests = Vec::new();
    for _ in 0..MAX_SUGGESTS_PER_MACHINE {
        let down = session.commands.recv().await.unwrap();
        let Some(control_down::Msg::SuggestWorkdirs(request)) = down.msg else {
            panic!("{down:?}")
        };
        requests.push(request);
    }
    let over_bound = f
        .registry
        .suggest_workdirs(f.machine, "/tmp/", Duration::from_secs(30));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), over_bound)
            .await
            .unwrap()
            .is_empty(),
        "over the bound nothing waits"
    );
    for request in requests {
        answer(f.machine, &["/tmp/found"], request, &f.registry);
    }
    for task in many {
        assert_eq!(task.await.unwrap(), ["/tmp/found"]);
    }
}

async fn catalog_changes_publish_new_harness_attributes_in_both_conversation_scopes(
    f: &mut Fixture,
) {
    use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
    let id = f.create(json!({})).await;
    let report = MachineReport {
        worker_version: "updated".into(),
        allowed_roots: vec!["/tmp".into()],
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: vec![HarnessInfo {
            harness: "synthetic".into(),
            provider: "claude".into(),
            title: "Новое имя".into(),
            models: vec![ModelInfo {
                id: "synthetic-small".into(),
                title: "Модель".into(),
                efforts: vec!["high".into()],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report(&f.pool, f.owner, f.machine, &report, Uuid::now_v7())
        .await
        .unwrap();
    let events = f.events("conversation_updated").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["harness"]["title"], "Новое имя");
    assert_eq!(events[0]["counts"]["all"], 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "select count(*) from events where scope=$1 and kind='conversation_updated'"
        )
        .bind(format!("conversation:{id}"))
        .fetch_one(&f.pool)
        .await
        .unwrap(),
        1
    );
}

// Отчёт воркера с новой возможностью проходит через боевой composed-роутер до снимка машины.
async fn machine_report_cli_versions_reach_the_machine_snapshot(f: &mut Fixture) {
    use canterlot_hub::session::CAPABILITY_CLI_VERSIONS_V1;
    use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
    let report = MachineReport {
        worker_version: "updated".into(),
        allowed_roots: vec!["/tmp".into()],
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: vec![HarnessInfo {
            harness: "claude_code".into(),
            provider: "claude".into(),
            title: "Claude Code".into(),
            installed_version: "2.1.311".into(),
            latest_version: "2.1.320".into(),
            min_version: "2.1.311".into(),
            update_command: "claude update".into(),
            models: vec![ModelInfo {
                id: "opus[1m]".into(),
                title: "Opus 1M".into(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report_with_capabilities(
        &f.pool,
        f.owner,
        f.machine,
        &report,
        &[CAPABILITY_CLI_VERSIONS_V1.to_owned()],
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    let path = format!("/api/v1/machines/{}", f.machine);
    let machine = f.request(Method::GET, &path, None, 200).await;
    let harness = &machine["harnesses"][0];
    assert_eq!(harness["installed_version"], "2.1.311");
    assert_eq!(harness["latest_version"], "2.1.320");
    assert_eq!(harness["min_version"], "2.1.311");
    assert_eq!(harness["update_command"], "claude update");
    // Старый воркер шлёт пустые поля: в снимке они отсутствуют.
    let mut old = report;
    for h in &mut old.harnesses {
        h.installed_version.clear();
        h.latest_version.clear();
        h.min_version.clear();
        h.update_command.clear();
    }
    canterlot_hub::machine_info::apply_report_with_capabilities(
        &f.pool,
        f.owner,
        f.machine,
        &old,
        &[],
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let machine = f.request(Method::GET, &path, None, 200).await;
    let harness = &machine["harnesses"][0];
    assert!(harness["installed_version"].is_null());
    assert!(harness["latest_version"].is_null());
    assert!(harness["min_version"].is_null());
    assert!(harness["update_command"].is_null());
}

// Каталог slash-команд проходит через боевой composed-роутер: отчёт воркера -> хаб -> снимок.
async fn machine_report_slash_catalog_reaches_the_machine_snapshot(f: &mut Fixture) {
    use canterlot_hub::session::CAPABILITY_SLASH_CATALOG_V1;
    use canterlot_proto::worker::v1::{CatalogEntry, HarnessInfo, MachineReport};
    let report = MachineReport {
        worker_version: "updated".into(),
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: vec![HarnessInfo {
            harness: "codex".into(),
            provider: "codex".into(),
            title: "Codex".into(),
            catalog: vec![
                CatalogEntry {
                    name: "review".into(),
                    description: "Review changes".into(),
                    kind: "command".into(),
                    argument_hint: "[file]".into(),
                },
                CatalogEntry {
                    name: "example-skill".into(),
                    description: "Style rules".into(),
                    kind: "skill".into(),
                    argument_hint: String::new(),
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report_with_capabilities(
        &f.pool,
        f.owner,
        f.machine,
        &report,
        &[CAPABILITY_SLASH_CATALOG_V1.to_owned()],
        Uuid::now_v7(),
    )
    .await
    .unwrap();

    let path = format!("/api/v1/machines/{}", f.machine);
    let machine = f.request(Method::GET, &path, None, 200).await;
    let catalog = &machine["harnesses"][0]["catalog"];
    assert_eq!(catalog.as_array().unwrap().len(), 2);
    assert_eq!(catalog[0]["name"], "review");
    assert_eq!(catalog[0]["kind"], "command");
    assert_eq!(catalog[0]["argument_hint"], "[file]");
    assert_eq!(catalog[1]["name"], "example-skill");
    assert_eq!(catalog[1]["kind"], "skill");

    // Без возможности воркер шлёт пустой каталог: в снимке пустой массив, отказ не ломает API.
    let mut old = report;
    for h in &mut old.harnesses {
        h.catalog.clear();
    }
    canterlot_hub::machine_info::apply_report_with_capabilities(
        &f.pool,
        f.owner,
        f.machine,
        &old,
        &[],
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let machine = f.request(Method::GET, &path, None, 200).await;
    assert_eq!(
        machine["harnesses"][0]["catalog"].as_array().unwrap().len(),
        0
    );
}

// Картинки, окно контекста и бесплатность у OpenCode свои у каждой модели: отчёт доходит до
// формы как есть.
async fn machine_report_keeps_the_per_model_facts(f: &mut Fixture) {
    use canterlot_proto::worker::v1::{HarnessInfo, MachineReport, ModelInfo};
    let report = MachineReport {
        worker_version: "updated".into(),
        allowed_roots: vec!["/tmp".into()],
        os: "linux".into(),
        max_attachment_bytes: canterlot_proto::limits::MAX_ATTACHMENT_BYTES,
        max_attachments_per_input: canterlot_proto::limits::MAX_ATTACHMENTS_PER_INPUT as u32,
        harnesses: vec![HarnessInfo {
            harness: "opencode".into(),
            provider: "opencode".into(),
            title: "OpenCode".into(),
            images: true,
            models: vec![
                ModelInfo {
                    id: "opencode-go/text".into(),
                    title: "Текст".into(),
                    efforts: vec!["default".into()],
                    images: Some(false),
                    context_window: Some(262_144),
                    free: Some(true),
                },
                ModelInfo {
                    id: "opencode-go/old".into(),
                    title: "Без сведений".into(),
                    efforts: vec!["default".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };
    canterlot_hub::machine_info::apply_report(&f.pool, f.owner, f.machine, &report, Uuid::now_v7())
        .await
        .unwrap();
    let path = format!("/api/v1/machines/{}", f.machine);
    let machine = f.request(Method::GET, &path, None, 200).await;
    let models = &machine["harnesses"][0]["models"];
    assert_eq!(models[0]["images"], false);
    assert_eq!(models[0]["context_window"], 262_144);
    assert!(models[1]["images"].is_null());
    assert!(models[1]["context_window"].is_null());
    assert_eq!(models[0]["free"], true);
    assert!(models[1]["free"].is_null());
    let snapshot = f
        .request(Method::GET, "/api/v1/snapshot/machines", None, 200)
        .await;
    let listed = snapshot["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == f.machine.to_string())
        .unwrap();
    assert_eq!(listed["harnesses"][0]["models"][0]["free"], true);
}

async fn create_defaults_to_clean_preset(f: &mut Fixture) {
    let id = f.create(json!({})).await;
    let detail = f.get(id).await;
    assert_eq!(
        detail["settings"]["effective"]["instruction_profile"],
        "clean"
    );
    let preset = &detail["settings"]["effective"]["instruction_preset"];
    assert_eq!(preset["id"], "clean");
    assert_eq!(preset["kind"], "clean");
    assert_eq!(preset["deleted"], false);
}

async fn create_with_custom_preset_pins_current_revision(f: &mut Fixture) {
    f.caps(&["pilot_v1", "instructions_v1"]);
    let preset = f.create_preset("Исполнитель", "текст A").await;
    let id = f.create(json!({"instruction_profile": preset["id"]})).await;
    let detail = f.get(id).await;
    assert_eq!(
        detail["settings"]["effective"]["instruction_profile"],
        preset["id"]
    );
    let applied = &detail["settings"]["effective"]["instruction_preset"];
    assert_eq!(applied["id"], preset["id"]);
    assert_eq!(applied["kind"], "custom");
    assert_eq!(applied["revision"], 1);
    assert_eq!(applied["current_revision"], 1);
    assert_eq!(applied["deleted"], false);
    // Повторное применение того же пресета подтягивает новую версию только
    // через явную смену; закреплённая версия не меняется сама.
    f.patch_settings(id, json!({"instruction_profile": preset["id"]}))
        .await;
    let detail = f.get(id).await;
    assert_eq!(
        detail["settings"]["effective"]["instruction_preset"]["revision"],
        1
    );
}

async fn create_with_deleted_or_foreign_preset_is_profile_unknown(f: &mut Fixture) {
    f.caps(&["pilot_v1", "instructions_v1"]);
    let preset = f.create_preset("Временный", "текст").await;
    let id: String = preset["id"].as_str().unwrap().into();
    let gone = f
        .request(Method::DELETE, &format!("/api/v1/presets/{id}"), None, 204)
        .await;
    assert!(gone.is_null());
    for reference in [id.as_str(), &Uuid::now_v7().to_string()] {
        let r = f
            .client
            .send(
                Method::POST,
                "/api/v1/conversations",
                Some(&Uuid::now_v7().to_string()),
                Some(f.body_with_profile(reference)),
            )
            .await;
        assert_eq!(
            r.status.as_u16(),
            422,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(r.json::<Value>()["error"]["code"], "profile_unknown");
    }
}

async fn non_owner_preset_needs_instructions_v1(f: &mut Fixture) {
    let preset = f.create_preset("Исполнитель", "текст").await;
    let id: String = preset["id"].as_str().unwrap().into();
    // Без capability сессия со стартом отклоняется.
    f.caps(&["pilot_v1"]);
    let mut body = f.body_with_profile(&id);
    body["start"] = json!(true);
    let r = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        r.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.json::<Value>()["error"]["code"], "capability_missing");
    // С capability — создаётся и стартует.
    f.caps(&["pilot_v1", "instructions_v1"]);
    let mut body = f.body_with_profile(&id);
    body["start"] = json!(true);
    let r = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        r.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
}

async fn start_and_resume_check_instructions_v1_and_disconnect_is_unavailable(f: &mut Fixture) {
    // Машина без сеанса: это недоступность, а не старый воркер.
    f._leases.clear();
    let mut body = f.body();
    body["start"] = json!(true);
    let r = f
        .client
        .send(
            Method::POST,
            "/api/v1/conversations",
            Some(&Uuid::now_v7().to_string()),
            Some(body),
        )
        .await;
    assert_eq!(
        r.status.as_u16(),
        409,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.json::<Value>()["error"]["code"], "machine_unavailable");
    // Сеанс без instructions_v1: запуск и возобновление сессии «Без инструкций» отклоняются.
    f.caps(&["pilot_v1"]);
    let id = f.create(json!({})).await;
    for (path, body) in [("executions", None), ("resume", Some(json!({})))] {
        let r = f
            .client
            .send(
                Method::POST,
                &format!("/api/v1/conversations/{id}/{path}"),
                Some(&Uuid::now_v7().to_string()),
                body,
            )
            .await;
        assert_eq!(
            r.status.as_u16(),
            409,
            "{path}: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(r.json::<Value>()["error"]["code"], "capability_missing");
    }
    f.caps(&["pilot_v1", "instructions_v1"]);
    let r = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{id}/executions"),
            Some(&Uuid::now_v7().to_string()),
            None,
        )
        .await;
    assert_eq!(
        r.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
}

async fn input_switching_preset_on_old_worker_shows_capability_hold(f: &mut Fixture) {
    f.caps(&["pilot_v1"]);
    let id = f.create(json!({"instruction_profile": "owner"})).await;
    sqlx::query("update conversations set pending_settings='{\"instruction_profile\":\"clean\"}' where id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let input = f
        .request(
            Method::POST,
            &format!("/api/v1/conversations/{id}/inputs"),
            Some(json!({"content":[{"type":"text","text":"дальше"}]})),
            201,
        )
        .await;
    let snapshot = f
        .request(
            Method::GET,
            &format!("/api/v1/conversations/{id}/snapshot"),
            None,
            200,
        )
        .await;
    assert!(
        snapshot["data"]["queue"]["hold_reasons"]
            .as_array()
            .unwrap()
            .contains(&json!({"reason":"capability_missing","input_id":input["input_id"]})),
        "{}",
        snapshot["data"]["queue"]
    );
}

// ---------------------------------------------------------------- закрепление в группе

impl Fixture {
    async fn keyed(
        &self,
        method: Method,
        path: &str,
        key: &str,
        body: Option<Value>,
        status: u16,
    ) -> Value {
        let r = self.client.send(method, path, Some(key), body).await;
        assert_eq!(
            r.status.as_u16(),
            status,
            "{}",
            String::from_utf8_lossy(&r.body)
        );
        if r.body.is_empty() {
            Value::Null
        } else {
            r.json()
        }
    }
    async fn pin(&self, id: Uuid, group: Uuid, pinned: bool, status: u16) -> Value {
        self.keyed(
            if pinned { Method::PUT } else { Method::DELETE },
            &format!("/api/v1/conversations/{id}/groups/{group}/pin"),
            &Uuid::now_v7().to_string(),
            None,
            status,
        )
        .await
    }
}

async fn group_pin_is_scoped_ordered_and_idempotent(f: &mut Fixture) {
    let a = f.group("А").await;
    let b = f.group("Б").await;
    let first = f.create(json!({"group_ids":[a,b]})).await;
    let second = f.create(json!({"group_ids":[a]})).await;
    let key = Uuid::now_v7().to_string();
    let path = format!("/api/v1/conversations/{first}/groups/{a}/pin");
    let d = f.keyed(Method::PUT, &path, &key, None, 200).await;
    let pinned_at = d["group_pins"][0]["pinned_at"].clone();
    assert_eq!(d["group_pins"][0]["group_id"], a.to_string());
    assert_eq!(d["pinned"], false, "глобальное закрепление не меняется");
    let replay = f.keyed(Method::PUT, &path, &key, None, 200).await;
    assert_eq!(replay["group_pins"], d["group_pins"]);
    f.pin(first, a, true, 200).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    f.pin(second, a, true, 200).await;
    assert_eq!(
        f.get(first).await["group_pins"][0]["pinned_at"],
        pinned_at,
        "повторное закрепление не двигает время"
    );
    let page = f.list(&format!("?filter=group:{a}")).await;
    let ids: Vec<String> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, vec![second.to_string(), first.to_string()]);
    assert_eq!(page["items"][0]["group_pins"][0]["group_id"], a.to_string());
    assert_eq!(page["items"][0]["pinned"], false);
    // В «Все» и в другой группе закрепление не видно.
    let all = f.list("").await;
    assert!(
        all["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["pinned"] == false)
    );
    assert_eq!(
        f.get(first).await["group_pins"].as_array().unwrap().len(),
        1
    );
    assert!(
        f.get(first).await["groups"]
            .as_array()
            .unwrap()
            .contains(&json!(b))
    );
    let other = f.list(&format!("?filter=group:{b}")).await;
    assert!(
        other["items"][0]["group_pins"]
            .as_array()
            .unwrap()
            .iter()
            .all(|pin| pin["group_id"] != json!(b)),
        "закрепление в А не относится к Б"
    );
}

async fn group_pin_survives_archive_and_unpin_is_idempotent(f: &mut Fixture) {
    let a = f.group("А").await;
    let id = f.create(json!({"group_ids":[a]})).await;
    f.pin(id, a, true, 200).await;
    f.patch(id, json!({"archived":true})).await;
    assert_eq!(f.get(id).await["archived"], true);
    assert_eq!(f.get(id).await["group_pins"].as_array().unwrap().len(), 1);
    f.patch(id, json!({"archived":false})).await;
    f.pin(id, a, false, 204).await;
    assert_eq!(f.get(id).await["group_pins"], json!([]));
    f.pin(id, a, false, 204).await;
    let page = f.list(&format!("?filter=group:{a}")).await;
    assert_eq!(page["items"][0]["group_pins"], json!([]));
}

async fn group_pin_requires_membership_and_emits_list_update(f: &mut Fixture) {
    let a = f.group("А").await;
    let b = f.group("Б").await;
    let id = f.create(json!({"group_ids":[a]})).await;
    let missing = f.pin(id, b, true, 404).await;
    assert_eq!(missing["error"]["code"], "group_not_found");
    let stranger = f.pin(Uuid::now_v7(), a, true, 404).await;
    assert_eq!(stranger["error"]["code"], "not_found");
    f.pin(id, a, true, 200).await;
    let events = f.events("conversation_updated").await;
    let last = events.last().unwrap();
    assert_eq!(last["id"], id.to_string());
    assert_eq!(last["group_pins"][0]["group_id"], a.to_string());
    assert_eq!(last["counts"]["all"], 1);
    // Снимок списка несёт то же время закрепления.
    let snapshot = f
        .request(Method::GET, "/api/v1/snapshot/conversations", None, 200)
        .await;
    assert_eq!(
        snapshot["data"]["items"][0]["group_pins"][0],
        last["group_pins"][0]
    );
}

async fn leaving_or_deleting_a_group_drops_its_group_pins(f: &mut Fixture) {
    let a = f.group("А").await;
    let b = f.group("Б").await;
    let id = f.create(json!({"group_ids":[a,b]})).await;
    f.pin(id, a, true, 200).await;
    f.pin(id, b, true, 200).await;
    let d = f
        .request(
            Method::PUT,
            &format!("/api/v1/conversations/{id}/groups"),
            Some(json!({"group_ids":[b]})),
            200,
        )
        .await;
    assert_eq!(d["group_pins"].as_array().unwrap().len(), 1);
    assert_eq!(d["group_pins"][0]["group_id"], b.to_string());
    let left: i64 = sqlx::query_scalar(
        "select count(*) from conversation_group_pins where conversation_id=$1 and group_id=$2",
    )
    .bind(id)
    .bind(a)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    f.request(Method::DELETE, &format!("/api/v1/groups/{b}"), None, 204)
        .await;
    let all: i64 =
        sqlx::query_scalar("select count(*) from conversation_group_pins where conversation_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(all, 0);
    assert_eq!(f.get(id).await["group_pins"], json!([]));
}

async fn deleting_a_conversation_drops_its_group_pins(f: &mut Fixture) {
    let a = f.group("А").await;
    let id = f.create(json!({"group_ids":[a]})).await;
    f.pin(id, a, true, 200).await;
    f.request(
        Method::DELETE,
        &format!("/api/v1/conversations/{id}"),
        None,
        204,
    )
    .await;
    // Корзина сохраняет группу и закрепление для возврата.
    let saved: i64 =
        sqlx::query_scalar("select count(*) from conversation_group_pins where conversation_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(saved, 1);
    f.request(
        Method::DELETE,
        &format!("/api/v1/conversations/{id}/trash"),
        None,
        204,
    )
    .await;
    let left: i64 =
        sqlx::query_scalar("select count(*) from conversation_group_pins where conversation_id=$1")
            .bind(id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
}

async fn claude_code_catalog(pool: &PgPool, machine: Uuid) {
    sqlx::query(
        "insert into machine_harnesses(machine_id,harness,provider,title,permission_modes,models)
         values($1,'claude_code','claude','Claude Code','[\"bypass\"]','[{\"id\":\"opus\",\"title\":\"Opus\",\"efforts\":[\"high\"]}]')",
    )
    .bind(machine)
    .execute(pool)
    .await
    .unwrap();
}

fn resume_body(machine: Uuid, native: &str) -> Value {
    json!({
        "machine_id": machine,
        "harness": "claude_code",
        "workdir": "/tmp/w",
        "model": "opus",
        "effort": "high",
        "start": true,
        "resume_native_id": native,
    })
}

async fn resume_history_starts_the_new_session_on_the_existing_native_id(f: &mut Fixture) {
    f.caps(&[
        "pilot_v1",
        "instructions_v1",
        CAPABILITY_CLAUDE_HISTORIES_V1,
    ]);
    claude_code_catalog(&f.pool, f.machine).await;
    let native = Uuid::now_v7().to_string();
    let created = f
        .request(
            Method::POST,
            "/api/v1/conversations",
            Some(resume_body(f.machine, &native)),
            201,
        )
        .await;
    let id: Uuid = created["conversation_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let (stored, state): (Option<String>, String) = sqlx::query_as(
        "select native_conversation_id,state from executions where conversation_id=$1",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored.as_deref(), Some(native.as_str()));
    assert_eq!(state, "created");
    let payload: Value = sqlx::query_scalar(
        "select payload from commands where conversation_id=$1 and kind='start_execution'",
    )
    .bind(id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(payload["native_conversation_id"], native);
    let detail = f.get(id).await;
    assert!(detail["continued_from_at"].is_string(), "{detail}");
    assert_eq!(detail["execution"]["native_conversation_id"], native);
}

async fn resume_history_rejects_a_bad_id_another_harness_and_a_worker_without_the_capability(
    f: &mut Fixture,
) {
    f.caps(&["pilot_v1", "instructions_v1"]);
    claude_code_catalog(&f.pool, f.machine).await;
    let missing = f
        .request(
            Method::POST,
            "/api/v1/conversations",
            Some(resume_body(f.machine, &Uuid::now_v7().to_string())),
            409,
        )
        .await;
    assert_eq!(missing["error"]["code"], "capability_missing");

    f.caps(&[
        "pilot_v1",
        "instructions_v1",
        CAPABILITY_CLAUDE_HISTORIES_V1,
    ]);
    for native in ["not-a-uuid", "../../.claude/projects"] {
        let bad = f
            .request(
                Method::POST,
                "/api/v1/conversations",
                Some(resume_body(f.machine, native)),
                400,
            )
            .await;
        assert_eq!(bad["error"]["code"], "invalid_request");
        assert_eq!(bad["error"]["details"]["field"], "resume_native_id");
    }
    let mut queued = resume_body(f.machine, &Uuid::now_v7().to_string());
    queued["start"] = json!(false);
    assert_eq!(
        f.request(Method::POST, "/api/v1/conversations", Some(queued), 400)
            .await["error"]["details"]["field"],
        "resume_native_id"
    );

    let mut other = f.body();
    other["resume_native_id"] = json!(Uuid::now_v7().to_string());
    other["start"] = json!(true);
    let refused = f
        .request(Method::POST, "/api/v1/conversations", Some(other), 422)
        .await;
    assert_eq!(refused["error"]["code"], "resume_harness_unsupported");
}

async fn claude_histories_come_from_the_live_worker(f: &mut Fixture) {
    f._leases.clear();
    let mut session = testkit::fake_session(
        &f.registry,
        f.machine,
        &[CAPABILITY_CLAUDE_HISTORIES_V1],
        true,
    );
    let (registry, machine) = (f.registry.clone(), f.machine);
    let first = Uuid::now_v7().to_string();
    let second = Uuid::now_v7().to_string();
    let worker = tokio::spawn(async move {
        let down = session.commands.recv().await.unwrap();
        let Some(control_down::Msg::ListClaudeHistories(request)) = down.msg else {
            panic!("{down:?}")
        };
        assert_eq!(request.workdir, "/srv/project");
        let request_id = request.request_id;
        registry.finish_histories(
            machine,
            ClaudeHistories {
                request_id,
                items: vec![
                    ClaudeHistory {
                        id: first,
                        modified_at_ms: 200,
                        size: 4096,
                        preview: "Вторая история".into(),
                    },
                    ClaudeHistory {
                        id: second,
                        modified_at_ms: 100,
                        size: 128,
                        preview: "Первая история".into(),
                    },
                    ClaudeHistory {
                        id: "not-a-uuid".into(),
                        ..Default::default()
                    },
                ],
            },
        );
        session
    });
    let body = f
        .request(
            Method::GET,
            &format!(
                "/api/v1/machines/{}/claude-histories?workdir=%2Fsrv%2Fproject",
                f.machine
            ),
            None,
            200,
        )
        .await;
    assert_eq!(body["histories"].as_array().unwrap().len(), 2);
    assert_eq!(body["histories"][0]["preview"], "Вторая история");
    assert_eq!(body["histories"][0]["modified_at_ms"], 200);
    assert_eq!(body["histories"][1]["size"], 128);
    worker.await.unwrap();
}

async fn claude_histories_are_empty_without_a_capable_live_worker(f: &mut Fixture) {
    let path = format!(
        "/api/v1/machines/{}/claude-histories?workdir=/srv/project",
        f.machine
    );
    f._leases.clear();
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await,
        json!({"histories":[]}),
        "offline machine"
    );
    let mut old = testkit::fake_session(&f.registry, f.machine, &["pilot_v1"], true);
    assert_eq!(
        f.request(Method::GET, &path, None, 200).await,
        json!({"histories":[]}),
        "worker without the capability"
    );
    assert!(
        old.commands.try_recv().is_err(),
        "old worker gets no request"
    );
}
#[tokio::test]
async fn group_retry_across_the_icon_release_replays_the_old_answer() {
    let pool = canterlot_hub::testkit::db().await;
    use canterlot_hub::{groups, idempotency, testkit};
    let s = testkit::seed(&pool).await;
    // Ответы хаба до значков групп: тот же ключ, запрос без поля icon.
    let remember = |key: &'static str, operation: &'static str, request: Value, id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query("insert into idempotency_keys(owner_id,key,operation,request_hash,response) values($1,$2,$3,$4,$5)")
                .bind(s.owner_id)
                .bind(key)
                .bind(operation)
                .bind(idempotency::request_hash(operation, &request))
                .bind(json!({"id":id,"name":"Работа","position":0,"created_at":"2026-11-01T00:00:00.000Z"}))
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let created = Uuid::now_v7();
    remember(
        "retry-create",
        "create_group",
        json!({"name":"Работа"}),
        created,
    )
    .await;
    let Ok(replayed) = groups::create_group(
        &pool,
        s.owner_id,
        "retry-create",
        "Работа",
        None,
        Uuid::now_v7(),
    )
    .await
    else {
        panic!("a retry without an icon must replay, not conflict");
    };
    assert_eq!(replayed.id, created);
    assert_eq!(replayed.icon, None);

    let updated = Uuid::now_v7();
    remember(
        "retry-update",
        "update_group",
        json!({"id":updated,"name":"Работа","position":null}),
        updated,
    )
    .await;
    let change = groups::GroupChange {
        name: Some("Работа".into()),
        ..Default::default()
    };
    let Ok(replayed) = groups::update_group(
        &pool,
        s.owner_id,
        updated,
        "retry-update",
        change,
        Uuid::now_v7(),
    )
    .await
    else {
        panic!("a retry without an icon must replay, not conflict");
    };
    assert_eq!(replayed.id, updated);

    // Запрос со значком — другой запрос: тот же ключ даёт конфликт.
    let with_icon = groups::create_group(
        &pool,
        s.owner_id,
        "retry-create",
        "Работа",
        Some(groups::GroupIcon::Star),
        Uuid::now_v7(),
    )
    .await;
    assert!(matches!(
        with_icon,
        Err(groups::GroupError::IdempotencyConflict)
    ));
    let reset = groups::GroupChange {
        name: Some("Работа".into()),
        icon: Some(None),
        ..Default::default()
    };
    let with_reset = groups::update_group(
        &pool,
        s.owner_id,
        updated,
        "retry-update",
        reset,
        Uuid::now_v7(),
    )
    .await;
    assert!(matches!(
        with_reset,
        Err(groups::GroupError::IdempotencyConflict)
    ));
}

/// Создание разговора, режим по умолчанию, атрибуты и архив.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn create_and_archive_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        create_validates_against_machine_catalog_with_distinct_codes,
        opencode_start_outside_the_machine_catalog_is_refused,
        opencode_start_inside_the_machine_catalog_works,
        opencode_start_with_no_catalog_is_not_blocked,
        opencode_model_switch_outside_the_catalog_is_refused,
        opencode_settings_change_works_after_the_model_left_the_catalog,
        opencode_resume_after_the_model_left_the_catalog_works,
        opencode_create_on_a_lost_sign_in_is_refused,
        opencode_resume_on_a_lost_sign_in_is_refused,
        create_is_idempotent_by_key,
        create_with_start_queues_start_execution_with_settings,
        new_conversation_has_queue_state_and_no_live_execution_hold,
        new_conversation_defaults_to_bypass_and_keeps_an_explicit_choice,
        session_without_a_chosen_mode_starts_as_owner_and_keeps_its_stored_value,
        pin_color_archive_title_roundtrip_and_emit_list_events,
        conversation_updated_carries_attributes_and_counts_and_never_volatile_fields,
        archived_conversations_leave_default_list_and_appear_in_archive,
        archiving_with_active_crunch_or_schedule_answers_409_unless_forced,
        idle_process_archives_without_a_warning_and_stays_alive,
        a_turn_in_progress_still_asks_before_archiving,
        the_lost_owner_is_no_turn_and_a_repeated_archive_answers_the_same,
        forced_archive_skips_claimed_jobs_and_rolls_back_every_effect,
    );
}

/// Группы, поиск по названию и страницы списка.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn groups_and_list_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        title_search_is_case_insensitive_and_escapes_like_wildcards,
        groups_are_many_to_many_and_counted,
        group_names_are_unique_case_insensitively,
        group_icon_is_set_on_create_changed_by_patch_and_checked,
        deleting_a_group_keeps_its_conversations,
        group_deletion_emits_conversation_updated_for_former_members_with_counts,
        list_pages_by_cursor_without_gaps,
        list_item_machine_is_id_and_name_only,
        list_item_carries_working_time_without_owner_waits,
        list_item_merges_overlapping_owner_waits,
    );
}

/// Чужие идентификаторы, отметки прочтения, рабочие папки и производные строки.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn access_read_and_workdir_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        foreign_conversation_ids_are_not_found,
        unread_marker_is_monotonic,
        read_marker_on_one_device_updates_unread_on_another_via_derived_changed,
        sibling_with_common_prefix_is_not_under_the_root,
        workdir_length_is_capped_with_a_validation_error,
        recent_workdirs_shows_last_three_from_remembered_table,
        projector_materialises_settings_and_crunch_without_attribute_event,
        missing_derived_rows_remain_listable_and_refresh_upserts,
        start_in_tx_preserves_resume_native_id_and_outbox_settings,
    );
}

/// Машины, их метрики и отчёты, лимиты и их история.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn machines_and_limits_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        machines_endpoint_lists_catalog_os_metrics_and_disk_warning,
        machines_endpoint_flags_limits_mismatch_and_stale_metrics,
        machines_endpoint_shows_a_journal_stop_until_its_cursor_passes,
        machines_endpoint_clears_sealed_warnings_after_a_local_state_reset,
        limits_endpoint_returns_current_reserve_flag_and_history_grouped_by_day_session_model,
        limits_history_has_five_hour_series_and_agent_breakdown,
        limits_history_reports_median_speed_per_model_for_today_and_the_period,
        machine_api_exposes_the_reported_home_and_an_old_worker_leaves_it_empty,
        catalog_changes_publish_new_harness_attributes_in_both_conversation_scopes,
        machine_report_cli_versions_reach_the_machine_snapshot,
        machine_report_slash_catalog_reaches_the_machine_snapshot,
        machine_report_keeps_the_per_model_facts,
    );
}

/// Ответы живого воркера: подсказки папок, история Claude и продолжение по ней.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn live_worker_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        workdir_suggestions_come_from_the_live_worker,
        workdir_suggestions_are_empty_without_a_capable_live_worker,
        suggestion_wait_is_bounded_and_answers_match_the_asking_machine,
        resume_history_starts_the_new_session_on_the_existing_native_id,
        resume_history_rejects_a_bad_id_another_harness_and_a_worker_without_the_capability,
        claude_histories_come_from_the_live_worker,
        claude_histories_are_empty_without_a_capable_live_worker,
    );
}

/// Пресеты инструкций и способность instructions_v1, закрепление в группе.
/// Случаи идут на одном приложении; перед каждым база возвращается к снимку.
#[tokio::test]
async fn presets_and_group_pin_cases() {
    let mut f = Fixture::new(canterlot_hub::testkit::db().await).await;
    run_cases!(&mut f, before = Fixture::reset;
        create_defaults_to_clean_preset,
        create_with_custom_preset_pins_current_revision,
        create_with_deleted_or_foreign_preset_is_profile_unknown,
        non_owner_preset_needs_instructions_v1,
        start_and_resume_check_instructions_v1_and_disconnect_is_unavailable,
        input_switching_preset_on_old_worker_shows_capability_hold,
        group_pin_is_scoped_ordered_and_idempotent,
        group_pin_survives_archive_and_unpin_is_idempotent,
        group_pin_requires_membership_and_emits_list_update,
        leaving_or_deleting_a_group_drops_its_group_pins,
        deleting_a_conversation_drops_its_group_pins,
    );
}
