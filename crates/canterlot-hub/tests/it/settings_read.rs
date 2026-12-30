//! Ограниченное чтение настроек: опись по роли, происхождение значений, страницы после
//! фильтрации прав и секретов, привязка продолжений к видимому срезу и доказательство
//! каталога OpenCode. Только чтение: предложения и решения проверяются отдельно.

use std::collections::BTreeSet;
use std::time::Duration;

use canterlot_hub::{
    config::{LimitsConfig, SessionToolsConfig},
    opencode_catalog::{self, OpenCodeSetting},
    session::{CAPABILITY_OPENCODE_CATALOG_V1, TestLease},
    session_tools::{self, Caller, ToolContext, ToolErrorCode},
    testkit,
};
use canterlot_proto::worker::v1::{
    OpenCodeAgentCatalog, OpenCodeCatalogModel, OpenCodeCatalogOverview, OpenCodeProviderInfo,
    control_down,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MARKER: &str = "sk-abcdefghijklmnop1234";
const MARKER_2: &str = "sk-zyxwvutsrqponmlk9876";
const PAGE_BYTES: usize = 32 * 1024;

const KINDS: &[&str] = &[
    "provider_billing",
    "limit_display",
    "limit_thresholds",
    "owner_reserve",
    "hibernate",
    "prompt_suggestions",
    "agent_reminders",
    "claude_auto_memory",
    "dictation_terms",
    "snippet",
    "schedule",
    "cloud_budget",
    "cloud_block",
];

struct Fixture {
    pool: PgPool,
    owner: Uuid,
    machine: Uuid,
    root: Caller,
    delegate: Caller,
    read_only: Caller,
    bypass: Caller,
    context: ToolContext,
    _dir: tempfile::TempDir,
}

async fn reader(
    pool: &PgPool,
    owner_id: Uuid,
    machine_id: Uuid,
    mode: &str,
    parent: Option<Uuid>,
    workdir: &str,
) -> Caller {
    let conversation_id = testkit::seed_conversation(pool, owner_id, machine_id).await;
    sqlx::query(
        "update conversations set permission_mode=$2, parent_conversation_id=$3,
            spawn_depth=case when $3::uuid is null then 0 else 1 end,
            harness='claude_code', workdir=$4 where id=$1",
    )
    .bind(conversation_id)
    .bind(mode)
    .bind(parent)
    .bind(workdir)
    .execute(pool)
    .await
    .unwrap();
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(execution_id)
    .bind(conversation_id)
    .execute(pool)
    .await
    .unwrap();
    Caller {
        owner_id,
        machine_id,
        conversation_id,
        execution_id,
        call_id: Uuid::now_v7(),
    }
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query(
            "insert into machines(id,owner_id,name,allowed_roots,memory_work_roots,capabilities)
             values($1,$2,'paper-mill','[\"/tmp\"]','[\"/tmp\"]','{memory_scope_v1}')",
        )
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
        let root = reader(&pool, owner, machine, "ask", None, "/tmp/project").await;
        let context = ToolContext {
            memory: Default::default(),
            pool: pool.clone(),
            config: std::sync::Arc::new(SessionToolsConfig::default()),
            limits: std::sync::Arc::new(LimitsConfig::default()),
            settle: session_tools::settle::SettleConfig {
                idle_quiet: Duration::from_secs(5),
                idle_background_max: Duration::from_secs(900),
                nudge_enabled: true,
            },
            alarms_enabled: true,
            nudge_enabled: true,
            routing_enabled: true,
            routing_stale: Duration::from_secs(1800),
            routing_queue_horizon: Duration::from_secs(6 * 3600),
            spawn_queue: Default::default(),
            guards: Default::default(),
            dispatcher: None,
            cloud: None,
            registry: deps.registry.clone(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        };
        Self {
            root,
            delegate: reader(
                &pool,
                owner,
                machine,
                "ask",
                Some(root.conversation_id),
                "/tmp/project",
            )
            .await,
            read_only: reader(&pool, owner, machine, "read_only", None, "/tmp/project").await,
            bypass: reader(&pool, owner, machine, "bypass", None, "/tmp/project").await,
            pool,
            owner,
            machine,
            context,
            _dir: dir,
        }
    }

    fn readers(&self) -> [Caller; 4] {
        [self.root, self.delegate, self.read_only, self.bypass]
    }

    async fn call_as(
        &self,
        mut caller: Caller,
        tool: &str,
        args: Value,
    ) -> Result<Value, session_tools::ToolError> {
        caller.call_id = Uuid::now_v7();
        session_tools::call(&self.context, &caller, tool, args).await
    }

    async fn read(&self, caller: Caller, args: Value) -> Value {
        self.call_as(caller, "settings.read", args)
            .await
            .unwrap_or_else(|error| {
                panic!("settings.read: {} / {}", error.code.as_str(), error.message)
            })
    }

    async fn seed_schedules(
        &self,
        ids: &[Uuid],
        domain: &str,
        label: &str,
        prompt: &str,
        precheck: Option<&str>,
    ) {
        self.seed_schedules_enabled(ids, domain, label, prompt, precheck, false)
            .await;
    }

    async fn seed_schedules_enabled(
        &self,
        ids: &[Uuid],
        domain: &str,
        label: &str,
        prompt: &str,
        precheck: Option<&str>,
        enabled: bool,
    ) {
        let target = json!({
            "kind":"new_session", "machine_id":self.machine, "workdir":"/tmp/w",
            "route":{"task_type":"bugfix"}, "permission_mode":"ask"
        });
        sqlx::query(
            "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,precheck,
                                   next_fire_at,memory_domain,created_at,enabled)
             select id,$2,$3,'0 3 * * *','UTC',$4,$5,$6,now() + interval '1 day',$7,now(),$8
               from unnest($1::uuid[]) as batch(id)",
        )
        .bind(ids)
        .bind(self.owner)
        .bind(label)
        .bind(target)
        .bind(prompt)
        .bind(precheck)
        .bind(domain)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn seed_snippets(
        &self,
        ids: &[Uuid],
        scope: &str,
        project_key: &str,
        title_prefix: &str,
        body_prefix: &str,
    ) {
        sqlx::query(
            "insert into message_snippets(id,owner_id,scope,project_key,title,body,position)
             select id,$2,$3,$4,$5 || ' ' || n,$6 || ' ' || n,n::int
               from unnest($1::uuid[]) with ordinality as batch(id,n)",
        )
        .bind(ids)
        .bind(self.owner)
        .bind(scope)
        .bind(project_key)
        .bind(title_prefix)
        .bind(body_prefix)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn seed_terms(&self, terms: &[(&str, &str)]) {
        for (position, (pattern, replacement)) in terms.iter().enumerate() {
            sqlx::query(
                "insert into dictation_terms(owner_id,position,pattern,replacement)
                 values($1,$2,$3,$4)",
            )
            .bind(self.owner)
            .bind(position as i32)
            .bind(*pattern)
            .bind(*replacement)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    fn worker(&self) -> TestLease {
        self.context
            .registry
            .connect_for_tests(self.machine, &[CAPABILITY_OPENCODE_CATALOG_V1.to_owned()])
    }

    async fn with_worker<T>(
        &self,
        worker: &mut TestLease,
        overview: OpenCodeCatalogOverview,
        call: impl std::future::Future<Output = T>,
    ) -> T {
        tokio::pin!(call);
        loop {
            tokio::select! {
                result = &mut call => return result,
                command = worker.commands().recv() => {
                    let Some(control_down::Msg::RequestOpencodeCatalog(request)) =
                        command.expect("worker command").msg
                    else {
                        panic!("expected an OpenCode catalog request");
                    };
                    let mut reply = overview.clone();
                    reply.request_id = request.request_id;
                    self.context.registry.finish_opencode_catalog(self.machine, reply);
                }
            }
        }
    }
}

fn ids(n: usize) -> Vec<Uuid> {
    (0..n).map(|_| Uuid::now_v7()).collect()
}

fn row<'a>(answer: &'a Value, id: &str) -> &'a Value {
    answer["settings"]
        .as_array()
        .expect("catalog settings")
        .iter()
        .find(|item| item["id"] == id)
        .unwrap_or_else(|| panic!("missing setting {id}"))
}

fn page_is_bounded(answer: &Value) {
    let bytes = serde_json::to_vec(answer).expect("json").len();
    assert!(bytes <= PAGE_BYTES, "response is {bytes} bytes");
}

fn snippet_ids(answer: &Value) -> Vec<String> {
    answer["snippets"]
        .as_array()
        .expect("snippets")
        .iter()
        .map(|row| row["id"].as_str().expect("snippet id").to_owned())
        .collect()
}

fn refresh_error(error: &session_tools::ToolError) -> bool {
    error.code == ToolErrorCode::InvalidArguments && error.message.contains("refresh_selection")
}

#[tokio::test]
async fn catalog_is_scoped_by_role_and_never_contains_objects_or_values() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let mut catalogs = Vec::new();
    for reader in f.readers() {
        let answer = f.read(reader, json!({})).await;
        assert!(serde_json::to_vec(&answer).unwrap().len() <= 8 * 1024);
        let settings = answer["settings"].as_array().expect("settings");
        let seen: BTreeSet<&str> = settings
            .iter()
            .map(|item| item["id"].as_str().expect("id"))
            .collect();
        assert_eq!(seen.len(), 13);
        for kind in KINDS {
            assert!(seen.contains(kind), "missing {kind}");
        }
        for item in settings {
            for field in [
                "id",
                "title",
                "description",
                "family",
                "family_title",
                "scope",
                "effect",
            ] {
                assert!(
                    item[field].as_str().is_some_and(|text| !text.is_empty()),
                    "missing {field}: {item}"
                );
            }
            assert!(item["actions"].as_array().is_some_and(|a| !a.is_empty()));
            for forbidden in [
                "value",
                "saved",
                "effective",
                "snippets",
                "schedules",
                "schema",
                "providers",
                "models",
            ] {
                assert!(item.get(forbidden).is_none(), "catalog leaks {forbidden}");
            }
        }
        assert!(answer["families"].is_object());
        assert!(
            answer["references"]
                .as_array()
                .is_some_and(|r| r.len() >= 4)
        );
        assert!(
            answer["exclusions"]
                .as_array()
                .is_some_and(|r| r.len() >= 5)
        );
        assert_eq!(answer["catalog_version"], 1);
        catalogs.push(answer);
    }
    assert_eq!(
        row(&catalogs[0], "hibernate")["actions"],
        json!(["read", "propose"])
    );
    assert_eq!(
        row(&catalogs[0], "hibernate")["actions"],
        row(&catalogs[3], "hibernate")["actions"]
    );
    for index in [1, 2] {
        for kind in KINDS.iter().filter(|kind| !kind.starts_with("cloud_")) {
            assert_eq!(
                row(&catalogs[0], kind)["actions"],
                json!(["read", "propose"])
            );
            assert_eq!(
                row(&catalogs[index], kind)["actions"],
                json!(["read"]),
                "{index}: {kind}"
            );
        }
    }

    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let narrowed = f.read(f.root, json!({})).await;
    assert_eq!(row(&narrowed, "hibernate")["actions"], json!(["read"]));
    sqlx::query("update conversations set permission_mode='ask' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        row(&f.read(f.root, json!({})).await, "hibernate")["actions"],
        json!(["read", "propose"])
    );

    let mut gone = f.delegate;
    gone.conversation_id = Uuid::now_v7();
    gone.execution_id = Uuid::now_v7();
    let error = f
        .call_as(gone, "settings.read", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.code, ToolErrorCode::SessionNotFound);
}

#[tokio::test]
async fn reads_report_source_saved_effective_and_unknown_without_mutation() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;

    let defaults = f.read(f.root, json!({"setting": "limit_thresholds"})).await;
    assert_eq!(defaults["source"], "default");
    assert_eq!(defaults["value"], defaults["effective"]);
    assert!(defaults["saved"].is_null());
    assert!(defaults["value"].is_object());
    assert!(defaults["value"]["warn_remaining_pct"].is_number());
    assert!(defaults["value"]["danger_remaining_pct"].is_number());
    assert!(
        defaults["value"].get("reserve_remaining_pct").is_none(),
        "limit_thresholds must expose only warn and danger: {defaults}"
    );
    assert_eq!(defaults["provenance"]["defaulted"], true);
    assert_eq!(
        defaults["provenance"]["default_name"],
        "hub_limit_thresholds_default"
    );
    assert!(
        defaults["observed_at"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
    );

    let reserve_defaults = f.read(f.root, json!({"setting": "owner_reserve"})).await;
    assert_eq!(reserve_defaults["source"], "default");
    assert_eq!(reserve_defaults["value"], reserve_defaults["effective"]);
    assert!(reserve_defaults["saved"].is_null());
    assert!(reserve_defaults["value"]["reserve_remaining_pct"].is_number());
    assert!(
        reserve_defaults["value"]
            .get("warn_remaining_pct")
            .is_none()
    );
    assert_eq!(reserve_defaults["provenance"]["defaulted"], true);
    assert_eq!(
        reserve_defaults["provenance"]["default_name"],
        "hub_weekly_reserve_default"
    );

    let limits = json!({
        "warn_remaining_pct": defaults["value"]["warn_remaining_pct"],
        "danger_remaining_pct": defaults["value"]["danger_remaining_pct"],
        "reserve_remaining_pct": reserve_defaults["value"]["reserve_remaining_pct"],
    });
    let inserted = sqlx::query(
        "insert into limit_settings(owner_id,warn_remaining_pct,danger_remaining_pct,reserve_remaining_pct)
         values($1,$2,$3,$4)",
    )
    .bind(f.owner)
    .bind(i16::try_from(limits["warn_remaining_pct"].as_i64().unwrap()).unwrap())
    .bind(i16::try_from(limits["danger_remaining_pct"].as_i64().unwrap()).unwrap())
    .bind(i16::try_from(limits["reserve_remaining_pct"].as_i64().unwrap()).unwrap())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(inserted.rows_affected(), 1);

    let stored = f.read(f.root, json!({"setting": "limit_thresholds"})).await;
    assert_eq!(stored["source"], "stored");
    assert_eq!(stored["saved"], stored["effective"]);
    assert_eq!(stored["saved"], stored["value"]);
    assert!(stored["value"].get("reserve_remaining_pct").is_none());
    assert_eq!(stored["provenance"]["defaulted"], false);
    assert_eq!(
        stored["value"], defaults["value"],
        "explicit equal value must stay distinguishable"
    );
    let stored_reserve = f.read(f.root, json!({"setting": "owner_reserve"})).await;
    assert_eq!(stored_reserve["source"], "stored");
    assert_eq!(stored_reserve["saved"], stored_reserve["effective"]);
    assert_eq!(stored_reserve["saved"], stored_reserve["value"]);
    assert_eq!(stored_reserve["value"], reserve_defaults["value"]);
    assert_eq!(stored_reserve["provenance"]["defaulted"], false);
    assert!(stored_reserve["value"].get("warn_remaining_pct").is_none());

    let suggestions = f
        .read(f.root, json!({"setting": "prompt_suggestions"}))
        .await;
    assert_eq!(suggestions["source"], "default");
    assert_eq!(suggestions["effective"], json!({"enabled": true}));
    assert_eq!(
        suggestions["provenance"]["effective_basis"],
        "session_enabled"
    );
    let delegated = f
        .read(f.delegate, json!({"setting": "prompt_suggestions"}))
        .await;
    assert_eq!(delegated["effective"], json!({"enabled": false}));
    assert_eq!(
        delegated["provenance"]["effective_basis"],
        "delegate_sessions_do_not_receive_suggestions"
    );

    for kind in ["cloud_budget", "cloud_block"] {
        let answer = f.read(f.root, json!({"setting": kind})).await;
        assert_eq!(answer["configured"], false);
        assert_eq!(answer["source"], "unconfigured");
        assert!(answer["value"].is_null());
        assert!(answer["saved"].is_null());
        assert!(answer["effective"].is_null());
        assert!(
            answer["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("not configured"))
        );
    }

    for args in [
        json!({"setting": "unknown_setting"}),
        json!({"setting": "hibernate", "snippet_id": Uuid::now_v7()}),
        json!({"setting": "hibernate", "after": {"idle_minutes": 30}}),
        json!({"setting": "hibernate", "limit": 1}),
        json!({"setting": "snippet", "limit": 0}),
        json!({"setting": "snippet", "limit": 51}),
        json!({"limit": 5}),
    ] {
        let error = f.call_as(f.root, "settings.read", args).await.unwrap_err();
        assert_eq!(error.code, ToolErrorCode::InvalidArguments, "{error:?}");
    }
    let requests: i64 =
        sqlx::query_scalar("select count(*) from requests where kind='settings_change'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn snippet_list_filters_before_page_and_keeps_old_shape() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let visible = ids(45);
    f.seed_snippets(&visible, "global", "", "Тетрадь", "Лист")
        .await;
    let secret = ids(1);
    f.seed_snippets(&secret, "global", "", "Секрет", MARKER)
        .await;
    let own = ids(1);
    f.seed_snippets(&own, "project", "/tmp/project", "Проект", "Свой")
        .await;
    let other = ids(1);
    f.seed_snippets(&other, "project", "/tmp/other", "Чужой", "Чужой лист")
        .await;
    let expected: Vec<String> = visible
        .iter()
        .chain(own.iter())
        .map(|id| id.to_string())
        .collect();
    assert_eq!(expected.len(), 46);

    for reader in f.readers() {
        let first = f.read(reader, json!({"setting": "snippet"})).await;
        page_is_bounded(&first);
        assert_eq!(first["value"], Value::Null);
        assert_eq!(first["revision"], 0);
        let first_ids = snippet_ids(&first);
        assert_eq!(first_ids.as_slice(), &expected[..20]);
        assert_eq!(first["snippets"].as_array().unwrap().len(), 20);
        assert_eq!(first["page"]["total"], 46);
        assert_eq!(first["page"]["count"], 20);
        assert_eq!(first["page"]["has_more"], true);
        assert!(!first.to_string().contains(MARKER));
        assert!(!first.to_string().contains("Секрет"));
        assert!(!first.to_string().contains("Чужой"));
        let token = first["next_cursor"].as_str().expect("cursor");
        assert_eq!(first["page"]["next_cursor"], token);
        assert!(!first_ids.contains(&own[0].to_string()));

        let repeat = f
            .read(reader, json!({"setting": "snippet", "limit": 20}))
            .await;
        assert_eq!(snippet_ids(&repeat), first_ids, "order must be stable");

        let mut collected: Vec<String> = first_ids.clone();
        let mut cursor = Value::String(token.to_owned());
        let mut pages = 1;
        loop {
            let next = f
                .read(reader, json!({"setting": "snippet", "cursor": cursor}))
                .await;
            page_is_bounded(&next);
            pages += 1;
            let page_ids = snippet_ids(&next);
            let start = collected.len();
            assert_eq!(
                page_ids.as_slice(),
                &expected[start..start + page_ids.len()],
                "page {pages} order"
            );
            for id in &page_ids {
                let parsed = Uuid::parse_str(id).unwrap();
                assert_ne!(parsed, secret[0]);
                assert_ne!(parsed, other[0]);
            }
            collected.extend(page_ids);
            assert_eq!(next["page"]["total"], 46);
            cursor = next["next_cursor"].clone();
            if cursor.is_null() {
                assert_eq!(next["page"]["has_more"], false);
                break;
            }
            assert_eq!(next["page"]["has_more"], true);
            assert_eq!(next["page"]["next_cursor"], cursor);
        }
        assert_eq!(pages, 3);
        assert_eq!(collected, expected);
        assert_eq!(collected.last(), Some(&own[0].to_string()));
        assert!(!collected.contains(&secret[0].to_string()));
        assert!(!collected.contains(&other[0].to_string()));

        let too_large = f
            .read(reader, json!({"setting": "snippet", "limit": 50}))
            .await;
        page_is_bounded(&too_large);
        assert_eq!(snippet_ids(&too_large), expected);
        assert_eq!(too_large["page"]["count"], 46);
        assert_eq!(too_large["page"]["total"], 46);
        assert_eq!(too_large["page"]["has_more"], false);
        assert!(too_large["next_cursor"].is_null());
        assert!(!too_large.to_string().contains("Секрет"));
        assert!(!too_large.to_string().contains("Чужой"));

        let missing = f
            .call_as(
                reader,
                "settings.read",
                json!({"setting": "snippet", "snippet_id": Uuid::now_v7()}),
            )
            .await
            .unwrap_err();
        assert_eq!(missing.code, ToolErrorCode::InvalidArguments);
        for hidden in [secret[0], other[0]] {
            let refused = f
                .call_as(
                    reader,
                    "settings.read",
                    json!({"setting": "snippet", "snippet_id": hidden}),
                )
                .await
                .unwrap_err();
            assert_eq!(refused.code, ToolErrorCode::InvalidArguments);
            assert_eq!(refused.message, missing.message);
        }
        let detail = f
            .read(reader, json!({"setting": "snippet", "snippet_id": own[0]}))
            .await;
        assert_eq!(detail["value"]["title"], "Проект 1");
        assert_eq!(detail["value"]["body"], "Свой 1");
    }

    // Скрытая правка и скрытая заготовка не меняют видимый курсор; видимая правка отзывает его.
    let first = f.read(f.root, json!({"setting": "snippet"})).await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(snippet_ids(&first).as_slice(), &expected[..20]);
    let updated = sqlx::query(
        "update message_snippets set body=$2, revision=revision+1
          where owner_id=$1 and id=$3",
    )
    .bind(f.owner)
    .bind(MARKER_2)
    .bind(secret[0])
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1);
    let (secret_title, secret_body, secret_revision): (String, String, i64) = sqlx::query_as(
        "select title, body, revision from message_snippets where id=$1 and owner_id=$2",
    )
    .bind(secret[0])
    .bind(f.owner)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(secret_title, "Секрет 1");
    assert_eq!(secret_body, MARKER_2);
    assert_eq!(secret_revision, 2);
    f.seed_snippets(&ids(1), "project", "/tmp/other", "Ещё чужой", "Чужой")
        .await;

    let resume = f
        .read(
            f.root,
            json!({"setting": "snippet", "cursor": cursor.clone()}),
        )
        .await;
    page_is_bounded(&resume);
    assert_eq!(snippet_ids(&resume).as_slice(), &expected[20..40]);
    assert_eq!(resume["page"]["total"], 46);
    assert_eq!(resume["page"]["has_more"], true);
    assert!(!resume.to_string().contains(MARKER_2));
    assert!(!resume.to_string().contains("Секрет"));
    assert!(!resume.to_string().contains("Чужой"));
    let mismatch = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "cursor": cursor.clone(), "limit": 5}),
        )
        .await
        .unwrap_err();
    assert_eq!(mismatch.code, ToolErrorCode::InvalidArguments);
    assert!(mismatch.message.contains("does not match"));

    let visible_new = ids(1);
    f.seed_snippets(&visible_new, "global", "", "Новая", "Лист")
        .await;
    let stale = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");

    let first = f.read(f.root, json!({"setting": "snippet"})).await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let cross = f
        .call_as(
            f.delegate,
            "settings.read",
            json!({"setting": "snippet", "cursor": cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&cross), "{cross:?}");
    let mixed = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "schedule", "cursor": cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&mixed), "{mixed:?}");
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let role_changed = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&role_changed), "{role_changed:?}");
}

#[tokio::test]
async fn dictation_terms_filter_secrets_and_bind_pages_to_visible_revision() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let mut terms = Vec::new();
    let pairs: Vec<(String, String)> = (0..25)
        .map(|index| (format!("термин-{index:02}"), format!("term-{index:02}")))
        .collect();
    for (pattern, replacement) in &pairs {
        terms.push((pattern.as_str(), replacement.as_str()));
    }
    terms.push(("секрет", MARKER));
    terms.push((MARKER_2, "hidden"));
    f.seed_terms(&terms).await;

    let first = f.read(f.root, json!({"setting": "dictation_terms"})).await;
    page_is_bounded(&first);
    assert_eq!(first["value"]["terms"].as_array().unwrap().len(), 20);
    assert_eq!(first["terms_read"]["offset"], 0);
    assert_eq!(first["terms_read"]["end"], 20);
    assert_eq!(first["terms_read"]["total_items"], 25);
    assert_eq!(first["terms_read"]["complete"], false);
    assert_eq!(first["value_complete"], false);
    assert!(!first.to_string().contains(MARKER));
    let revision = first["revision"].as_i64().unwrap();
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();

    let second = f
        .read(
            f.root,
            json!({"setting": "dictation_terms", "cursor": cursor.clone()}),
        )
        .await;
    page_is_bounded(&second);
    assert_eq!(second["value"]["terms"].as_array().unwrap().len(), 5);
    assert_eq!(second["terms_read"]["complete"], true);
    assert!(second["next_cursor"].is_null());
    assert_eq!(second["revision"].as_i64(), Some(revision));

    let limit = f
        .read(f.root, json!({"setting": "dictation_terms", "limit": 10}))
        .await;
    assert_eq!(limit["value"]["terms"].as_array().unwrap().len(), 10);
    assert_eq!(limit["terms_read"]["total_items"], 25);

    // Скрытая правка не меняет видимую ревизию и продолжение.
    sqlx::query("update dictation_terms set replacement=$2 where owner_id=$1 and pattern='секрет'")
        .bind(f.owner)
        .bind(format!("{MARKER}extra"))
        .execute(&f.pool)
        .await
        .unwrap();
    let hidden_changed = f
        .read(
            f.root,
            json!({"setting": "dictation_terms", "cursor": cursor.clone()}),
        )
        .await;
    assert_eq!(hidden_changed["revision"].as_i64(), Some(revision));
    assert!(!hidden_changed.to_string().contains(MARKER));

    // Видимая правка отзывает старое продолжение и меняет ревизию.
    sqlx::query(
        "update dictation_terms set replacement='changed' where owner_id=$1 and pattern='термин-00'",
    )
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let stale = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "dictation_terms", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");

    let fresh = f
        .read(f.root, json!({"setting": "dictation_terms", "limit": 1}))
        .await;
    let fresh_cursor = fresh["next_cursor"].as_str().unwrap().to_owned();
    let mixed = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "cursor": fresh_cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&mixed), "{mixed:?}");
    let cross = f
        .call_as(
            f.delegate,
            "settings.read",
            json!({"setting": "dictation_terms", "cursor": fresh_cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&cross), "{cross:?}");
    let mismatch = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "dictation_terms", "cursor": fresh_cursor, "limit": 2}),
        )
        .await
        .unwrap_err();
    assert_eq!(mismatch.code, ToolErrorCode::InvalidArguments);
    assert!(mismatch.message.contains("does not match"));
}

#[tokio::test]
async fn long_snippet_body_is_losslessly_paged_and_bound_to_revision() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let id = Uuid::now_v7();
    let body = format!("A{}Последний лист", "я".repeat(50_000));
    f.seed_snippets(&[id], "global", "", "Длинная", "x").await;
    sqlx::query("update message_snippets set body=$2 where id=$1")
        .bind(id)
        .bind(&body)
        .execute(&f.pool)
        .await
        .unwrap();

    let first = f
        .read(f.root, json!({"setting": "snippet", "snippet_id": id}))
        .await;
    page_is_bounded(&first);
    assert_eq!(first["value"]["title"], "Длинная 1");
    assert!(first["value"].get("body").is_none());
    assert_eq!(first["value_complete"], false);
    assert_eq!(first["read_proof"], Value::Null);
    assert_eq!(first["text_read"]["complete"], false);
    assert_eq!(first["text_read"]["offset"], 0);
    assert!(first["text_read"]["content"].as_str().unwrap().len() < body.len());
    assert_eq!(first["text_read"]["sha256"].as_str().unwrap().len(), 64);
    assert!(!first.to_string().contains("Последний лист"));
    let revision = first["revision"].as_i64().unwrap();
    let mut cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let mut content = first["text_read"]["content"].as_str().unwrap().to_owned();
    let mut pages = 1;
    loop {
        let page = f
            .read(
                f.root,
                json!({"setting": "snippet", "snippet_id": id, "cursor": cursor.clone()}),
            )
            .await;
        page_is_bounded(&page);
        pages += 1;
        assert_eq!(page["revision"].as_i64(), Some(revision));
        let read = &page["text_read"];
        assert_eq!(read["offset"].as_u64().unwrap() as usize, content.len());
        content.push_str(read["content"].as_str().unwrap());
        if read["complete"] == true {
            assert!(page["next_cursor"].is_null());
            assert_eq!(page["value_complete"], true);
            assert!(
                page["read_proof"].is_string(),
                "final text page has proof: {page}"
            );
            break;
        }
        assert_eq!(read["complete"], false);
        cursor = page["next_cursor"].as_str().unwrap().to_owned();
        assert!(pages < 40, "pagination did not finish");
    }
    assert_eq!(content, body);
    assert_eq!(
        pages,
        first["text_read"]["parts"].as_u64().unwrap() as usize
    );

    // Продолжение привязано к предмету, разговору, правам и ревизии.
    let first = f
        .read(f.root, json!({"setting": "snippet", "snippet_id": id}))
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let other = Uuid::now_v7();
    f.seed_snippets(&[other], "global", "", "Другая", "x").await;
    let wrong_object = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "snippet_id": other, "cursor": cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&wrong_object), "{wrong_object:?}");
    let cross = f
        .call_as(
            f.delegate,
            "settings.read",
            json!({"setting": "snippet", "snippet_id": id, "cursor": cursor.clone()}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&cross), "{cross:?}");
    sqlx::query("update message_snippets set body=$2,revision=revision+1 where id=$1")
        .bind(id)
        .bind(format!("{body}! "))
        .execute(&f.pool)
        .await
        .unwrap();
    let stale = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "snippet_id": id, "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");

    let first = f
        .read(f.root, json!({"setting": "snippet", "snippet_id": id}))
        .await;
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(f.root.conversation_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let role_changed = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "snippet", "snippet_id": id, "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&role_changed), "{role_changed:?}");
}

#[tokio::test]
async fn schedule_list_uses_visible_scope_and_revision() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let visible = ids(25);
    f.seed_schedules(&visible, "work", "Работа", "Безопасный текст", None)
        .await;
    f.seed_schedules(&ids(2), "work", "Тайна", MARKER, None)
        .await;
    f.seed_schedules(&ids(2), "work", MARKER_2, "Безопасный текст", None)
        .await;
    f.seed_schedules(&ids(3), "personal", "Личное", "Другой домен", None)
        .await;

    let first = f.read(f.root, json!({"setting": "schedule"})).await;
    page_is_bounded(&first);
    assert_eq!(first["schedules"].as_array().unwrap().len(), 20);
    assert_eq!(first["page"]["total"], 25);
    assert!(!first.to_string().contains(MARKER));
    assert!(!first.to_string().contains(MARKER_2));
    assert!(!first.to_string().contains("Другой домен"));
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let rest = f
        .read(
            f.root,
            json!({"setting": "schedule", "cursor": cursor.clone()}),
        )
        .await;
    assert_eq!(rest["schedules"].as_array().unwrap().len(), 5);
    assert!(rest["next_cursor"].is_null());
    let all_safe = f
        .read(f.root, json!({"setting": "schedule", "limit": 50}))
        .await;
    assert_eq!(all_safe["schedules"].as_array().unwrap().len(), 25);

    let detail = f
        .read(
            f.root,
            json!({"setting": "schedule", "schedule_id": visible[0]}),
        )
        .await;
    assert_eq!(detail["value"]["prompt"], "Безопасный текст");
    assert!(detail["value"].get("precheck").is_none());
    let revision = detail["revision"].as_i64().unwrap();

    // Скрытая предпроверка владельца обновляется штатным путём, но агент видит ту же версию.
    let mut conn = f.pool.acquire().await.unwrap();
    let current = canterlot_hub::schedules::get(&mut conn, f.owner, visible[0])
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let patch = canterlot_hub::schedules::PatchSchedule {
        base_revision: current.revision,
        name: None,
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: Some(Some("echo owner-only-precheck".into())),
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: None,
    };
    canterlot_hub::schedules::update(
        &f.pool,
        f.owner,
        visible[0],
        "precheck-change",
        patch,
        chrono::Utc::now(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let after_hidden = f
        .read(
            f.root,
            json!({"setting": "schedule", "schedule_id": visible[0]}),
        )
        .await;
    assert_eq!(after_hidden["revision"].as_i64(), Some(revision));
    let mut before_value = detail["value"].clone();
    let mut after_value = after_hidden["value"].clone();
    before_value.as_object_mut().unwrap().remove("next_fires");
    after_value.as_object_mut().unwrap().remove("next_fires");
    assert_eq!(after_value, before_value);
    assert!(!after_hidden.to_string().contains("owner-only-precheck"));
    let resumed = f
        .read(
            f.root,
            json!({"setting": "schedule", "cursor": cursor.clone()}),
        )
        .await;
    assert_eq!(resumed["schedules"].as_array().unwrap().len(), 5);

    // Видимая правка меняет ревизию и отзывает старое продолжение.
    let mut conn = f.pool.acquire().await.unwrap();
    let current = canterlot_hub::schedules::get(&mut conn, f.owner, visible[0])
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let patch = canterlot_hub::schedules::PatchSchedule {
        base_revision: current.revision,
        name: None,
        cron: None,
        timezone: None,
        target: None,
        prompt: Some("Новый видимый текст".into()),
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: None,
    };
    canterlot_hub::schedules::update(
        &f.pool,
        f.owner,
        visible[0],
        "prompt-change",
        patch,
        chrono::Utc::now(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    let changed = f
        .read(
            f.root,
            json!({"setting": "schedule", "schedule_id": visible[0]}),
        )
        .await;
    assert_ne!(changed["revision"].as_i64(), Some(revision));
    assert_eq!(changed["value"]["prompt"], "Новый видимый текст");
    let stale = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "schedule", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");

    let personal = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "schedule", "schedule_id": Uuid::now_v7()}),
        )
        .await
        .unwrap_err();
    let work_hidden = sqlx::query_scalar::<_, Uuid>(
        "select id from schedules where owner_id=$1 and memory_domain='work' and prompt=$2 limit 1",
    )
    .bind(f.owner)
    .bind(MARKER)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    let refused = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "schedule", "schedule_id": work_hidden}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.message, personal.message);
}

fn opencode_overview(
    available: Vec<OpenCodeCatalogModel>,
    selected: &[&str],
    local: &OpenCodeSetting,
) -> OpenCodeCatalogOverview {
    let mut counts: std::collections::BTreeMap<String, (u32, u32)> = Default::default();
    for row in &available {
        let (provider, _) = row.id.split_once('/').expect("qualified model");
        let entry = counts.entry(provider.to_owned()).or_default();
        entry.0 += 1;
        entry.1 += u32::from(row.free == Some(true));
    }
    OpenCodeCatalogOverview {
        providers: counts
            .into_iter()
            .map(|(id, (models, free))| OpenCodeProviderInfo { id, models, free })
            .collect(),
        local: Some(local.to_message()),
        models: selected.iter().map(|id| (*id).into()).collect(),
        agent_catalog: Some(OpenCodeAgentCatalog { models: available }),
        ..Default::default()
    }
}

fn model(id: impl Into<String>, free: Option<bool>) -> OpenCodeCatalogModel {
    OpenCodeCatalogModel {
        id: id.into(),
        free,
    }
}

#[tokio::test]
async fn opencode_evidence_controls_counts_and_old_worker_stays_unknown() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    sqlx::query("update machines set name=$2 where id=$1")
        .bind(f.machine)
        .bind(MARKER)
        .execute(&f.pool)
        .await
        .unwrap();
    let saved = OpenCodeSetting {
        providers: vec!["paper".into(), MARKER.into()],
        provider_models: [
            ("paper".into(), vec!["sample*".into(), format!("{MARKER}*")]),
            (MARKER.into(), vec!["ordinary*".into()]),
        ]
        .into(),
        only_free: true,
        default_model: Some(format!("{MARKER}/ordinary")),
    }
    .canonical()
    .expect("valid synthetic filter");
    let mut conn = f.pool.acquire().await.unwrap();
    opencode_catalog::save(&mut conn, f.machine, Some(&saved))
        .await
        .unwrap();
    drop(conn);
    let projected = OpenCodeSetting {
        providers: vec!["paper".into()],
        provider_models: [("paper".into(), vec!["sample*".into()])].into(),
        only_free: true,
        default_model: None,
    };
    let revision = opencode_catalog::revision(Some(&projected));

    let local = OpenCodeSetting {
        providers: vec![MARKER.into()],
        provider_models: [(MARKER.into(), vec!["model*".into()])].into(),
        ..Default::default()
    };
    let selected = ["paper/sample"];
    let visible = vec![
        model("paper/sample", Some(true)),
        model("paper/standard", Some(false)),
        model("wood/standard", None),
    ];
    let mut old = opencode_overview(visible.clone(), &selected, &local);
    old.agent_catalog = None;
    let mut worker = f.worker();
    let old_view = f
        .with_worker(
            &mut worker,
            old,
            f.call_as(f.root, "settings.opencode", json!({})),
        )
        .await
        .unwrap();
    assert_eq!(old_view["machine_id"], f.machine.to_string());
    assert_eq!(old_view["machine_name"], f.machine.to_string());
    assert_eq!(old_view["setting"], json!(projected));
    assert_eq!(old_view["revision"], revision);
    assert_eq!(
        old_view["providers"],
        json!([
            {"id":"paper","models":null,"free":null},
            {"id":"wood","models":null,"free":null}
        ])
    );
    assert_eq!(
        old_view["local"],
        json!({"providers": [], "provider_models": {}, "only_free": false, "default_model": null})
    );
    assert_eq!(old_view["models"], 1);
    assert!(old_view["read_proof"].is_string());
    assert!(!old_view.to_string().contains(MARKER));

    let mut fresh = opencode_overview(visible.clone(), &selected, &OpenCodeSetting::default());
    fresh.agent_catalog.as_mut().unwrap().models.extend([
        model(format!("paper/{MARKER}-0"), Some(true)),
        model(format!("{MARKER}/ordinary"), None),
    ]);
    let first = f
        .with_worker(
            &mut worker,
            fresh.clone(),
            f.call_as(f.root, "settings.opencode", json!({})),
        )
        .await
        .unwrap();
    page_is_bounded(&first);
    assert_eq!(
        first["providers"],
        json!([
            {"id":"paper","models":2,"free":1},
            {"id":"wood","models":1,"free":0}
        ])
    );
    assert_eq!(first["revision"], revision);
    assert!(first["read_proof"].is_string());
    assert!(!first.to_string().contains(MARKER));

    let mut hidden_changed = fresh.clone();
    hidden_changed
        .agent_catalog
        .as_mut()
        .unwrap()
        .models
        .push(model(format!("paper/{MARKER}-1"), Some(true)));
    hidden_changed.providers.push(OpenCodeProviderInfo {
        id: MARKER.to_owned(),
        models: 9,
        free: 9,
    });
    let second = f
        .with_worker(
            &mut worker,
            hidden_changed,
            f.call_as(f.root, "settings.opencode", json!({})),
        )
        .await
        .unwrap();
    assert!(second["read_proof"].is_string());
    let mut first_view = first.clone();
    let mut second_view = second.clone();
    first_view.as_object_mut().unwrap().remove("read_proof");
    second_view.as_object_mut().unwrap().remove("read_proof");
    assert_eq!(
        first_view, second_view,
        "hidden catalog rows changed agent view"
    );

    // Страница OpenCode ограничена, курсор привязан к видимому срезу.
    let mut paged_setting = projected.clone();
    paged_setting.providers = (0..25).map(|index| format!("paper-{index:02}")).collect();
    paged_setting.provider_models.clear();
    let mut conn = f.pool.acquire().await.unwrap();
    opencode_catalog::save(&mut conn, f.machine, Some(&paged_setting))
        .await
        .unwrap();
    drop(conn);
    let paged_old = opencode_overview(
        vec![model("paper/sample", Some(true))],
        &selected,
        &OpenCodeSetting::default(),
    );
    let first_page = f
        .with_worker(
            &mut worker,
            paged_old.clone(),
            f.call_as(f.root, "settings.opencode", json!({"limit": 10})),
        )
        .await
        .unwrap();
    page_is_bounded(&first_page);
    assert_eq!(first_page["page"]["total"], 26);
    assert_eq!(first_page["page"]["count"], 10);
    assert_eq!(first_page["read_proof"], Value::Null);
    let cursor = first_page["next_cursor"].as_str().unwrap().to_owned();
    let mut hidden_old = paged_old.clone();
    hidden_old
        .agent_catalog
        .as_mut()
        .unwrap()
        .models
        .push(model(format!("paper/{MARKER}-9"), None));
    let resume = f
        .with_worker(
            &mut worker,
            hidden_old,
            f.call_as(
                f.root,
                "settings.opencode",
                json!({"cursor": cursor.clone(), "limit": 10}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(resume["page"]["count"], 10);
    let mut visible_old = opencode_overview(
        vec![
            model("paper/sample", Some(true)),
            model("paper/new-visible", Some(false)),
        ],
        &selected,
        &OpenCodeSetting::default(),
    );
    visible_old.local = None;
    let stale = f
        .with_worker(
            &mut worker,
            visible_old,
            f.call_as(
                f.root,
                "settings.opencode",
                json!({"cursor": cursor.clone(), "limit": 10}),
            ),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");
    let cross = f
        .with_worker(
            &mut worker,
            paged_old.clone(),
            f.call_as(
                f.delegate,
                "settings.opencode",
                json!({"cursor": cursor.clone(), "limit": 10}),
            ),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&cross), "{cross:?}");
}

#[tokio::test]
async fn reads_do_not_open_cards_and_an_old_propose_flow_still_works() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let current = f.read(f.root, json!({"setting": "hibernate"})).await;
    let proposal = json!({
        "setting": "hibernate",
        "after": {"idle_minutes": 30},
        "reason": "Проверить совместимость",
        "base_revision": current["revision"],
    });
    let response = f
        .call_as(f.root, "settings.propose", proposal)
        .await
        .unwrap();
    assert_eq!(response["status"], "pending_approval");
    let cards: i64 =
        sqlx::query_scalar("select count(*) from requests where kind='settings_change'")
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(cards, 1);
}

fn empty_schedule_patch(base_revision: i64) -> canterlot_hub::schedules::PatchSchedule {
    canterlot_hub::schedules::PatchSchedule {
        base_revision,
        name: None,
        cron: None,
        timezone: None,
        target: None,
        prompt: None,
        precheck: None,
        precheck_timeout_seconds: None,
        catch_up_minutes: None,
        overlap: None,
        title_template: None,
        native_auto_revision: None,
        go_intent: None,
    }
}

async fn patch_schedule(
    f: &Fixture,
    id: Uuid,
    key: &str,
    edit: impl FnOnce(&mut canterlot_hub::schedules::PatchSchedule),
) {
    let mut conn = f.pool.acquire().await.unwrap();
    let current = canterlot_hub::schedules::get(&mut conn, f.owner, id)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let mut patch = empty_schedule_patch(current.revision);
    edit(&mut patch);
    canterlot_hub::schedules::update(
        &f.pool,
        f.owner,
        id,
        key,
        patch,
        chrono::Utc::now(),
        Uuid::now_v7(),
    )
    .await
    .unwrap();
}

async fn raw_schedule_revision(f: &Fixture, id: Uuid) -> (i64, Option<String>) {
    sqlx::query_as("select revision, precheck from schedules where id=$1")
        .bind(id)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

async fn visible_schedule_revision_detail_and_list(f: &Fixture, id: Uuid) -> i64 {
    let detail = f
        .read(f.root, json!({"setting": "schedule", "schedule_id": id}))
        .await;
    assert!(
        detail["value"].get("precheck").is_none(),
        "precheck leaked: {detail}"
    );
    assert!(
        !detail.to_string().contains("echo hidden"),
        "hidden precheck leaked: {detail}"
    );
    let revision = detail["revision"].as_i64().unwrap();
    assert!(
        revision >= 1,
        "visible revision must stay positive: {detail}"
    );
    let list = f
        .read(f.root, json!({"setting": "schedule", "limit": 50}))
        .await;
    let item = list["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == json!(id))
        .unwrap_or_else(|| panic!("schedule missing from list: {list}"));
    assert_eq!(
        item["revision"], detail["revision"],
        "list and detail disagree for {id}"
    );
    for field in [
        "name",
        "enabled",
        "cron",
        "timezone",
        "go_intent",
        "go_account",
    ] {
        assert_eq!(
            item[field], detail["value"][field],
            "list field {field} differs from detail"
        );
    }
    revision
}

async fn resume_schedule_list(f: &Fixture, cursor: &str, expected: &Value) {
    let resumed = f
        .read(f.root, json!({"setting": "schedule", "cursor": cursor}))
        .await;
    assert_eq!(
        resumed["schedules"], *expected,
        "visible schedule continuation changed after a hidden edit"
    );
}

#[tokio::test]
async fn schedule_visible_revision_survives_hidden_changes_and_event_pruning() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let id = Uuid::now_v7();
    let other = Uuid::now_v7();
    f.seed_schedules(&[id, other], "work", "Видимое", "Безопасный текст", None)
        .await;

    let (raw, precheck) = raw_schedule_revision(&f, id).await;
    assert_eq!((raw, precheck.as_deref()), (1, None));
    let baseline = visible_schedule_revision_detail_and_list(&f, id).await;
    assert_eq!(baseline, 1);

    let first_page = f
        .read(f.root, json!({"setting": "schedule", "limit": 1}))
        .await;
    let cursor = first_page["next_cursor"]
        .as_str()
        .expect("schedule list continuation")
        .to_owned();
    let baseline_second = f
        .read(
            f.root,
            json!({"setting": "schedule", "limit": 1, "cursor": cursor.clone()}),
        )
        .await;
    let expected_second = baseline_second["schedules"].clone();

    // Последовательные скрытые правки, включая очистку предпроверки.
    for (index, next) in [Some("echo hidden one"), Some("echo hidden two"), None]
        .into_iter()
        .enumerate()
    {
        patch_schedule(&f, id, &format!("hidden-{index}"), |patch| {
            patch.precheck = Some(next.map(str::to_owned));
        })
        .await;
        let (raw, stored) = raw_schedule_revision(&f, id).await;
        assert_eq!(raw, 2 + index as i64, "raw PWA revision moved");
        assert_eq!(stored.as_deref(), next);
        assert_eq!(
            visible_schedule_revision_detail_and_list(&f, id).await,
            baseline
        );
        resume_schedule_list(&f, &cursor, &expected_second).await;
    }

    // Частичная и полная очистка журнала не должна возвращать сырую ревизию.
    let events: i64 = sqlx::query_scalar(
        "select count(*) from events where kind='schedule_changed' and payload->>'id'=$1",
    )
    .bind(id.to_string())
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(events, 3);
    sqlx::query(
        "delete from events where id = (
           select id from events where kind='schedule_changed' and payload->>'id'=$1
            order by scope_seq limit 1)",
    )
    .bind(id.to_string())
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        visible_schedule_revision_detail_and_list(&f, id).await,
        baseline
    );
    resume_schedule_list(&f, &cursor, &expected_second).await;

    sqlx::query("delete from events where kind='schedule_changed' and payload->>'id'=$1")
        .bind(id.to_string())
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        visible_schedule_revision_detail_and_list(&f, id).await,
        baseline
    );
    resume_schedule_list(&f, &cursor, &expected_second).await;

    for (index, next) in [Some("echo after prune"), None].into_iter().enumerate() {
        patch_schedule(&f, id, &format!("after-prune-{index}"), |patch| {
            patch.precheck = Some(next.map(str::to_owned));
        })
        .await;
        let (raw, stored) = raw_schedule_revision(&f, id).await;
        assert_eq!(raw, 5 + index as i64);
        assert_eq!(stored.as_deref(), next);
        assert_eq!(
            visible_schedule_revision_detail_and_list(&f, id).await,
            baseline
        );
        resume_schedule_list(&f, &cursor, &expected_second).await;
    }

    // Видимая правка при непустой предпроверке двигает ровно одну видимую ревизию.
    patch_schedule(&f, id, "keep-precheck", |patch| {
        patch.precheck = Some(Some("echo kept while visible".into()));
    })
    .await;
    assert_eq!(raw_schedule_revision(&f, id).await.0, 7);
    assert_eq!(
        visible_schedule_revision_detail_and_list(&f, id).await,
        baseline
    );

    patch_schedule(&f, id, "visible-edit", |patch| {
        patch.prompt = Some("Видимый текст после скрытых правок".into());
    })
    .await;
    let (raw, stored) = raw_schedule_revision(&f, id).await;
    assert_eq!(raw, 8);
    assert_eq!(stored.as_deref(), Some("echo kept while visible"));
    assert_eq!(
        visible_schedule_revision_detail_and_list(&f, id).await,
        baseline + 1
    );
    let detail = f
        .read(f.root, json!({"setting": "schedule", "schedule_id": id}))
        .await;
    assert_eq!(
        detail["value"]["prompt"],
        "Видимый текст после скрытых правок"
    );
    let stale = f
        .call_as(
            f.root,
            "settings.read",
            json!({"setting": "schedule", "cursor": cursor}),
        )
        .await
        .unwrap_err();
    assert!(refresh_error(&stale), "{stale:?}");

    // Новое продолжение после видимой правки переживает следующую скрытую очистку.
    let next_page = f
        .read(f.root, json!({"setting": "schedule", "limit": 1}))
        .await;
    let next_cursor = next_page["next_cursor"]
        .as_str()
        .expect("fresh schedule continuation")
        .to_owned();
    let next_second = f
        .read(
            f.root,
            json!({"setting": "schedule", "limit": 1, "cursor": next_cursor.clone()}),
        )
        .await;
    let expected_next_second = next_second["schedules"].clone();
    patch_schedule(&f, id, "clear-after-visible", |patch| {
        patch.precheck = Some(None);
    })
    .await;
    let (raw, stored) = raw_schedule_revision(&f, id).await;
    assert_eq!((raw, stored.as_deref()), (9, None));
    assert_eq!(
        visible_schedule_revision_detail_and_list(&f, id).await,
        baseline + 1
    );
    resume_schedule_list(&f, &next_cursor, &expected_next_second).await;
}

#[tokio::test]
async fn schedule_visible_revision_tracks_visible_writes_and_ignores_runtime_fields() {
    let pool = testkit::db().await;
    let f = Fixture::new(pool).await;
    let id = Uuid::now_v7();
    f.seed_schedules_enabled(&[id], "work", "Видимое", "Текст", None, true)
        .await;

    // Служебные поля не меняют видимую ревизию.
    sqlx::query(
        "update schedules set next_fire_at=next_fire_at + interval '5 minutes',
                updated_at=clock_timestamp(), last_failure_push_at=clock_timestamp(),
                agent_origin=true, agent_origin_harness='claude_code',
                agent_origin_mode='ask', agent_origin_machine_id=$2
          where id=$1",
    )
    .bind(id)
    .bind(f.machine)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(raw_schedule_revision(&f, id).await.0, 1);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 1);

    // Скрытая правка меняет сырую ревизию, но не видимую; журнал затем очищается.
    patch_schedule(&f, id, "hidden-before-writes", |patch| {
        patch.precheck = Some(Some("echo hidden write".into()));
    })
    .await;
    assert_eq!(raw_schedule_revision(&f, id).await.0, 2);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 1);
    sqlx::query("delete from events where kind='schedule_changed' and payload->>'id'=$1")
        .bind(id.to_string())
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 1);

    // Пауза и возобновление штатным путём двигают видимую ревизию на единицу.
    let paused = canterlot_hub::schedules::set_enabled(
        &f.pool,
        f.owner,
        id,
        "pause-visible",
        false,
        2,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!((paused.revision, paused.enabled), (3, false));
    assert_eq!(raw_schedule_revision(&f, id).await.0, 3);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 2);
    let resumed = canterlot_hub::schedules::set_enabled(
        &f.pool,
        f.owner,
        id,
        "resume-visible",
        true,
        3,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!((resumed.revision, resumed.enabled), (4, true));
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 3);
    // Повтор того же состояния двигает только сырую ревизию, видимая стоит на месте.
    let same_state = canterlot_hub::schedules::set_enabled(
        &f.pool,
        f.owner,
        id,
        "resume-same-state",
        true,
        4,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!((same_state.revision, same_state.enabled), (5, true));
    assert_eq!(raw_schedule_revision(&f, id).await.0, 5);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 3);
    sqlx::query("delete from events where kind='schedule_changed' and payload->>'id'=$1")
        .bind(id.to_string())
        .execute(&f.pool)
        .await
        .unwrap();

    // Тот же SQL, что у приостановки из quota_lifecycle.
    sqlx::query(
        "update schedules set enabled=false, revision=revision+1, updated_at=clock_timestamp()
          where id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(raw_schedule_revision(&f, id).await.0, 6);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 4);

    sqlx::query(
        "update schedules set go_intent='auto', go_account=null, revision=revision+1 where id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(raw_schedule_revision(&f, id).await.0, 7);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 5);
    let detail = f
        .read(f.root, json!({"setting": "schedule", "schedule_id": id}))
        .await;
    assert_eq!(detail["value"]["go_intent"], json!({"kind": "auto"}));

    // После видимого расхождения служебные и скрытые поля не двигают видимую ревизию.
    sqlx::query(
        "update schedules set next_fire_at=next_fire_at + interval '5 minutes',
                updated_at=clock_timestamp(), last_failure_push_at=clock_timestamp(),
                agent_origin=false, agent_origin_harness=null, agent_origin_mode=null,
                agent_origin_machine_id=null
          where id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(raw_schedule_revision(&f, id).await.0, 7);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 5);

    sqlx::query(
        "update schedules set precheck='echo hidden late', revision=revision+1 where id=$1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(raw_schedule_revision(&f, id).await.0, 8);
    assert_eq!(visible_schedule_revision_detail_and_list(&f, id).await, 5);
}

#[sqlx::test(migrations = false)]
async fn schedule_visible_revision_migration_keeps_raw_baseline_and_hidden_edits(pool: PgPool) {
    use canterlot_hub::db;
    use sqlx::migrate::Migrator;

    let old = Migrator {
        migrations: db::MIGRATOR
            .iter()
            .filter(|entry| entry.version < 251)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let seed = testkit::seed(&pool).await;
    let id = Uuid::now_v7();
    let target = json!({
        "kind": "new_session",
        "machine_id": seed.machine_id,
        "workdir": "/tmp/w",
        "route": {"task_type": "bugfix"},
        "permission_mode": "ask"
    });
    sqlx::query(
        "insert into schedules(id,owner_id,name,cron,timezone,target,prompt,precheck,
                               next_fire_at,memory_domain,enabled,revision)
         values($1,$2,'Старое','0 3 * * *','UTC',$3,'Безопасный текст','echo old',
                now() + interval '1 day','work',true,7)",
    )
    .bind(id)
    .bind(seed.owner_id)
    .bind(target)
    .execute(&pool)
    .await
    .unwrap();

    db::MIGRATOR.run(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(migration_visible_revision(&mut conn, id).await, 7);

    // Скрытая предпроверка двигает только сырую ревизию, но не видимую.
    sqlx::query("update schedules set precheck='echo new', revision=revision+1 where id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(migration_visible_revision(&mut conn, id).await, 7);

    // Видимое поле двигает видимую ревизию.
    sqlx::query("update schedules set name='Новое', revision=revision+1 where id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(migration_visible_revision(&mut conn, id).await, 8);

    // Служебное время не двигает видимую ревизию.
    sqlx::query("update schedules set next_fire_at=next_fire_at + interval '1 minute' where id=$1")
        .bind(id)
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(migration_visible_revision(&mut conn, id).await, 8);
}

async fn migration_visible_revision(conn: &mut sqlx::PgConnection, id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("select visible_revision from schedules where id=$1")
        .bind(id)
        .fetch_one(conn)
        .await
        .unwrap()
}
