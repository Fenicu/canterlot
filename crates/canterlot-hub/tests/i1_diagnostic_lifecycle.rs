//! Устойчивость диагностической истории на границах области, срока и соединения.

#[path = "i1_diagnostic_lifecycle/hub_process.rs"]
mod hub_process;
#[path = "i1_diagnostic_lifecycle/projection.rs"]
mod projection;
#[path = "it/support/task3.rs"]
mod wire;

use canterlot_hub::testkit::Seed;
use sqlx::PgPool;
use uuid::Uuid;

async fn disconnect(peer: wire::Client) {
    let wire::Client { tx, mut stream, .. } = peer;
    drop(tx);
    tokio::time::timeout(wire::WAIT, async {
        while stream.message().await.unwrap().is_some() {}
    })
    .await
    .expect("test peer did not detach from Control");
}

async fn installation(pool: &PgPool, seed: &Seed) -> Uuid {
    let restore = Uuid::now_v7();
    sqlx::query(
        "insert into installation(installation_id,restore_generation,owner_id) values($1,$2,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(restore)
    .bind(seed.owner_id)
    .execute(pool)
    .await
    .unwrap();
    restore
}
