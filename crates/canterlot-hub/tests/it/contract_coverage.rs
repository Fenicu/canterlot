//! Заморозка контракта для плана 1.3b: таблицы `docs/design/api.md` сверяются с
//! `docs/api/openapi.json` и `docs/api/events.schema.json`, каждый изменяющий маршрут
//! документа OpenAPI записывает ключ идемпотентности ровно один раз.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use axum::http::Method;
use canterlot_hub::{
    cloud::{YandexClient, YandexConfig, service::CloudService},
    config::{CloudConfig, DeploymentKind, UpdatesConfig},
    events::CLIENT_KINDS,
    http::{self, AppState, error::ErrorCode, openapi},
    testkit::{self, TestClient, TestResponse},
    updates::Checker,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn repo_file(path: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(path),
    )
    .unwrap_or_else(|_| panic!("{path} is committed"))
}

fn openapi_document() -> Value {
    let committed = repo_file("docs/api/openapi.json");
    assert!(
        committed == openapi::render(),
        "docs/api/openapi.json is stale: run scripts/gen-openapi.sh"
    );
    serde_json::from_str(&committed).unwrap()
}

/// Операции документа: (метод в верхнем регистре, шаблон пути).
fn operations(document: &Value) -> BTreeSet<(String, String)> {
    document["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, item)| {
            item.as_object()
                .unwrap()
                .keys()
                .filter(|method| *method != "parameters")
                .map(|method| (method.to_uppercase(), path.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Раздел `## <title>` файла api.md до следующего раздела того же уровня.
fn section<'a>(document: &'a str, title: &str) -> &'a str {
    document
        .split(&format!("\n## {title}\n"))
        .nth(1)
        .unwrap_or_else(|| panic!("section {title} in api.md"))
        .split("\n## ")
        .next()
        .unwrap()
}

fn cells(line: &str) -> Vec<&str> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect()
}

fn spans(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

fn is_name(span: &str) -> bool {
    !span.is_empty() && span.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

const METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];

#[test]
fn instruction_puts_document_the_error_envelope() {
    let document = openapi_document();
    for path in [
        "/api/v1/machines/{id}/owner-instructions/file",
        "/api/v1/conversations/{id}/instructions/{file_id}",
    ] {
        let schema = &document["paths"][path]["put"]["responses"]["409"]["content"]["application/json"]
            ["schema"]["$ref"];
        assert_eq!(
            schema, "#/components/schemas/ErrorEnvelope",
            "{path}: 409 must carry details.current_digest"
        );
    }
}

#[test]
fn distinct_rust_views_publish_unique_schema_names() {
    use utoipa::ToSchema;

    let document = openapi_document();
    let mut names = BTreeMap::new();
    macro_rules! register {
        ($($ty:ty),+ $(,)?) => {$({
            let name = <$ty>::name();
            let previous = names.insert(name.clone(), std::any::type_name::<$ty>());
            assert!(previous.is_none(), "schema {name} is shared by {previous:?} and {}", std::any::type_name::<$ty>());
            assert_eq!(
                document["components"]["schemas"][name.as_ref()],
                serde_json::to_value(<$ty as utoipa::PartialSchema>::schema()).unwrap(),
                "published schema for {}", std::any::type_name::<$ty>()
            );
        })+};
    }
    register!(
        canterlot_hub::attachments::AttachmentView,
        canterlot_hub::history::AttachmentView,
        canterlot_hub::conversations::ActivityView,
        canterlot_hub::http::health::ActivityView,
        canterlot_hub::conversations::QueueView,
        canterlot_hub::snapshot::QueueView,
        canterlot_hub::http::conversations::DecisionBody,
        canterlot_hub::http::conversations::DecisionOutcomeView,
        canterlot_hub::http::conversations::DecisionAnswer,
        canterlot_hub::http::conversations::DecisionBehavior,
        canterlot_hub::http::machines::SessionView,
        canterlot_hub::http::health::SessionsView,
        canterlot_hub::http::signin::OwnerSessionView,
        canterlot_hub::http::signin::OwnerSessionsView,
        canterlot_hub::owner_auth::Method,
    );
}

#[test]
fn coverage_table_matches_openapi_and_event_schema() {
    let api_md = repo_file("docs/design/api.md");
    let document = openapi_document();
    let schema: Value = serde_json::from_str(&repo_file("docs/api/events.schema.json")).unwrap();

    let schema_kinds: BTreeSet<String> = schema["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r["$ref"]
                .as_str()
                .unwrap()
                .strip_prefix("#/$defs/")
                .unwrap()
                .to_owned()
        })
        .collect();
    let defined: BTreeSet<String> = schema["$defs"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| is_name(k))
        .cloned()
        .collect();
    assert_eq!(schema_kinds, defined, "every event $def is in oneOf");
    let client: BTreeSet<String> = CLIENT_KINDS.iter().map(|k| (*k).to_owned()).collect();
    assert_eq!(schema_kinds, client, "events.schema.json and CLIENT_KINDS");
    let ws_kinds: BTreeSet<String> = schema["$defs"]["ServerOp"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .find(|op| op["properties"]["op"]["const"] == "event")
        .unwrap()["properties"]["event"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            r["$ref"]
                .as_str()
                .unwrap()
                .strip_prefix("#/$defs/")
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(ws_kinds, client, "ServerOp.event and CLIENT_KINDS");
    let server_ops: BTreeSet<String> = schema["$defs"]["ServerOp"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| op["properties"]["op"]["const"].as_str().unwrap().to_owned())
        .collect();

    // Таблица видов событий: ровно клиентские виды, у каждого область.
    let mut kinds_table = BTreeSet::new();
    for line in section(&api_md, "Виды событий")
        .lines()
        .filter(|l| l.starts_with("| "))
    {
        let row = cells(line);
        let Some(kind) = spans(row[1])
            .first()
            .copied()
            .filter(|k| is_name(k) && *k != "kind")
        else {
            continue;
        };
        assert!(
            !row[0].is_empty() && !row[2].is_empty(),
            "{kind}: scope and purpose"
        );
        kinds_table.insert(kind.to_owned());
    }
    assert_eq!(kinds_table, client, "event-kind table in api.md");

    // Таблица покрытия экранов: маршруты и виды событий в обе стороны.
    let mut routes = BTreeSet::new();
    let mut kinds = BTreeSet::new();
    let mut rows = 0;
    for line in section(&api_md, "Покрытие экранов пилота").lines() {
        let row = cells(line);
        if row.len() != 5 || row[0].parse::<u32>().is_err() {
            continue;
        }
        rows += 1;
        assert!(!row[1].is_empty() && !row[4].is_empty(), "row {}", row[0]);
        for span in spans(row[2]) {
            let Some((method, path)) = span.split_once(' ') else {
                continue;
            };
            if METHODS.contains(&method) {
                let path = path.split('?').next().unwrap();
                routes.insert((method.to_owned(), path.to_owned()));
            }
        }
        for span in spans(row[3]) {
            assert!(is_name(span), "row {}: {span} is not a kind", row[0]);
            if !schema_kinds.contains(span) {
                assert!(
                    server_ops.contains(span),
                    "row {}: {span} is neither an event kind nor a ServerOp",
                    row[0]
                );
                continue;
            }
            kinds.insert(span.to_owned());
        }
    }
    assert_eq!(rows, 45, "screen coverage rows");
    let in_document = operations(&document);
    let missing: Vec<_> = in_document.difference(&routes).collect();
    let unknown: Vec<_> = routes.difference(&in_document).collect();
    assert!(
        missing.is_empty(),
        "operations without a coverage row: {missing:?}"
    );
    assert!(
        unknown.is_empty(),
        "coverage rows name unknown routes: {unknown:?}"
    );
    let missing: Vec<_> = schema_kinds.difference(&kinds).collect();
    assert!(
        missing.is_empty(),
        "event kinds without a coverage row: {missing:?}"
    );

    // Таблица ошибок: каждый `ErrorCode` перечисления и OpenAPI.
    let table: BTreeSet<String> = section(&api_md, "Errors")
        .lines()
        .filter(|l| l.starts_with("| `") && !l.starts_with("| `code`"))
        .map(|l| spans(cells(l)[0])[0].to_owned())
        .collect();
    let enumerated: BTreeSet<String> = ErrorCode::ALL
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect();
    let documented: BTreeSet<String> = document["components"]["schemas"]["ErrorCode"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(table, enumerated, "error table and ErrorCode");
    assert_eq!(documented, enumerated, "OpenAPI ErrorCode and the enum");
}

// ---------------------------------------------------------------- идемпотентность всего API

struct Case {
    method: Method,
    template: &'static str,
    path: String,
    body: Option<Value>,
    /// Другое тело того же маршрута; без тела ключ повторяется на другом маршруте.
    changed: Option<Value>,
}

fn case(
    method: Method,
    template: &'static str,
    path: String,
    body: Option<Value>,
    changed: Option<Value>,
) -> Case {
    Case {
        method,
        template,
        path,
        body,
        changed,
    }
}

const SHA_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

/// Маршруты, освобождённые от ключа: загрузка части (идемпотентна по смещению), отметка прочтения,
/// просьба обновить лимиты (повтор безвреден, частоту ограничивает хаб), полная замена
/// черновика (тот же текст и список вложений дают тот же результат) и чтение телом POST:
/// предпросмотр маршрута и поиск по истории (запрос не должен попадать в адрес).
/// Пути входа `/api/v1/auth/*` без ключа: действия идемпотентны сами, а тела с паролем
/// нельзя хранить для повтора (ADR-0005).
fn exempt(method: &str, path: &str) -> bool {
    path.starts_with("/api/v1/auth/")
        || (method == "PATCH" && path.ends_with("/content"))
        || (method == "POST" && path.ends_with("/read"))
        || (method == "POST" && path == "/api/v1/limits/refresh")
        // Ручное обновление справочных данных: ключа нет, а частоту и квоту стережёт сам хаб.
        || (method == "POST" && path == "/api/v1/model-benchmarks/refresh")
        || (method == "POST" && path == "/api/v1/routing-policy/preview")
        || (method == "POST" && path == "/api/v1/conversations/go-native-auto/preview")
        // Предпросмотр привязки источников лимитов и перевода Go ничего не меняет: ключ не нужен.
        || (method == "POST" && path == "/api/v1/limit-sources/preview")
        || (method == "POST" && path == "/api/v1/go-accounts/conversion/preview")
        || (method == "POST" && path == "/api/v1/search")
        || (method == "POST" && path == "/api/v1/schedules/preview")
        || (method == "POST" && path == "/api/v1/schedules/native-auto-preview")
        // Отметка присутствия — идемпотентный образец: ключ повтора ничего не добавит.
        || (method == "POST" && path == "/api/v1/presence")
        // Прогрев идемпотентен сам и ограничен слотом на владельца: ключ повтора не нужен.
        || (method == "POST" && path == "/api/v1/dictation/warm")
        // Действиям карточки «Ход завис» нужен открытый эпизод зависания: кнопка привязана
        // к эпизоду, и закрытая карточка отвечает отказом, ничего не прерывая.
        || (method == "POST" && path.contains("/hung-episodes/"))
        || (method == "PUT" && path.ends_with("/draft"))
        || (matches!(method, "POST" | "DELETE") && path.ends_with("/side"))
        // «Завершить» карточки рутины идемпотентно само: повтор ничего не меняет и событий
        // не плодит.
        || (method == "POST"
            && path.contains("/routine-reports/")
            && path.ends_with("/dismiss"))
        || (matches!(method, "PUT" | "DELETE") && path.contains("/bookmarks/"))
        // Проверка выпусков ограничена минутой и меняет только отметку времени: ключ
        // повтора ничего не добавит.
        || (method == "POST" && path == "/api/v1/hub-release/check")
        // Память без ключа: повтор правки и архива отсекает `expected_version`, повтор создания
        // даёт `subject_exists`, повтор удаления навсегда даёт `not_found` (memory_http.rs).
        || path == "/api/v1/memory"
        || path.starts_with("/api/v1/memory/")
        // Ответ и отзыв секрета намеренно не проходят слой идемпотентности:
        // тело ответа не хешируется и не сохраняется, `Idempotency-Key` игнорируется.
        || (method == "POST"
            && path.starts_with("/api/v1/secret-requests/")
            && (path.ends_with("/answer") || path.ends_with("/revoke")))
        // Коды привязки без ключа: ответ несёт код, а сохранённый для повтора ответ хранил бы
        // его в базе. Повтор выдачи заводит вторую ожидающую машину, которую владелец отзывает.
        || (method == "POST" && path == "/api/v1/machines/join-codes")
        || (method == "POST" && path.ends_with("/join-code"))
        || (method == "DELETE"
            && path.starts_with("/api/v1/machines/")
            && path.ends_with("/pending"))
        // Запись инструкций охраняет `base_digest`: после успешной записи повтор с тем же
        // телом получает `changed_on_disk`, а не вторую запись, поэтому ключ повтора не нужен.
        || (method == "PUT"
            && (path.ends_with("/owner-instructions/file")
                || path.contains("/instructions/")))
        // Полная замена списка делегатов идемпотентна сама; проверка имён требует живой машины,
        // поэтому отдельного фикстура у маршрута нет.
        || (method == "PUT" && path.ends_with("/mcp-servers/delegation"))
        // Настройка OpenCode: полная замена и сброс идемпотентны сами, предпросмотр ничего
        // не меняет, а ответ каждого из них считает живая машина.
        || (matches!(method, "PUT" | "DELETE") && path.ends_with("/opencode-catalog"))
        || (method == "POST" && path.ends_with("/opencode-catalog/preview"))
        // Правки MCP несут секреты в теле: ключ идемпотентности хранил бы тело в базе.
        || (method == "POST" && path.ends_with("/mcp-servers"))
        || (matches!(method, "PUT" | "DELETE") && path.contains("/mcp-servers/"))
        // Вход OpenCode: повторный старт возвращает идущую попытку, переключатель
        // идемпотентен сам, отмена идемпотентна, а ссылка и код не должны попадать в
        // сохранённый ответ ключа.
        || (matches!(method, "POST" | "PATCH" | "DELETE")
            && path.ends_with("/harnesses/opencode/login"))
}

#[tokio::test]
async fn every_mutating_endpoint_records_its_key_once_across_the_whole_api() {
    let pool = canterlot_hub::testkit::db().await;
    let (mut deps, _dir) =
        testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
    let owner = deps.installation.owner_id;
    // Обновлялка на временном сокете: маршрут `POST /api/v1/hub-release/apply` входит
    // в общую проверку ключей идемпотентности и должен отвечать успехом.
    let updater = crate::support::updater::FakeUpdater::start().await;
    let apply_version = {
        let mut parts: Vec<u32> = env!("CARGO_PKG_VERSION")
            .split('.')
            .map(|part| part.parse().expect("canonical package version"))
            .collect();
        parts[2] += 1;
        format!("{}.{}.{}", parts[0], parts[1], parts[2])
    };
    sqlx::query(
        "insert into release_check(id, version, tag, published_at, notes, checked_at)
         values (1, $1, $2, now(), 'Заметки', now())
         on conflict (id) do update set version = excluded.version, tag = excluded.tag,
             published_at = excluded.published_at, notes = excluded.notes,
             checked_at = excluded.checked_at",
    )
    .bind(&apply_version)
    .bind(format!("v{apply_version}"))
    .execute(&pool)
    .await
    .unwrap();
    deps.release_check = Arc::new(
        Checker::new(
            pool.clone(),
            &UpdatesConfig::default(),
            DeploymentKind::Compose,
        )
        .with_updater_socket(updater.socket()),
    );
    let machine = Uuid::now_v7();
    // Маршруты бюджета и карточки облака требуют включённой службы с ценами провайдера.
    use crate::support::fake_yandex::{FOLDER, FakeYandex, SUBNET, ZONE, write_key_file};
    let cloud_dir = tempfile::tempdir().unwrap();
    let key_file = write_key_file(cloud_dir.path());
    let fake = FakeYandex::start().await;
    let mut provider_config = YandexConfig::new(key_file, FOLDER, ZONE, SUBNET);
    provider_config.iam_url = fake.base_url.clone();
    provider_config.compute_url = fake.base_url.clone();
    provider_config.operation_url = fake.base_url.clone();
    provider_config.billing_url = fake.base_url.clone();
    let provider = Arc::new(YandexClient::new(provider_config).unwrap());
    let config: CloudConfig = toml::from_str(&format!(
        "provider='yandex'\nkey_file='key.json'\nfolder_id='{FOLDER}'\nzone='{ZONE}'\n\
         subnet_id='{SUBNET}'\n\
         runner_public_key='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEXAMPLEEXAMPLE'\n\
         carrier_machine_id='{machine}'\n[[profile]]\ncores=2\nmemory_gb=2\ndisk_gb=10\n"
    ))
    .unwrap();
    deps.cloud = Some(CloudService::new(
        pool.clone(),
        deps.registry.clone(),
        provider,
        config,
    ));
    let _cloud_dir = cloud_dir;
    let send_now_registry = deps.registry.clone();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_catalog(&pool, machine).await;
    // Задача на месте, которую владелец отменяет: стоит в очереди и закрывается сразу.
    let job = Uuid::now_v7();
    sqlx::query(
        "insert into jobs(id,owner_id,domain,machine_id,workdir,shell,timeout_seconds,state)
         values($1,$2,'personal',$3,'/tmp/w','true',1800,'queued')",
    )
    .bind(job)
    .bind(owner)
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    // Облачное окно, которое владелец удаляет сейчас: заявка на создание ещё не отправлена, и
    // «удалить» отменяет её, не трогая провайдера.
    let window = Uuid::now_v7();
    sqlx::query(
        "insert into cloud_windows(id,name,state,trigger,folder_id,preemptible,host_key_public,
                                   price_hourly_kopecks,reservation_kopecks,month,hard_cap_minutes,
                                   created_at,profiles)
         values($1,'canterlot-runner-'||$1::text,'create_intent','owner','b1gfakefolder000000',true,
                'ssh-ed25519 AAAA',1806,7224,'2026-11',60,now(),
                '[{\"cores\":32,\"memory_gb\":64,\"disk_gb\":80,\"compute_kopecks_per_hour\":1646,\"disk_kopecks_per_hour\":160}]')",
    )
    .bind(window)
    .execute(&pool)
    .await
    .unwrap();
    let id = testkit::seed_conversation(&pool, owner, machine).await;
    let doomed = testkit::seed_conversation(&pool, owner, machine).await;
    let resume_id = testkit::seed_conversation(&pool, owner, machine).await;
    let stuck = testkit::seed_conversation(&pool, owner, machine).await;
    let delegated = testkit::seed_conversation(&pool, owner, machine).await;
    let trashed = testkit::seed_conversation(&pool, owner, machine).await;
    let restore_me = testkit::seed_conversation(&pool, owner, machine).await;
    let arming = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query("update conversations set trashed_at=clock_timestamp() where id=any($1)")
        .bind(&[trashed, restore_me][..])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(arming)
        .bind(json!([{
            "reason": "limit_reached",
            "provider": "claude",
            "window": "five_hour",
            "resets_at": (chrono::Utc::now() + chrono::TimeDelta::hours(2))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }]))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update conversations set parent_conversation_id=$2,spawn_depth=1 where id=$1")
        .bind(delegated)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("update conversations set model='synthetic-small',effort='high' where id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let live = canterlot_hub::executions::start(&pool, owner, stuck, Uuid::now_v7())
        .await
        .unwrap();
    use canterlot_hub::model::ExecutionState;
    for state in [ExecutionState::Starting, ExecutionState::Running] {
        canterlot_hub::executions::set_state(&pool, live.execution_id, state, None, Uuid::now_v7())
            .await
            .unwrap();
    }
    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
        .bind(stuck)
        .bind(json!([{"reason":"session_stuck"}]))
        .execute(&pool)
        .await
        .unwrap();
    // Откат: по сессии с принятым сообщением владельца для создания и для отмены.
    let mut rewindable = Vec::new();
    for _ in 0..2 {
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        let (command, input) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state)
             values($1,$2,$3,'deliver_input','{}','completed')",
        )
        .bind(command)
        .bind(machine)
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,
                                state,command_id,received_at,feed_seq,owner_authored)
             values($1,$2,$3,1,$4,'[{\"type\":\"text\",\"text\":\"сообщение\"}]',
                    'accepted',$5,clock_timestamp(),1,true)",
        )
        .bind(input)
        .bind(conversation)
        .bind(owner)
        .bind(input.to_string())
        .bind(command)
        .execute(&pool)
        .await
        .unwrap();
        // Голова ленты разговора без событий: счётчика ещё нет.
        rewindable.push((conversation, input));
    }
    let client = TestClient::in_process(http::router(
        AppState::new(deps).with_go_declarations_and_usage_poll_for_tests(),
    ))
    .as_owner();
    // Отдельный разговор с настоящим успешным ходом Codex: согласие pi выше по списку
    // остаётся нетронутым, а подстановка проверяется на живой привязке.
    let suggestion_conversation = testkit::seed_conversation(&pool, owner, machine).await;
    let suggestion_turn = crate::support::inline::complete_owner_turn(
        &pool,
        &client,
        owner,
        machine,
        suggestion_conversation,
        "codex",
        "Вопрос владельца",
        "Ответ.\n\n⟦next: Продолжить с тестом.⟧",
    )
    .await;
    let suggestion_revision: i64 = sqlx::query_scalar("select rev from blocks where block_id=$1")
        .bind(suggestion_turn.block_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let suggestion_view = client
        .send(
            Method::GET,
            &format!(
                "/api/v1/conversations/{suggestion_conversation}/inline-suggestion?block_id={}&revision={suggestion_revision}",
                suggestion_turn.block_id
            ),
            None,
            None,
        )
        .await;
    assert!(suggestion_view.status.is_success());
    let suggestion_view: Value = suggestion_view.json();
    assert!(
        !suggestion_view["insert"].is_null(),
        "live binding: {suggestion_view}"
    );
    let suggestion_body = json!({
        "block_id": suggestion_turn.block_id,
        "block_revision": suggestion_revision,
        "execution_id": suggestion_turn.execution_id,
        "execution_generation": suggestion_turn.generation,
        "input_command_id": suggestion_turn.command_id,
        "input_id": suggestion_turn.input_id,
        "consent_revision": suggestion_turn.consent_revision,
        "empty_revision": suggestion_view["insert"]["empty_revision"],
        "binding": suggestion_view["insert"]["binding"],
    });
    let mut suggestion_changed = suggestion_body.clone();
    suggestion_changed["binding"] = json!("0".repeat(64));
    let setup = async |method: Method, path: String, key: &str, body: Option<Value>| -> Value {
        let response = client.send(method, &path, Some(key), body).await;
        assert!(
            response.status.is_success(),
            "setup {path}: {}",
            response.status
        );
        response.json()
    };
    let group = setup(
        Method::POST,
        "/api/v1/groups".into(),
        "setup_group",
        Some(json!({"name":"Группа"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let preset = setup(
        Method::POST,
        "/api/v1/presets".into(),
        "setup_preset",
        Some(json!({"title":"Пресет покрытия","text":"текст"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let preset_patch = setup(
        Method::POST,
        "/api/v1/presets".into(),
        "setup_preset_patch",
        Some(json!({"title":"Пресет правки","text":"текст"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let snippet_patch = setup(
        Method::POST,
        "/api/v1/message-snippets".into(),
        "setup_snippet_patch",
        Some(json!({"scope":"global","title":"Заготовка правки","body":"текст"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let snippet_delete = setup(
        Method::POST,
        "/api/v1/message-snippets".into(),
        "setup_snippet_delete",
        Some(json!({"scope":"global","title":"Заготовка удаления","body":"текст"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let snippet_third = setup(
        Method::POST,
        "/api/v1/message-snippets".into(),
        "setup_snippet_third",
        Some(json!({"scope":"global","title":"Заготовка порядка","body":"текст"})),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let input = setup(
        Method::POST,
        format!("/api/v1/conversations/{id}/inputs"),
        "setup_input",
        Some(json!({"content":[{"type":"text","text":"Первое"}]})),
    )
    .await["input_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let attachment_body =
        |name: &str| json!({"conversation_id":id,"name":name,"size":3,"sha256":SHA_ABC});
    let mut attachments = Vec::new();
    for (key, name) in [("setup_upload", "abc.txt"), ("setup_cancel", "cancel.txt")] {
        let attachment = setup(
            Method::POST,
            "/api/v1/attachments".into(),
            key,
            Some(attachment_body(name)),
        )
        .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let uploaded = client
            .send_body(
                Method::PATCH,
                &format!("/api/v1/attachments/{attachment}/content"),
                &[("upload-offset", "0".into())],
                axum::body::Body::from("abc"),
            )
            .await;
        assert_eq!(uploaded.status, 204);
        attachments.push(attachment);
    }
    let (uploaded, to_cancel) = (attachments[0].clone(), attachments[1].clone());
    let run_at = |hours: i64| {
        (chrono::Utc::now() + chrono::TimeDelta::hours(hours))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let scheduled_body = |hours: i64, text: &str| json!({"run_at":run_at(hours),"content":[{"type":"text","text":text}]});
    let mut scheduled = Vec::new();
    for key in ["setup_scheduled_patch", "setup_scheduled_delete"] {
        scheduled.push(
            setup(
                Method::POST,
                format!("/api/v1/conversations/{id}/scheduled"),
                key,
                Some(scheduled_body(1, "Позже")),
            )
            .await["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let schedule_body = |name: &str| json!({"name":name,"cron":"0 9 * * 1-5","target":{"kind":"existing_session","conversation_id":id},"prompt":"проверка"});
    let schedule = setup(
        Method::POST,
        "/api/v1/schedules".into(),
        "setup_schedule",
        Some(schedule_body("Проверка")),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let alarm_id = Uuid::now_v7();
    sqlx::query(
        "insert into alarms(id,owner_id,conversation_id,created_by,kind,fire_at,call_id)
         values($1,$2,$3,'agent','at',now()+interval '1 hour',$4)",
    )
    .bind(alarm_id)
    .bind(owner)
    .bind(id)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let queued_spawn = Uuid::now_v7();
    let started_spawn = Uuid::now_v7();
    for (queue_id, state, child) in [
        (queued_spawn, "queued", None),
        (started_spawn, "started", Some(delegated)),
    ] {
        sqlx::query(
            "insert into spawn_queue(id,owner_id,parent_id,call_id,spec,reason,not_before,state,child_id)
             values($1,$2,$3,$4,'{\"chain_depth\":0,\"args\":{\"brief\":\"b\"}}','rate',now(),$5,$6)",
        )
        .bind(queue_id)
        .bind(owner)
        .bind(id)
        .bind(Uuid::now_v7())
        .bind(state)
        .bind(child)
        .execute(&pool)
        .await
        .unwrap();
    }
    // «Отправить сейчас»: ход идёт, один ввод принят, второй ждёт в очереди.
    let send_now_conversation = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query("update conversations set harness = 'codex' where id = $1")
        .bind(send_now_conversation)
        .execute(&pool)
        .await
        .unwrap();
    let _send_now_caps = send_now_registry.connect_for_tests(
        machine,
        &[
            "pilot_v1",
            "instructions_v1",
            "todo_v1",
            "compact_v1",
            "background_v1",
            "session_tools_v1",
            "owner_exit_v1",
            "workdir_suggest_v1",
            "owner_instructions_v1",
            "send_now_v1",
            "goals_v1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>(),
    );
    let send_now_execution =
        canterlot_hub::executions::start(&pool, owner, send_now_conversation, Uuid::now_v7())
            .await
            .unwrap()
            .execution_id;
    {
        use canterlot_hub::model::ExecutionState as State;
        for state in [State::Starting, State::Running] {
            canterlot_hub::executions::set_state(
                &pool,
                send_now_execution,
                state,
                None,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
    }
    let first = setup(
        Method::POST,
        format!("/api/v1/conversations/{send_now_conversation}/inputs"),
        "setup_send_now_first",
        Some(json!({"content":[{"type":"text","text":"Ход"}]})),
    )
    .await;
    let queued = setup(
        Method::POST,
        format!("/api/v1/conversations/{send_now_conversation}/inputs"),
        "setup_send_now_queued",
        Some(json!({"content":[{"type":"text","text":"В очередь"}]})),
    )
    .await;
    {
        use canterlot_hub::delivery::{
            dispatch::{GateInputs, dispatch_next},
            receipts::{InputReceipt, apply_input_receipt},
        };
        let outcome = dispatch_next(
            &pool,
            send_now_conversation,
            GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".into(), "send_now_v1".into()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert!(matches!(
            outcome,
            canterlot_hub::delivery::dispatch::DispatchOutcome::Dispatched { .. }
        ));
        for receipt in [
            InputReceipt::Stored,
            InputReceipt::TransmissionStarted,
            InputReceipt::Accepted,
        ] {
            apply_input_receipt(
                &pool,
                first["command_id"].as_str().unwrap().parse().unwrap(),
                1,
                receipt,
                Uuid::now_v7(),
            )
            .await
            .unwrap();
        }
    }
    let edit_input = setup(
        Method::POST,
        format!("/api/v1/conversations/{id}/inputs"),
        "setup_edit_input",
        Some(json!({"content":[{"type":"text","text":"Черновик"}]})),
    )
    .await["input_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let decision_conversation = testkit::seed_conversation(&pool, owner, machine).await;
    let decision_execution = Uuid::now_v7();
    let decision_request = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id,conversation_id,generation,state) values($1,$2,1,'running')",
    )
    .bind(decision_execution)
    .bind(decision_conversation)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload) values($1,$2,$3,1,'permission','coverage','open','{}')")
        .bind(decision_request).bind(decision_conversation).bind(decision_execution).execute(&pool).await.unwrap();
    let pending_rewind = setup(
        Method::POST,
        format!("/api/v1/conversations/{}/rewinds", rewindable[1].0),
        "setup_rewind",
        Some(json!({"input_id":rewindable[1].1,"expected_head_seq":"0"})),
    )
    .await;
    // Резерв: готовый разговор с эпизодом для траты и сосед с тем же удержанием для подготовки.
    let spend_ready = testkit::seed_conversation(&pool, owner, machine).await;
    let prepare_ready = testkit::seed_conversation(&pool, owner, machine).await;
    let reserve_anchor: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select created_at from conversations where id=$1")
            .bind(spend_ready)
            .fetch_one(&pool)
            .await
            .unwrap();
    let reserve_anchor =
        chrono::DateTime::from_timestamp_millis(reserve_anchor.timestamp_millis()).unwrap();
    let reserve_reset = reserve_anchor + chrono::TimeDelta::days(2);
    for conversation in [spend_ready, prepare_ready] {
        sqlx::query(
            "update conversations set harness='synthetic', model='synthetic-small', effort='high' where id=$1",
        )
        .bind(conversation)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("update queue_state set hold_reasons=$2 where conversation_id=$1")
            .bind(conversation)
            .bind(json!([{
                "reason": "weekly_reserve",
                "provider": "claude",
                "account": "owner",
                "resets_at": reserve_reset.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            }]))
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "insert into provider_limits(provider,account,weekly_used_permille,weekly_resets_at,
                                     weekly_observed_at,weekly_reserve_active,
                                     weekly_reserve_resets_at,updated_at)
         values('claude','owner',500,$1,$2,true,$1,$2)
         on conflict(provider,account) do update set
           weekly_used_permille=500,weekly_resets_at=$1,weekly_observed_at=$2,
           weekly_reserve_active=true,weekly_reserve_resets_at=$1,
           updated_at=excluded.updated_at",
    )
    .bind(reserve_reset)
    .bind(reserve_anchor)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into quota_episodes(id,owner_id,subscription,account,kind,window_kind,resets_at,
                                    config_generation,state,opened_at)
         values($1,$2,'claude','owner','weekly_reserve','weekly',$3,0,'active',$4)",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(reserve_reset)
    .bind(reserve_anchor)
    .execute(&pool)
    .await
    .unwrap();
    let reserve_response = client
        .send(
            Method::GET,
            &format!("/api/v1/conversations/{spend_ready}/spend-reserve"),
            None,
            None,
        )
        .await;
    assert!(reserve_response.status.is_success());
    let reserve_proof: Value = reserve_response.json::<Value>()["proof"].clone();
    let mut changed_proof = reserve_proof.clone();
    changed_proof["episode_id"] = json!(Uuid::now_v7());
    // Отдельная машина для привязки: чужие разговоры и их ожидания не входят
    // в материал предпросмотра и не меняют его во время обхода остальных маршрутов.
    let limit_machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'limit-test')")
        .bind(limit_machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    testkit::seed_catalog(&pool, limit_machine).await;
    // Отзыв не должен затронуть машину, на которой работают другие сценарии. Её строка
    // входит в снимок владельца и меняет хеш предпросмотра, поэтому заводим её до него.
    let managed = canterlot_hub::machines::add(&pool, owner, "workstation")
        .await
        .unwrap()
        .machine_id;
    let revision: i64 = sqlx::query_scalar("select management_revision from machines where id=$1")
        .bind(managed)
        .fetch_one(&pool)
        .await
        .unwrap();
    let limit_sources_key = json!({
        "machine_id": limit_machine,
        "harness": "synthetic",
        "group": {"kind": "native"},
    });
    let limit_sources_action =
        json!({"kind": "pair", "subscription": "claude", "account": "owner"});
    let limit_sources_preview = setup(
        Method::POST,
        "/api/v1/limit-sources/preview".into(),
        "setup_limit_sources_preview",
        Some(json!({
            "revision": 0,
            "key": limit_sources_key,
            "action": limit_sources_action,
        })),
    )
    .await;
    let limit_sources_put = json!({
        "revision": 0,
        "preview_id": limit_sources_preview["preview_id"],
        "key": limit_sources_key,
        "action": limit_sources_action,
    });
    let limit_sources_changed = json!({
        "revision": 0,
        "preview_id": limit_sources_preview["preview_id"],
        "key": limit_sources_key,
        "action": {"kind": "auto"},
    });
    // Именованная пара для фикстуры подтверждения: объявление, первый снимок и точный
    // предпросмотр, привязанный к текущим ревизиям.
    let go_cover_profile = Uuid::now_v7();
    let go_cover_revision = Uuid::now_v7();
    let go_cover_now: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "insert into go_account_revisions(machine_id,account,revision) values($1,'go-cover',1)",
    )
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_profile_sources(machine_id,account,profile_id,binding_revision,source_state,
                                        account_revision,connection_id,restore_generation)
         select $1,'go-cover',$2,$3,'ready',1,gen_random_uuid(),restore_generation from installation",
    )
    .bind(machine)
    .bind(go_cover_profile)
    .bind(go_cover_revision)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_launch_declarations(machine_id,harness,account,profile_id,binding_revision,
                                            catalog_state,catalog_generation,connection_id,restore_generation)
         select $1,'pi','go-cover',$2,$3,'ready',1,gen_random_uuid(),restore_generation from installation",
    )
    .bind(machine)
    .bind(go_cover_profile)
    .bind(go_cover_revision)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_launch_models(machine_id,harness,account,model,efforts,default_effort)
         values($1,'pi','go-cover','opencode-go/deepseek-v4.1-flash',
                array['medium','high'],'medium')",
    )
    .bind(machine)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("insert into provider_limits(provider,account) values('opencode','go-cover') on conflict do nothing")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into go_usage_poll_state(owner_id,account,source_machine_id,source_profile_id,
                                         source_binding_revision,latest_attempt,last_success_attempt,
                                         last_success_fetched_at,last_success_received_at,updated_at)
         values($1,'go-cover',$2,$3,$4,1,1,$5,$5,$5)",
    )
    .bind(owner)
    .bind(machine)
    .bind(go_cover_profile)
    .bind(go_cover_revision)
    .bind(go_cover_now)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into go_usage_snapshots(id,owner_id,account,source_machine_id,connection_id,
            restore_generation,profile_id,binding_revision,attempt,hub_started_at,worker_fetched_at,
            hub_received_at,completion_boundary,provider_as_of,
            rolling_status,rolling_percent,rolling_resets_at,
            weekly_status,weekly_percent,weekly_resets_at,
            monthly_status,monthly_percent,monthly_resets_at)
         select $1,$2,'go-cover',$3,gen_random_uuid(),restore_generation,$4,$5,1,$6,$6,$6,0,null,
            'ok',20,$6+interval '4 hours','ok',30,$6+interval '6 days','ok',40,$6+interval '20 days'
           from installation",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(machine)
    .bind(go_cover_profile)
    .bind(go_cover_revision)
    .bind(go_cover_now)
    .execute(&pool)
    .await
    .unwrap();
    let go_preview = setup(
        Method::POST,
        "/api/v1/go-accounts/conversion/preview".into(),
        "setup_go_preview",
        Some(json!({
            "kind": "fresh",
            "account": "go-cover",
            "polling_machine_id": machine,
            "legacy_scopes": [],
        })),
    )
    .await;
    let go_confirm = json!({
        "preview_id": go_preview["preview_id"],
        "confirmation_id": go_preview["confirmation_id"],
        "kind": "fresh",
        "account": "go-cover",
        "expected": go_preview["expected"],
    });
    let mut go_confirm_changed = go_confirm.clone();
    go_confirm_changed["expected"]["snapshot_attempt"] = json!(999);
    let shutdown_path = "/api/v1/go-accounts/legacy-polling";
    let native_pair_path = "/api/v1/go-accounts/native-pair";
    let native_start_path = "/api/v1/conversations/go-native";
    let native_auto_path = "/api/v1/conversations/go-native-auto";
    let native_start = json!({
        "machine_id": machine, "label": "go-cover", "revision": "A".repeat(43),
        "harness": "pi", "model": "opencode-go/deepseek-v4.1-flash", "effort": "high",
        "permission_mode": "bypass", "workdir": "/tmp/native"
    });
    let cases = vec![
        case(
            Method::POST,
            "/api/v1/go-accounts/conversion/confirm",
            "/api/v1/go-accounts/conversion/confirm".into(),
            Some(go_confirm),
            Some(go_confirm_changed),
        ),
        case(
            Method::PUT,
            "/api/v1/go-accounts/{account}/permissions",
            "/api/v1/go-accounts/go-cover-perms/permissions".into(),
            Some(json!({"auto_enabled":false,"delegates_allowed":false,"base_revision":0})),
            Some(json!({"auto_enabled":true,"delegates_allowed":false,"base_revision":0})),
        ),
        case(
            Method::PUT,
            "/api/v1/go-selection-settings",
            "/api/v1/go-selection-settings".into(),
            Some(json!({"turn_cost":5,"base_revision":0})),
            Some(json!({"turn_cost":6,"base_revision":0})),
        ),
        case(
            Method::POST,
            "/api/v1/machines/{id}/revoke",
            format!("/api/v1/machines/{managed}/revoke"),
            Some(
                json!({"confirm_machine_id":managed,"confirm_disconnect":true,"revision":revision}),
            ),
            Some(
                json!({"confirm_machine_id":managed,"confirm_disconnect":true,"revision":revision+1}),
            ),
        ),
        case(
            Method::PUT,
            "/api/v1/machines/{id}/archive",
            format!("/api/v1/machines/{managed}/archive"),
            Some(json!({"archived":true,"revision":revision+1})),
            Some(json!({"archived":false,"revision":revision+1})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations",
            "/api/v1/conversations".into(),
            Some(
                json!({"machine_id":machine,"harness":"synthetic","workdir":"/tmp/a","model":"synthetic-small","effort":"high"}),
            ),
            Some(
                json!({"machine_id":machine,"harness":"synthetic","workdir":"/tmp/b","model":"synthetic-small","effort":"high"}),
            ),
        ),
        case(
            Method::PATCH,
            "/api/v1/conversations/{id}",
            format!("/api/v1/conversations/{id}"),
            Some(json!({"color":"red"})),
            Some(json!({"color":"blue"})),
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/groups",
            format!("/api/v1/conversations/{id}/groups"),
            Some(json!({"group_ids":[group]})),
            Some(json!({"group_ids":[]})),
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/groups/{group_id}/pin",
            format!("/api/v1/conversations/{id}/groups/{group}/pin"),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/groups/{group_id}/pin",
            format!("/api/v1/conversations/{id}/groups/{group}/pin"),
            None,
            None,
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/nudge",
            format!("/api/v1/conversations/{id}/nudge"),
            Some(json!({"idle_minutes":5})),
            Some(json!({"paused":true})),
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/nudge",
            format!("/api/v1/conversations/{id}/nudge"),
            None,
            None,
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/crunch",
            format!("/api/v1/conversations/{id}/crunch"),
            Some(json!({"enabled":true})),
            Some(json!({"enabled":false})),
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/snooze",
            format!("/api/v1/conversations/{id}/snooze"),
            Some(json!({"until":run_at(2)})),
            Some(json!({"until":run_at(3)})),
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/snooze",
            format!("/api/v1/conversations/{id}/snooze"),
            None,
            None,
        ),
        case(
            Method::PUT,
            "/api/v1/conversations/{id}/notifications",
            format!("/api/v1/conversations/{id}/notifications"),
            Some(json!({"muted":true})),
            Some(json!({"muted":false})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/auto-resume",
            format!("/api/v1/conversations/{arming}/auto-resume"),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/auto-resume",
            format!("/api/v1/conversations/{arming}/auto-resume"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/accept",
            format!("/api/v1/conversations/{delegated}/accept"),
            Some(json!({"force":false})),
            Some(json!({"force":true})),
        ),
        case(
            Method::PUT,
            "/api/v1/spawn-whitelist",
            "/api/v1/spawn-whitelist".into(),
            Some(json!({"entries":[{"harness":"codex","model":"default"}]})),
            Some(json!({"entries":null})),
        ),
        case(
            Method::PUT,
            "/api/v1/routing-policy",
            "/api/v1/routing-policy".into(),
            Some(json!({"policy":null,"revision":0})),
            Some(
                json!({"policy":{"task_types":{"smoke":{"title":"Проверка","candidates":[{"harness":"opencode","model":"m"}]}}},"revision":0}),
            ),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/spend-reserve",
            format!("/api/v1/conversations/{spend_ready}/spend-reserve"),
            Some(reserve_proof),
            Some(changed_proof),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/spend-reserve/prepare",
            format!("/api/v1/conversations/{prepare_ready}/spend-reserve/prepare"),
            None,
            None,
        ),
        case(
            Method::PUT,
            "/api/v1/limit-sources",
            "/api/v1/limit-sources".into(),
            Some(limit_sources_put),
            Some(limit_sources_changed),
        ),
        case(
            Method::PUT,
            "/api/v1/limit-settings",
            "/api/v1/limit-settings".into(),
            Some(
                json!({"settings":{"warn_remaining_pct":20,"danger_remaining_pct":5,"reserve_remaining_pct":10}}),
            ),
            Some(json!({"settings":null})),
        ),
        case(
            Method::PUT,
            "/api/v1/limit-display",
            "/api/v1/limit-display".into(),
            Some(
                json!({"view":"line","order":[],"hidden":[],"notes":{"payment":{"enabled":true,"days":3},"login":{"enabled":true,"days":7},"credits":{"enabled":false}}}),
            ),
            Some(
                json!({"view":"cards","order":[],"hidden":[],"notes":{"payment":{"enabled":true,"days":3},"login":{"enabled":true,"days":7},"credits":{"enabled":false}}}),
            ),
        ),
        case(
            Method::PUT,
            "/api/v1/machines/{id}/remote-work",
            format!("/api/v1/machines/{machine}/remote-work"),
            Some(json!({"accepts_remote_work":true})),
            Some(json!({"accepts_remote_work":false})),
        ),
        case(
            Method::POST,
            "/api/v1/jobs/{id}/cancel",
            format!("/api/v1/jobs/{job}/cancel"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/cloud/windows/{id}/delete",
            format!("/api/v1/cloud/windows/{window}/delete"),
            None,
            None,
        ),
        case(
            Method::PUT,
            "/api/v1/cloud/budget",
            "/api/v1/cloud/budget".into(),
            Some(json!({"monthly_budget_kopecks":100000,"auto_mode":false,"base_revision":0})),
            Some(json!({"monthly_budget_kopecks":200000,"auto_mode":true,"base_revision":0})),
        ),
        case(
            Method::POST,
            "/api/v1/cloud/budget/clear-block",
            "/api/v1/cloud/budget/clear-block".into(),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/cloud/proposals",
            "/api/v1/cloud/proposals".into(),
            Some(json!({"hours":2,"reason":"первая"})),
            Some(json!({"hours":3,"reason":"вторая"})),
        ),
        case(
            Method::PUT,
            "/api/v1/provider-billing",
            "/api/v1/provider-billing".into(),
            Some(json!({"provider":"claude","pay_day":5})),
            Some(json!({"provider":"claude","pay_day":null})),
        ),
        case(
            Method::PUT,
            "/api/v1/agent-reminder-settings",
            "/api/v1/agent-reminder-settings".into(),
            Some(json!({"plan_enabled":false,"todo_enabled":true})),
            Some(json!({"plan_enabled":true,"todo_enabled":false})),
        ),
        case(
            Method::PUT,
            "/api/v1/prompt-suggestion-settings",
            "/api/v1/prompt-suggestion-settings".into(),
            Some(json!({"enabled":false})),
            Some(json!({"enabled":true})),
        ),
        case(
            Method::PUT,
            "/api/v1/suggestion-consent/{harness}",
            "/api/v1/suggestion-consent/pi".into(),
            Some(json!({"enabled":false,"expected_revision":0})),
            Some(json!({"enabled":true,"expected_revision":0,"notice_version":1})),
        ),
        case(
            Method::PUT,
            "/api/v1/continuation-settings",
            "/api/v1/continuation-settings".into(),
            Some(json!({"enabled":false})),
            Some(json!({"enabled":true})),
        ),
        case(
            Method::PUT,
            "/api/v1/claude-auto-memory-settings",
            "/api/v1/claude-auto-memory-settings".into(),
            Some(json!({"claude_auto_memory":"off"})),
            Some(json!({"claude_auto_memory":"on"})),
        ),
        case(
            Method::PUT,
            "/api/v1/hibernate-settings",
            "/api/v1/hibernate-settings".into(),
            Some(json!({"idle_minutes":30})),
            Some(json!({"idle_minutes":60})),
        ),
        case(
            Method::PUT,
            "/api/v1/dictation/terms",
            "/api/v1/dictation/terms".into(),
            Some(json!({"terms":[{"pattern":"мейн","replacement":"main"}]})),
            Some(json!({"terms":[{"pattern":"ветка","replacement":"branch"}]})),
        ),
        case(
            Method::POST,
            "/api/v1/groups",
            "/api/v1/groups".into(),
            Some(json!({"name":"Другая"})),
            Some(json!({"name":"Третья"})),
        ),
        case(
            Method::PATCH,
            "/api/v1/groups/{id}",
            format!("/api/v1/groups/{group}"),
            Some(json!({"position":5})),
            Some(json!({"position":6})),
        ),
        case(
            Method::DELETE,
            "/api/v1/groups/{id}",
            format!("/api/v1/groups/{group}"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/presets",
            "/api/v1/presets".into(),
            Some(json!({"title":"Ещё пресет","text":"текст"})),
            Some(json!({"title":"Иной пресет","text":"текст"})),
        ),
        case(
            Method::PATCH,
            "/api/v1/presets/{id}",
            format!("/api/v1/presets/{preset_patch}"),
            Some(json!({"title":"Новое название","base_revision":1})),
            Some(json!({"title":"Другое название","base_revision":1})),
        ),
        case(
            Method::DELETE,
            "/api/v1/presets/{id}",
            format!("/api/v1/presets/{preset}"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/message-snippets",
            "/api/v1/message-snippets".into(),
            Some(json!({"scope":"global","title":"Ещё заготовка","body":"текст"})),
            Some(json!({"scope":"global","title":"Иная заготовка","body":"текст"})),
        ),
        case(
            Method::PATCH,
            "/api/v1/message-snippets/{id}",
            format!("/api/v1/message-snippets/{snippet_patch}"),
            Some(json!({"title":"Новое название","base_revision":1})),
            Some(json!({"title":"Другое название","base_revision":1})),
        ),
        case(
            Method::PUT,
            "/api/v1/message-snippets/order",
            "/api/v1/message-snippets/order".into(),
            Some(json!({"scope":"global","ids":[
                snippet_patch.clone(), snippet_delete.clone(), snippet_third.clone()
            ]})),
            Some(json!({"scope":"global","ids":[
                snippet_third, snippet_patch, snippet_delete
            ]})),
        ),
        case(
            Method::DELETE,
            "/api/v1/message-snippets/{id}",
            format!("/api/v1/message-snippets/{snippet_delete}"),
            None,
            None,
        ),
        case(
            Method::PATCH,
            "/api/v1/conversations/{id}/settings",
            format!("/api/v1/conversations/{id}/settings"),
            Some(json!({"effort":"low"})),
            Some(json!({"effort":"high"})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/inline-suggestion",
            format!("/api/v1/conversations/{suggestion_conversation}/inline-suggestion"),
            Some(suggestion_body),
            Some(suggestion_changed),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/inputs",
            format!("/api/v1/conversations/{id}/inputs"),
            Some(json!({"content":[{"type":"text","text":"Следующее"}]})),
            Some(json!({"content":[{"type":"text","text":"Другое"}]})),
        ),
        case(
            Method::POST,
            "/api/v1/inputs/{id}/cancel",
            format!("/api/v1/inputs/{input}/cancel"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/interrupt",
            format!("/api/v1/conversations/{id}/interrupt"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/inputs/{input_id}/send-now",
            format!(
                "/api/v1/conversations/{send_now_conversation}/inputs/{}/send-now",
                queued["input_id"].as_str().unwrap()
            ),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/rewinds",
            format!("/api/v1/conversations/{}/rewinds", rewindable[0].0),
            Some(json!({"input_id":rewindable[0].1,"expected_head_seq":"0"})),
            Some(json!({"input_id":rewindable[0].1,"expected_head_seq":"1"})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/rewinds/{rewind_id}/undo",
            format!(
                "/api/v1/conversations/{}/rewinds/{}/undo",
                rewindable[1].0,
                pending_rewind["id"].as_str().unwrap()
            ),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/compact",
            format!("/api/v1/conversations/{stuck}/compact"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/goal",
            format!("/api/v1/conversations/{send_now_conversation}/goal"),
            Some(json!({"action":"clear"})),
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/stop",
            format!("/api/v1/conversations/{id}/stop"),
            Some(json!({"force":false})),
            Some(json!({"force":true})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/queue/continue",
            format!("/api/v1/conversations/{id}/queue/continue"),
            None,
            None,
        ),
        case(
            Method::PATCH,
            "/api/v1/conversations/{id}/inputs/{input_id}",
            format!("/api/v1/conversations/{id}/inputs/{edit_input}"),
            Some(json!({"text":"Исправлено","expected_revision":1})),
            Some(json!({"text":"Исправлено ещё раз","expected_revision":2})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/resolve-owner-lost",
            format!("/api/v1/conversations/{id}/resolve-owner-lost"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/executions",
            format!("/api/v1/conversations/{id}/executions"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/resume",
            format!("/api/v1/conversations/{resume_id}/resume"),
            Some(json!({"continue_queue":false})),
            Some(json!({"continue_queue":true})),
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/scheduled",
            format!("/api/v1/conversations/{id}/scheduled"),
            Some(scheduled_body(2, "Через два часа")),
            Some(scheduled_body(3, "Через три часа")),
        ),
        case(
            Method::PATCH,
            "/api/v1/scheduled/{id}",
            format!("/api/v1/scheduled/{}", scheduled[0]),
            Some(json!({"run_at":run_at(4)})),
            Some(json!({"run_at":run_at(5)})),
        ),
        case(
            Method::DELETE,
            "/api/v1/scheduled/{id}",
            format!("/api/v1/scheduled/{}", scheduled[1]),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/alarms/{alarm_id}",
            format!("/api/v1/conversations/{id}/alarms/{alarm_id}"),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/spawn-queue/{queue_id}",
            format!("/api/v1/conversations/{id}/spawn-queue/{queued_spawn}"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/spawn-queue/{queue_id}/start-now",
            format!("/api/v1/conversations/{id}/spawn-queue/{started_spawn}/start-now"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/attachments",
            "/api/v1/attachments".into(),
            Some(attachment_body("one.txt")),
            Some(attachment_body("two.txt")),
        ),
        case(
            Method::POST,
            "/api/v1/attachments/{id}/complete",
            format!("/api/v1/attachments/{uploaded}/complete"),
            None,
            Some(json!({"sha256":SHA_ABC})),
        ),
        case(
            Method::DELETE,
            "/api/v1/attachments/{id}",
            format!("/api/v1/attachments/{to_cancel}"),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}",
            format!("/api/v1/conversations/{doomed}"),
            None,
            None,
        ),
        case(
            Method::DELETE,
            "/api/v1/conversations/{id}/trash",
            format!("/api/v1/conversations/{trashed}/trash"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/restore",
            format!("/api/v1/conversations/{restore_me}/restore"),
            None,
            None,
        ),
        case(
            Method::POST,
            "/api/v1/conversations/{id}/requests/{request_id}/decision",
            format!(
                "/api/v1/conversations/{decision_conversation}/requests/{decision_request}/decision"
            ),
            Some(json!({"kind":"permission","behavior":"allow","message":null})),
            Some(json!({"kind":"permission","behavior":"deny","message":null})),
        ),
        case(
            Method::POST,
            "/api/v1/schedules",
            "/api/v1/schedules".into(),
            Some(schedule_body("Первое")),
            Some(schedule_body("Второе")),
        ),
        case(
            Method::PATCH,
            "/api/v1/schedules/{id}",
            format!("/api/v1/schedules/{schedule}"),
            Some(json!({"base_revision":1,"name":"Правка"})),
            Some(json!({"base_revision":1,"name":"Другая правка"})),
        ),
        case(
            Method::POST,
            "/api/v1/schedules/{id}/pause",
            format!("/api/v1/schedules/{schedule}/pause"),
            Some(json!({"base_revision":2})),
            Some(json!({"base_revision":999})),
        ),
        case(
            Method::POST,
            "/api/v1/schedules/{id}/resume",
            format!("/api/v1/schedules/{schedule}/resume"),
            Some(json!({"base_revision":3})),
            Some(json!({"base_revision":999})),
        ),
        case(
            Method::POST,
            "/api/v1/schedules/{id}/run",
            format!("/api/v1/schedules/{schedule}/run"),
            Some(json!({"run_anyway":false})),
            Some(json!({"run_anyway":true})),
        ),
        case(
            Method::DELETE,
            "/api/v1/schedules/{id}",
            format!("/api/v1/schedules/{schedule}"),
            Some(json!({"base_revision":4})),
            Some(json!({"base_revision":999})),
        ),
        case(
            Method::POST,
            "/api/v1/hub-release/apply",
            "/api/v1/hub-release/apply".into(),
            Some(json!({"version": apply_version.clone()})),
            Some(json!({"version": "0.0.1"})),
        ),
    ];

    let mutating: BTreeSet<(String, String)> = operations(&openapi_document())
        .into_iter()
        .filter(|(method, path)| method != "GET" && method != "HEAD" && !exempt(method, path))
        .collect();
    let mut fixtures: BTreeSet<(String, String)> = cases
        .iter()
        .map(|c| (c.method.as_str().to_owned(), c.template.to_owned()))
        .collect();
    assert_eq!(fixtures.len(), cases.len(), "one fixture per route");
    // Успешная запись и повтор проверяются в native_http_opencode и
    // native_http_pi с подлинным Control. Здесь проверяем выпускной маршрут.
    assert!(fixtures.insert(("POST".into(), native_start_path.into())));
    // Повтор после смены лидера с подлинным Control проверяет native_auto.
    assert!(fixtures.insert(("POST".into(), native_auto_path.into())));
    // Подтверждение и точный повтор по живому профилю проверяет owner_pairs.
    assert!(fixtures.insert(("PUT".into(), native_pair_path.into())));
    // Успех и повтор обеих стадий проверяет переход с пробных опросов.
    assert!(fixtures.insert(("PUT".into(), shutdown_path.into())));
    let without: Vec<_> = mutating.difference(&fixtures).collect();
    assert!(
        without.is_empty(),
        "mutating routes without a fixture: {without:?}"
    );
    let stale: Vec<_> = fixtures.difference(&mutating).collect();
    assert!(
        stale.is_empty(),
        "fixtures for routes not in openapi.json: {stale:?}"
    );

    let keys = async |key: &str| -> i64 {
        sqlx::query_scalar("select count(*) from idempotency_keys where owner_id=$1 and key=$2")
            .bind(owner)
            .bind(key)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let error_code = |r: &TestResponse| r.json::<Value>()["error"]["code"].clone();
    let mut checked = BTreeMap::new();
    let invalid = json!({"action":"begin","machine_id":machine,"revision":"stale"});
    let missing = client
        .send(Method::PUT, shutdown_path, None, Some(invalid.clone()))
        .await;
    assert_eq!(missing.status, 400);
    let stale = client
        .send(
            Method::PUT,
            shutdown_path,
            Some("whole_api_shutdown"),
            Some(invalid),
        )
        .await;
    assert_eq!(stale.status, 409);
    assert_eq!(error_code(&stale), "go_accounts_conflict");
    assert_eq!(keys("whole_api_shutdown").await, 0);
    checked.insert(format!("PUT {shutdown_path}"), stale.status.as_u16());
    let pair_key = "whole_api_native_pair";
    let pair_body = json!({"action":"confirm","revision":"Z".repeat(43)});
    let missing = client
        .send(Method::PUT, native_pair_path, None, Some(pair_body.clone()))
        .await;
    assert_eq!(missing.status, 400);
    let closed = client
        .send(
            Method::PUT,
            native_pair_path,
            Some(pair_key),
            Some(pair_body),
        )
        .await;
    assert_eq!(closed.status, 409);
    assert_eq!(error_code(&closed), "capability_missing");
    assert_eq!(keys(pair_key).await, 0);
    checked.insert(format!("PUT {native_pair_path}"), closed.status.as_u16());
    let native_key = "whole_api_native_start";
    let missing_key = client
        .send(
            Method::POST,
            native_start_path,
            None,
            Some(native_start.clone()),
        )
        .await;
    assert_eq!(missing_key.status, 400);
    let native_release = client
        .send(
            Method::POST,
            native_start_path,
            Some(native_key),
            Some(native_start),
        )
        .await;
    assert_eq!(native_release.status, 409);
    assert_eq!(error_code(&native_release), "capability_missing");
    assert_eq!(keys(native_key).await, 0);
    checked.insert(
        format!("POST {native_start_path}"),
        native_release.status.as_u16(),
    );
    let auto_key = "whole_api_native_auto";
    let auto_body = json!({
        "kind":"native_auto", "machine_id": machine,
        "harness": "pi", "model": "opencode-go/deepseek-v4.1-flash", "effort": "high",
        "permission_mode": "bypass", "workdir": "/tmp/native"
    });
    let missing = client
        .send(
            Method::POST,
            native_auto_path,
            None,
            Some(auto_body.clone()),
        )
        .await;
    assert_eq!(missing.status, 400);
    let closed = client
        .send(
            Method::POST,
            native_auto_path,
            Some(auto_key),
            Some(auto_body),
        )
        .await;
    assert_eq!(closed.status, 409);
    assert_eq!(error_code(&closed), "capability_missing");
    assert_eq!(keys(auto_key).await, 0);
    checked.insert(format!("POST {native_auto_path}"), closed.status.as_u16());
    for (i, c) in cases.into_iter().enumerate() {
        let key = format!("whole_api_{i}");
        let route = format!("{} {}", c.method, c.template);
        let first = client
            .send(c.method.clone(), &c.path, Some(&key), c.body.clone())
            .await;
        let after_first = keys(&key).await;
        let replay = client
            .send(c.method.clone(), &c.path, Some(&key), c.body.clone())
            .await;
        let after_replay = keys(&key).await;
        assert!(first.status.is_success(), "{route}: {}", first.status);
        assert_eq!(after_first, 1, "{route}: key after the first call");
        assert_eq!(replay.status, first.status, "{route}");
        assert_eq!(replay.body, first.body, "{route}: replay is byte-identical");
        assert_eq!(after_replay, 1, "{route}: key after the replay");
        let conflict = match c.changed {
            Some(changed) => {
                client
                    .send(c.method.clone(), &c.path, Some(&key), Some(changed))
                    .await
            }
            None => {
                let other = if c.template.ends_with("/interrupt") {
                    format!("/api/v1/conversations/{id}/queue/continue")
                } else {
                    format!("/api/v1/conversations/{id}/interrupt")
                };
                client.send(Method::POST, &other, Some(&key), None).await
            }
        };
        assert_eq!(conflict.status, 409, "{route}: {:?}", conflict.body);
        assert_eq!(error_code(&conflict), "idempotency_conflict", "{route}");
        assert_eq!(keys(&key).await, 1, "{route}: key after the conflict");
        checked.insert(route, first.status.as_u16());
    }
    assert_eq!(checked.len(), mutating.len());
}

#[test]
fn openapi_documents_global_server_time() {
    let document = serde_json::to_value(openapi::document()).unwrap();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if let Some(responses) = operation["responses"].as_object() {
                for (status, response) in responses {
                    assert_eq!(
                        response["headers"]["X-Server-Time-Ms"]["schema"]["type"], "integer",
                        "{method} {path} {status}: server time header"
                    );
                }
            }
        }
    }
}

#[test]
fn openapi_path_parameters_appear_in_their_path() {
    let document = serde_json::to_value(openapi::document()).unwrap();
    let mut stray = Vec::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            for parameter in operation["parameters"].as_array().into_iter().flatten() {
                let name = parameter["name"].as_str().unwrap();
                if parameter["in"] == "path" && !path.contains(&format!("{{{name}}}")) {
                    stray.push(format!("{method} {path}: {name}"));
                }
            }
        }
    }
    assert!(
        stray.is_empty(),
        "path parameters missing from the path: {stray:#?}"
    );
}

#[test]
fn openapi_documents_optional_history_query() {
    let document = serde_json::to_value(openapi::document()).unwrap();
    let parameters = document["paths"]["/api/v1/conversations/{id}/history"]["get"]["parameters"]
        .as_array()
        .unwrap();
    for name in ["before", "after"] {
        let parameter = parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(parameter["in"], "query", "{name}");
        assert_ne!(parameter["required"], true, "{name}");
    }
}

#[test]
fn openapi_documents_lane_page_with_optional_query() {
    let document = serde_json::to_value(openapi::document()).unwrap();
    let operation = &document["paths"]["/api/v1/conversations/{id}/lanes/{block_id}"]["get"];
    let parameters = operation["parameters"].as_array().unwrap();
    for name in ["before", "limit"] {
        let parameter = parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(parameter["in"], "query", "{name}");
        assert_ne!(parameter["required"], true, "{name}");
    }
    let schema = &document["components"]["schemas"]["LanePage"];
    for field in ["root", "items"] {
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field)),
            "{field}"
        );
    }
}

#[test]
fn openapi_operation_ids_are_unique_for_type_generation() {
    let document = serde_json::to_value(openapi::document()).unwrap();
    let mut seen = BTreeSet::new();
    for item in document["paths"].as_object().unwrap().values() {
        for operation in item.as_object().unwrap().values() {
            if let Some(id) = operation["operationId"].as_str() {
                assert!(seen.insert(id), "duplicate operationId: {id}");
            }
        }
    }
}
