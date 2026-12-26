use super::{reservation, *};
use canterlot_hub::{
    delivery::{
        control::{self, CompactOutcome, ControlError, SendNowOutcome},
        submit::{ContentBlock, SubmitInput, submit_input},
    },
    session::CAPABILITY_SEND_NOW_V1,
};

async fn running_chat(f: &Fixture, binding: &pb::GoNativeExecutionBinding, pinned: bool) -> Uuid {
    let (chat, execution) = reservation::target(f, binding).await;
    let mut tx = f.pool.begin().await.unwrap();
    if pinned {
        reservation::start(f, &mut tx, chat, execution, binding).await;
    }
    let is_pinned: bool = sqlx::query_scalar("select go_native_execution_pinned($1)")
        .bind(execution)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(is_pinned, pinned);
    sqlx::query("update executions set state='running' where id=$1")
        .bind(execution)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    chat
}

async fn enqueue(f: &Fixture, chat: Uuid, text: &str) -> Uuid {
    submit_input(
        &f.pool,
        SubmitInput {
            owner_id: f.scope().owner,
            conversation_id: chat,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![ContentBlock::Text { text: text.into() }],
            received_at: f.now().await,
            correlation_id: Uuid::now_v7(),
            origin: None,
        },
    )
    .await
    .unwrap()
    .input_id
}

async fn queued_during_turn(f: &Fixture, chat: Uuid) -> Uuid {
    let running = enqueue(f, chat, "synthetic running input").await;
    // Занимаем слот для проверки вливания без назначения обычной команды
    // нативному исполнению.
    sqlx::query(
        "update queue_state set run_slot='running', run_slot_input_id=$2
         where conversation_id=$1",
    )
    .bind(chat)
    .bind(running)
    .execute(&f.pool)
    .await
    .unwrap();
    enqueue(f, chat, "synthetic queued input").await
}

async fn command_targets(
    f: &Fixture,
    chat: Uuid,
) -> Vec<(Uuid, Option<Uuid>, Option<i64>, String)> {
    sqlx::query_as(
        "select id, execution_id, execution_generation, delivery_state
         from commands where conversation_id=$1 order by id",
    )
    .bind(chat)
    .fetch_all(&f.pool)
    .await
    .unwrap()
}

async fn compact(f: &Fixture, chat: Uuid) -> Result<CompactOutcome, ControlError> {
    control::request_compaction(
        &f.pool,
        f.scope().owner,
        chat,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
    )
    .await
}

async fn send_now(f: &Fixture, chat: Uuid, input: Uuid) -> Result<SendNowOutcome, ControlError> {
    control::request_send_now(
        &f.pool,
        f.scope().owner,
        chat,
        input,
        &Uuid::now_v7().to_string(),
        Uuid::now_v7(),
        &[CAPABILITY_SEND_NOW_V1.into()],
    )
    .await
}

#[tokio::test]
async fn pinned_execution_refuses_ordinary_compaction_without_writing_commands() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let chat = running_chat(&f, &binding, true).await;
    let before = command_targets(&f, chat).await;

    let result = compact(&f, chat).await;

    assert_eq!(command_targets(&f, chat).await, before);
    assert!(
        matches!(
            result,
            Err(ControlError::InvalidRequest {
                reason: "named_conversation"
            })
        ),
        "unexpected compaction result: {result:?}"
    );
}

#[tokio::test]
async fn pinned_execution_refuses_ordinary_send_now_without_assigning_input() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let chat = running_chat(&f, &binding, true).await;
    let input = queued_during_turn(&f, chat).await;
    let before = command_targets(&f, chat).await;
    let command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(input)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(before.contains(&(command, None, None, "held".into())));

    let result = send_now(&f, chat, input).await;

    assert_eq!(command_targets(&f, chat).await, before);
    let state: String = sqlx::query_scalar("select state from inputs where id=$1")
        .bind(input)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(state, "queued");
    assert!(
        matches!(
            result,
            Err(ControlError::InvalidRequest {
                reason: "named_conversation"
            })
        ),
        "unexpected send-now result: {result:?}"
    );
}

#[tokio::test]
async fn unpinned_execution_accepts_ordinary_controls() {
    let pool = testkit::db().await;
    let (f, binding) = named_fixture(pool).await;
    let chat = running_chat(&f, &binding, false).await;
    assert!(matches!(
        compact(&f, chat).await.unwrap(),
        CompactOutcome::Requested { .. }
    ));

    let chat = running_chat(&f, &binding, false).await;
    let input = queued_during_turn(&f, chat).await;
    assert!(matches!(
        send_now(&f, chat, input).await.unwrap(),
        SendNowOutcome::Requested { .. }
    ));
}
