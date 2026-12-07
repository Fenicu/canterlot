//! Сколько SQL-операторов тратит чтение журнала на одну страницу.
//!
//! Тест живёт отдельным бинарником: глобальный подписчик считает события sqlx,
//! поэтому рядом не должно быть чужих запросов. Nextest запускает каждый тест
//! своим процессом, и счёт не смешивается с другими проверками.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use canterlot_hub::events::{self, NewEvent, ReadAfter, Scope};
use serde_json::json;
use tracing_subscriber::{
    layer::{Context, Layer},
    prelude::*,
};
use uuid::Uuid;

struct Counter(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> Layer<S> for Counter {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn event_read_uses_one_statement_per_page() {
    let count = Arc::new(AtomicUsize::new(0));
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(Counter(count.clone())),
    )
    .expect("subscriber");

    let pool = canterlot_hub::testkit::db().await;
    let scope = Scope::Conversation { id: Uuid::now_v7() };
    let mut tx = pool.begin().await.unwrap();
    events::append(
        &mut tx,
        NewEvent {
            scope,
            kind: "run_finished",
            conversation_id: None,
            execution_id: None,
            payload: json!({}),
            correlation_id: Uuid::now_v7(),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    count.store(0, Ordering::SeqCst);
    let ReadAfter::Events(rows) = events::read_after(&pool, &scope, 0, 100).await.unwrap() else {
        panic!("a committed page must be readable");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "страница с событиями читается одним оператором"
    );

    count.store(0, Ordering::SeqCst);
    let ReadAfter::Events(rows) = events::read_after(&pool, &scope, 1, 100).await.unwrap() else {
        panic!("the head is not a stale cursor");
    };
    assert!(rows.is_empty());
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "пустая страница тоже читается одним оператором: min(scope_seq) входит в него"
    );
}
