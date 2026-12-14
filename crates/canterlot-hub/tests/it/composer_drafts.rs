//! Черновик поля ввода: серверная копия, общая для устройств владельца.

use axum::http::Method;
use canterlot_hub::{
    drafts::{self, SuggestionDraftError, SuggestionText},
    http::{self, AppState},
    testkit::{self, TestClient},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

struct Fixture {
    pool: PgPool,
    client: TestClient,
    owner: Uuid,
    machine: Uuid,
    conversation: Uuid,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(pool: PgPool) -> Self {
        let (deps, dir) =
            testkit::test_app_deps(pool.clone(), testkit::test_http_config(), None).await;
        let owner = deps.installation.owner_id;
        let machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'test')")
            .bind(machine)
            .bind(owner)
            .execute(&pool)
            .await
            .unwrap();
        testkit::seed_catalog(&pool, machine).await;
        let conversation = testkit::seed_conversation(&pool, owner, machine).await;
        let client = TestClient::in_process(http::router(AppState::new(deps))).as_owner();
        Self {
            pool,
            client,
            owner,
            machine,
            conversation,
            _dir: dir,
        }
    }

    async fn put(&self, id: Uuid, body: Value, status: u16) -> Value {
        let response = self
            .client
            .send(
                Method::PUT,
                &format!("/api/v1/conversations/{id}/draft"),
                Some(&Uuid::now_v7().to_string()),
                Some(body),
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            status,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        if response.body.is_empty() {
            Value::Null
        } else {
            response.json()
        }
    }

    async fn get(&self, id: Uuid) -> Value {
        let response = self
            .client
            .send(
                Method::GET,
                &format!("/api/v1/conversations/{id}/draft"),
                None,
                None,
            )
            .await;
        assert_eq!(
            response.status.as_u16(),
            200,
            "{}",
            String::from_utf8_lossy(&response.body)
        );
        response.json()
    }

    async fn conversation(&self) -> Uuid {
        testkit::seed_conversation(&self.pool, self.owner, self.machine).await
    }

    async fn empty_state(&self, conversation: Uuid) -> Option<drafts::EmptyDraftState> {
        self.empty_state_as(self.owner, conversation).await
    }

    async fn empty_state_as(
        &self,
        owner: Uuid,
        conversation: Uuid,
    ) -> Option<drafts::EmptyDraftState> {
        let mut tx = self.pool.begin().await.unwrap();
        let state = drafts::empty_state_in_tx(&mut tx, owner, conversation)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        state
    }

    async fn insert(
        &self,
        owner: Uuid,
        conversation: Uuid,
        expected: drafts::EmptyDraftState,
        text: &str,
    ) -> Result<drafts::DraftView, SuggestionDraftError> {
        let suggestion = SuggestionText::new(text).expect("suggestion text should be valid");
        let mut tx = self.pool.begin().await.unwrap();
        match drafts::insert_suggestion_in_tx(
            &mut tx,
            owner,
            conversation,
            expected,
            &suggestion,
            None,
            Uuid::now_v7(),
        )
        .await
        {
            Ok(view) => {
                tx.commit().await.unwrap();
                Ok(view)
            }
            Err(error) => {
                tx.rollback().await.unwrap();
                Err(error)
            }
        }
    }

    async fn fence(&self, conversation: Uuid) -> i64 {
        sqlx::query_scalar("select composer_draft_empty_revision from conversations where id=$1")
            .bind(conversation)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn draft_events(&self) -> Vec<Value> {
        self.draft_events_in(self.conversation).await
    }

    async fn draft_events_in(&self, conversation: Uuid) -> Vec<Value> {
        sqlx::query_scalar(
            "select payload from events where scope=$1 and kind='draft_changed' order by scope_seq",
        )
        .bind(format!("conversation:{conversation}"))
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn stored_text(&self) -> Option<String> {
        self.stored_text_in(self.conversation).await
    }

    async fn stored_text_in(&self, conversation: Uuid) -> Option<String> {
        sqlx::query_scalar("select text from composer_drafts where conversation_id=$1")
            .bind(conversation)
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
}

async fn insert_committed(
    pool: PgPool,
    owner: Uuid,
    conversation: Uuid,
    expected: drafts::EmptyDraftState,
    suggestion: SuggestionText,
) -> Result<drafts::DraftView, SuggestionDraftError> {
    let mut tx = pool.begin().await.unwrap();
    match drafts::insert_suggestion_in_tx(
        &mut tx,
        owner,
        conversation,
        expected,
        &suggestion,
        None,
        Uuid::now_v7(),
    )
    .await
    {
        Ok(view) => {
            tx.commit().await.unwrap();
            Ok(view)
        }
        Err(error) => {
            tx.rollback().await.unwrap();
            Err(error)
        }
    }
}

#[tokio::test]
async fn put_get_round_trip_keeps_revision_and_updated_at() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let empty = f.get(f.conversation).await;
    assert_eq!(empty["text"], "");
    assert_eq!(empty["revision"], 0);
    assert!(empty["updated_at"].is_null());

    let first = f
        .put(
            f.conversation,
            json!({"text":"привет с телефона","base_revision":0,"device_id":"phone"}),
            200,
        )
        .await;
    assert_eq!(first["text"], "привет с телефона");
    let first_revision = first["revision"].as_i64().unwrap();
    assert!(first_revision > 0);
    assert!(first["updated_at"].as_str().unwrap().contains('T'));
    assert!(f.empty_state(f.conversation).await.is_none());

    let loaded = f.get(f.conversation).await;
    assert_eq!(loaded["text"], "привет с телефона");
    assert_eq!(loaded["revision"], first_revision);

    // Устаревшая база не перезаписывает свежий черновик.
    f.put(
        f.conversation,
        json!({"text":"продолжил на компьютере","base_revision":first_revision - 1,"device_id":"desktop"}),
        409,
    )
    .await;

    let second = f
        .put(
            f.conversation,
            json!({"text":"продолжил на компьютере","base_revision":first_revision,"device_id":"desktop"}),
            200,
        )
        .await;
    assert_eq!(second["text"], "продолжил на компьютере");
    assert!(second["revision"].as_i64().unwrap() > first_revision);
}

#[tokio::test]
async fn sending_an_input_clears_the_draft_in_the_same_transaction() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let stale = f.empty_state(f.conversation).await.expect("empty state");
    f.put(
        f.conversation,
        json!({"text":"сейчас отправлю","base_revision":0,"device_id":"phone"}),
        200,
    )
    .await;

    let response = f
        .client
        .send(
            Method::POST,
            &format!("/api/v1/conversations/{}/inputs", f.conversation),
            Some("send-clears-draft"),
            Some(json!({
                "content":[{"type":"text","text":"сейчас отправлю"}],
                "device_id":"phone"
            })),
        )
        .await;
    assert_eq!(
        response.status.as_u16(),
        201,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    assert!(f.stored_text().await.is_none());
    let events = f.draft_events().await;
    let last = events.last().unwrap();
    assert_eq!(last["text"], "");
    assert_eq!(last["device_id"], "phone");
    // Очистка при отправке двигает тот же забор, что видят подсказки.
    assert_eq!(
        last["revision"].as_i64(),
        Some(f.fence(f.conversation).await)
    );
    assert!(f.empty_state(f.conversation).await.is_some());
    let refused = f
        .insert(f.owner, f.conversation, stale, "Нельзя.")
        .await
        .unwrap_err();
    assert!(matches!(refused, SuggestionDraftError::Stale));
}

#[tokio::test]
async fn clearing_without_a_draft_is_a_noop_for_the_fence() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let state = f.empty_state(f.conversation).await.expect("empty state");

    let noop = f
        .put(f.conversation, json!({"text":"","base_revision":0}), 200)
        .await;
    assert_eq!(noop["revision"], 0);
    assert_eq!(f.fence(f.conversation).await, 0);
    assert!(f.draft_events().await.is_empty());

    let mut tx = f.pool.begin().await.unwrap();
    drafts::clear_in_tx(&mut tx, f.conversation, None, Uuid::now_v7())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(f.fence(f.conversation).await, 0);
    assert!(f.draft_events().await.is_empty());
    // Ни один пустой путь не сжёг наблюдённое состояние.
    assert!(
        f.insert(f.owner, f.conversation, state, "Единственная.")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn ordinary_empty_put_advances_the_fence_and_refuses_the_old_state() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let stale = f.empty_state(f.conversation).await.expect("empty state");

    let first = f
        .put(
            f.conversation,
            json!({"text":"черновик","base_revision":0,"device_id":"phone"}),
            200,
        )
        .await;
    assert!(f.empty_state(f.conversation).await.is_none());
    let revision = first["revision"].as_i64().unwrap();
    let cleared = f
        .put(
            f.conversation,
            json!({"text":"","base_revision":revision,"device_id":"phone"}),
            200,
        )
        .await;
    let fence = f.fence(f.conversation).await;
    assert_eq!(cleared["revision"].as_i64(), Some(fence));
    assert!(cleared["revision"].as_i64().unwrap() > revision);
    assert!(matches!(
        f.insert(f.owner, f.conversation, stale, "Нельзя.")
            .await
            .unwrap_err(),
        SuggestionDraftError::Stale
    ));

    let fresh = f.empty_state(f.conversation).await.expect("empty state");
    assert!(
        f.insert(f.owner, f.conversation, fresh, "Можно.")
            .await
            .is_ok()
    );
    // Вставка подсказки не двигает забор: он остаётся отметкой последней очистки.
    assert_eq!(f.fence(f.conversation).await, fence);
}

#[tokio::test]
async fn suggestion_inserts_a_regular_draft_at_the_observed_empty_state() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let empty = f.empty_state(f.conversation).await.expect("empty state");

    let view = f
        .insert(f.owner, f.conversation, empty, "  Продолжи с тестом.  ")
        .await
        .unwrap();
    assert_eq!(view.text, "Продолжи с тестом.");
    assert!(view.revision > 0);
    assert!(view.updated_at.is_some());
    let debug = format!("{view:?}");
    assert!(!debug.contains("Продолжи"), "{debug}");
    assert!(debug.contains("text_bytes"));

    let (text, attachments, revision, device): (String, Value, i64, Option<String>) =
        sqlx::query_as(
            "select text, attachment_ids, revision, device_id from composer_drafts where conversation_id=$1",
        )
        .bind(f.conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(text, "Продолжи с тестом.");
    assert_eq!(attachments, json!([]));
    assert_eq!(revision, view.revision);
    assert_eq!(device, None);

    let loaded = f.get(f.conversation).await;
    assert_eq!(loaded["text"], "Продолжи с тестом.");
    assert_eq!(loaded["revision"], view.revision);

    let events = f.draft_events().await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["conversation_id"], json!(f.conversation));
    assert_eq!(event["revision"], view.revision);
    assert_eq!(event["text"], "Продолжи с тестом.");
    assert_eq!(event["attachment_ids"], json!([]));
    assert_eq!(event["device_id"], Value::Null);

    assert!(f.empty_state(f.conversation).await.is_none());
    assert!(matches!(
        f.insert(f.owner, f.conversation, empty, "Ещё раз.")
            .await
            .unwrap_err(),
        SuggestionDraftError::NotEmpty
    ));
    assert_eq!(f.draft_events().await.len(), 1);
    assert_eq!(f.stored_text().await.as_deref(), Some("Продолжи с тестом."));
}

#[tokio::test]
async fn stale_empty_state_is_refused_after_another_device_creates_and_clears() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    // Первое устройство держит наблюдение в открытой транзакции.
    let mut observer = f.pool.begin().await.unwrap();
    let stale = drafts::empty_state_in_tx(&mut observer, f.owner, f.conversation)
        .await
        .unwrap()
        .expect("empty state");

    // Второе устройство заводит черновик и очищает его, пока наблюдение открыто.
    f.put(
        f.conversation,
        json!({"text":"с телефона","base_revision":0,"device_id":"phone"}),
        200,
    )
    .await;
    f.put(
        f.conversation,
        json!({"text":"","base_revision":0,"device_id":"phone"}),
        200,
    )
    .await;
    assert!(f.stored_text().await.is_none());
    assert_eq!(f.draft_events().await.len(), 2);

    let suggestion = SuggestionText::new("Продолжи.").unwrap();
    let refused = drafts::insert_suggestion_in_tx(
        &mut observer,
        f.owner,
        f.conversation,
        stale,
        &suggestion,
        None,
        Uuid::now_v7(),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, SuggestionDraftError::Stale));
    observer.rollback().await.unwrap();
    assert!(f.stored_text().await.is_none());
    assert_eq!(f.draft_events().await.len(), 2);

    let fresh = f.empty_state(f.conversation).await.expect("empty state");
    assert!(
        f.insert(f.owner, f.conversation, fresh, "Продолжи.")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn empty_state_is_bound_to_its_owner_and_conversation() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let other = f.conversation().await;
    let own_state = f.empty_state(f.conversation).await.expect("empty state");
    assert!(matches!(
        f.insert(f.owner, other, own_state, "Нельзя.")
            .await
            .unwrap_err(),
        SuggestionDraftError::InvalidBinding
    ));

    let foreign = testkit::seed(&f.pool).await;
    let foreign_state = f
        .empty_state_as(foreign.owner_id, foreign.conversation_id)
        .await
        .expect("empty state");
    assert!(matches!(
        f.insert(
            foreign.owner_id,
            foreign.conversation_id,
            own_state,
            "Нельзя."
        )
        .await
        .unwrap_err(),
        SuggestionDraftError::InvalidBinding
    ));
    assert!(
        f.insert(
            foreign.owner_id,
            foreign.conversation_id,
            foreign_state,
            "Можно."
        )
        .await
        .is_ok()
    );
    assert!(f.stored_text_in(other).await.is_none());
}

#[tokio::test]
async fn purging_the_conversation_removes_the_draft_and_its_fence() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let state = f.empty_state(f.conversation).await.expect("empty state");
    f.insert(f.owner, f.conversation, state, "До удаления.")
        .await
        .unwrap();

    let trashed = f
        .client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{}", f.conversation),
            Some("trash-fence"),
            None,
        )
        .await;
    assert_eq!(
        trashed.status.as_u16(),
        204,
        "{}",
        String::from_utf8_lossy(&trashed.body)
    );
    let purged = f
        .client
        .send(
            Method::DELETE,
            &format!("/api/v1/conversations/{}/trash", f.conversation),
            Some("purge-fence"),
            None,
        )
        .await;
    assert_eq!(
        purged.status.as_u16(),
        204,
        "{}",
        String::from_utf8_lossy(&purged.body)
    );

    let exists: bool = sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
        .bind(f.conversation)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!exists);
    let drafts: i64 =
        sqlx::query_scalar("select count(*) from composer_drafts where conversation_id=$1")
            .bind(f.conversation)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(drafts, 0);

    let mut tx = f.pool.begin().await.unwrap();
    assert!(
        drafts::empty_state_in_tx(&mut tx, f.owner, f.conversation)
            .await
            .unwrap()
            .is_none()
    );
    let suggestion = SuggestionText::new("После удаления.").unwrap();
    assert!(matches!(
        drafts::insert_suggestion_in_tx(
            &mut tx,
            f.owner,
            f.conversation,
            state,
            &suggestion,
            None,
            Uuid::now_v7()
        )
        .await,
        Err(SuggestionDraftError::NotEligible)
    ));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn one_of_two_concurrent_suggestions_wins_and_the_other_is_refused() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let state = f.empty_state(f.conversation).await.expect("empty state");
    let first = SuggestionText::new("Первый вариант.").unwrap();
    let second = SuggestionText::new("Второй вариант.").unwrap();

    let (left, right) = tokio::join!(
        insert_committed(f.pool.clone(), f.owner, f.conversation, state, first),
        insert_committed(f.pool.clone(), f.owner, f.conversation, state, second)
    );
    match (left, right) {
        (Ok(_), Err(SuggestionDraftError::NotEmpty))
        | (Err(SuggestionDraftError::NotEmpty), Ok(_)) => {}
        (left, right) => panic!("unexpected results: {left:?} {right:?}"),
    }
    assert!(f.empty_state(f.conversation).await.is_none());
    assert_eq!(f.draft_events().await.len(), 1);
}

#[tokio::test]
async fn empty_state_and_insert_exclude_foreign_side_delegated_orphan_and_trashed() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let other = testkit::seed(&f.pool).await;

    let side = f.conversation().await;
    sqlx::query("update conversations set side_of=$2 where id=$1")
        .bind(side)
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let delegated = f.conversation().await;
    sqlx::query("update conversations set parent_conversation_id=$2,spawn_depth=1 where id=$1")
        .bind(delegated)
        .bind(f.conversation)
        .execute(&f.pool)
        .await
        .unwrap();
    let orphan = f.conversation().await;
    sqlx::query("update conversations set spawn_depth=1 where id=$1")
        .bind(orphan)
        .execute(&f.pool)
        .await
        .unwrap();
    let trashed = f.conversation().await;
    sqlx::query("update conversations set trashed_at=clock_timestamp() where id=$1")
        .bind(trashed)
        .execute(&f.pool)
        .await
        .unwrap();

    let expected = f.empty_state(f.conversation).await.expect("empty state");
    for (owner, conversation) in [
        (f.owner, other.conversation_id),
        (f.owner, Uuid::now_v7()),
        (f.owner, side),
        (f.owner, delegated),
        (f.owner, orphan),
        (f.owner, trashed),
    ] {
        assert!(f.empty_state_as(owner, conversation).await.is_none());
        let refused = f
            .insert(owner, conversation, expected, "Нельзя.")
            .await
            .unwrap_err();
        assert!(
            matches!(refused, SuggestionDraftError::NotEligible),
            "{conversation}"
        );
    }
    assert!(f.draft_events_in(f.conversation).await.is_empty());

    let suggestion = SuggestionText::new("Нельзя.").unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    assert!(matches!(
        drafts::empty_state_in_tx(&mut tx, Uuid::nil(), f.conversation).await,
        Err(SuggestionDraftError::InvalidBinding)
    ));
    assert!(matches!(
        drafts::insert_suggestion_in_tx(
            &mut tx,
            f.owner,
            Uuid::nil(),
            expected,
            &suggestion,
            None,
            Uuid::now_v7()
        )
        .await,
        Err(SuggestionDraftError::InvalidBinding)
    ));
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn an_existing_nonempty_row_is_never_an_empty_state() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let text_row = f.conversation().await;
    let text_state = f.empty_state(text_row).await.expect("empty state");
    sqlx::query(
        "insert into composer_drafts(conversation_id,owner_id,text,revision) values($1,$2,'уже есть',1)",
    )
    .bind(text_row)
    .bind(f.owner)
    .execute(&f.pool)
    .await
    .unwrap();
    let attachment_row = f.conversation().await;
    let attachment_state = f.empty_state(attachment_row).await.expect("empty state");
    let attachment = Uuid::now_v7();
    sqlx::query(
        "insert into composer_drafts(conversation_id,owner_id,text,attachment_ids,revision)
         values($1,$2,'',$3,1)",
    )
    .bind(attachment_row)
    .bind(f.owner)
    .bind(json!([attachment]))
    .execute(&f.pool)
    .await
    .unwrap();

    for (conversation, expected) in [(text_row, text_state), (attachment_row, attachment_state)] {
        assert!(f.empty_state(conversation).await.is_none());
        let refused = f
            .insert(f.owner, conversation, expected, "Нельзя.")
            .await
            .unwrap_err();
        assert!(matches!(refused, SuggestionDraftError::NotEmpty));
    }
    let (text, attachments): (String, Value) =
        sqlx::query_as("select text, attachment_ids from composer_drafts where conversation_id=$1")
            .bind(attachment_row)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(text, "");
    assert_eq!(attachments, json!([attachment]));
    assert_eq!(
        f.stored_text_in(text_row).await.as_deref(),
        Some("уже есть")
    );
    assert!(f.draft_events_in(text_row).await.is_empty());
}

#[tokio::test]
async fn rollback_leaves_no_draft_or_event_and_keeps_the_fence() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let state = f.empty_state(f.conversation).await.expect("empty state");
    let before = f.draft_events().await.len();
    let suggestion = SuggestionText::new("Откат.").unwrap();

    let mut tx = f.pool.begin().await.unwrap();
    let view = drafts::insert_suggestion_in_tx(
        &mut tx,
        f.owner,
        f.conversation,
        state,
        &suggestion,
        None,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(view.revision > 0);
    let inside: Option<String> =
        sqlx::query_scalar("select text from composer_drafts where conversation_id=$1")
            .bind(f.conversation)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
    assert_eq!(inside.as_deref(), Some("Откат."));
    let events_inside: i64 =
        sqlx::query_scalar("select count(*) from events where scope=$1 and kind='draft_changed'")
            .bind(format!("conversation:{}", f.conversation))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(events_inside, before as i64 + 1);
    tx.rollback().await.unwrap();

    assert!(f.stored_text().await.is_none());
    assert_eq!(f.draft_events().await.len(), before);
    assert!(
        f.insert(f.owner, f.conversation, state, "После отката.")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn transaction_bound_functions_refuse_autocommit() {
    let pool = canterlot_hub::testkit::db().await;
    let f = Fixture::new(pool).await;
    let state = f.empty_state(f.conversation).await.expect("empty state");
    let suggestion = SuggestionText::new("Нельзя.").unwrap();
    let mut conn = f.pool.acquire().await.unwrap();
    assert!(matches!(
        drafts::empty_state_in_tx(&mut conn, f.owner, f.conversation).await,
        Err(SuggestionDraftError::Autocommit)
    ));
    assert!(matches!(
        drafts::insert_suggestion_in_tx(
            &mut conn,
            f.owner,
            f.conversation,
            state,
            &suggestion,
            None,
            Uuid::now_v7()
        )
        .await,
        Err(SuggestionDraftError::Autocommit)
    ));
    assert!(f.stored_text().await.is_none());
    assert!(f.draft_events().await.is_empty());
}

#[tokio::test]
async fn suggestion_text_validation_is_strict() {
    for text in [
        "",
        " \n\t ",
        "/help",
        "  !ls",
        "hello\u{0}world",
        "hello\u{7}world",
        "line\rbreak",
        "a\u{202e}b",
        "a\u{2066}b",
        "\u{2800}",
        "\u{200d}/model",
        "a\u{feff}b",
        "a\u{fe0f}",
    ] {
        assert!(
            matches!(
                SuggestionText::new(text),
                Err(SuggestionDraftError::InvalidText)
            ),
            "{text:?}"
        );
    }
    assert!(matches!(
        SuggestionText::new("a".repeat(2049)),
        Err(SuggestionDraftError::TooLong)
    ));
    assert!(SuggestionText::new("a".repeat(2048)).is_ok());
    assert!(SuggestionText::new("я".repeat(1024)).is_ok());
    assert!(matches!(
        SuggestionText::new("я".repeat(1025)),
        Err(SuggestionDraftError::TooLong)
    ));
    assert!(SuggestionText::new("  Продолжи  ").is_ok());
    let debug = format!("{:?}", SuggestionText::new("секрет").unwrap());
    assert!(!debug.contains("секрет"), "{debug}");
    assert!(debug.contains("text_bytes"));
}

#[sqlx::test(migrations = false)]
async fn migration_0187_adds_a_zero_fence_without_making_existing_rows_empty(pool: PgPool) {
    let old = sqlx::migrate::Migrator {
        migrations: canterlot_hub::db::MIGRATOR
            .iter()
            .filter(|migration| migration.version < 187)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    let seed = testkit::seed(&pool).await;
    let empty = testkit::seed_conversation(&pool, seed.owner_id, seed.machine_id).await;
    sqlx::query(
        "insert into composer_drafts(conversation_id,owner_id,text,revision)
         values($1,$2,'старый черновик',7)",
    )
    .bind(seed.conversation_id)
    .bind(seed.owner_id)
    .execute(&pool)
    .await
    .unwrap();

    canterlot_hub::db::MIGRATOR.run(&pool).await.unwrap();

    let fences: (i64, i64) = sqlx::query_as(
        "select (select composer_draft_empty_revision from conversations where id=$1),
                (select composer_draft_empty_revision from conversations where id=$2)",
    )
    .bind(seed.conversation_id)
    .bind(empty)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(fences, (0, 0));
    assert!(
        sqlx::query("update conversations set composer_draft_empty_revision=-1 where id=$1")
            .bind(empty)
            .execute(&pool)
            .await
            .is_err()
    );

    let mut tx = pool.begin().await.unwrap();
    assert!(
        drafts::empty_state_in_tx(&mut tx, seed.owner_id, seed.conversation_id)
            .await
            .unwrap()
            .is_none()
    );
    let state = drafts::empty_state_in_tx(&mut tx, seed.owner_id, empty)
        .await
        .unwrap()
        .expect("empty state");
    let suggestion = SuggestionText::new("После миграции.").unwrap();
    let inserted = drafts::insert_suggestion_in_tx(
        &mut tx,
        seed.owner_id,
        empty,
        state,
        &suggestion,
        None,
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert!(inserted.revision > 0);
    tx.rollback().await.unwrap();

    let text: String =
        sqlx::query_scalar("select text from composer_drafts where conversation_id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(text, "старый черновик");
    let cleared = drafts::put(
        &pool,
        seed.owner_id,
        seed.conversation_id,
        drafts::PutDraft {
            text: String::new(),
            attachment_ids: Vec::new(),
            base_revision: 0,
            device_id: None,
        },
        Uuid::now_v7(),
    )
    .await
    .unwrap();
    assert_eq!(cleared.text, "");
    let fence: i64 =
        sqlx::query_scalar("select composer_draft_empty_revision from conversations where id=$1")
            .bind(seed.conversation_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(fence, cleared.revision);
    let mut tx = pool.begin().await.unwrap();
    assert!(
        drafts::empty_state_in_tx(&mut tx, seed.owner_id, seed.conversation_id)
            .await
            .unwrap()
            .is_some()
    );
    tx.rollback().await.unwrap();
}
