use super::*;

use crate::go_named::{AuthorizedGoChoice, GoPricing};
use crate::go_policy::{
    self, ApprovalConsumption, ExplicitApprovalRequest, GoPolicyError,
};
use crate::testkit;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const PROFILE: Uuid = Uuid::from_u128(0x4641_0000_0000_7000_8000_0000_0000_0001);
const REVISION: Uuid = Uuid::from_u128(0x4641_0000_0000_7000_8000_0000_0000_0002);

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-17T14:00:00Z")
        .expect("fixed UTC start")
        .with_timezone(&Utc)
        + Duration::seconds(seconds)
}

fn choice(owner: Uuid, machine: Uuid) -> AuthorizedGoChoice {
    AuthorizedGoChoice::new(
        owner,
        machine,
        "opencode",
        "go-primary",
        PROFILE,
        REVISION,
        1,
        1,
        "opencode-go/deepseek-v4.1-flash",
        GoPricing::Paid,
    )
}

fn store_blob() -> Result<
    (tempfile::TempDir, std::sync::Arc<dyn crate::attachments::BlobStore>),
    std::io::Error,
> {
    let directory = testkit::scratch_dir()?;
    let (_config, store) = testkit::test_blob_store(directory.path());
    Ok((directory, store))
}

#[tokio::test]
async fn purge_of_stopped_approved_child_revokes_consumed_approval_and_keeps_parent() -> TestResult
{
    let pool = testkit::db().await;
    let seed = testkit::seed(&pool).await;
    let owner = seed.owner_id;
    let machine = seed.machine_id;
    let parent = seed.conversation_id;
    let child = testkit::seed_conversation(&pool, owner, machine).await;
    let bystander = testkit::seed_conversation(&pool, owner, machine).await;
    sqlx::query(
        "update conversations
            set parent_conversation_id=$1, spawn_depth=1, harness='opencode',
                model='opencode-go/deepseek-v4.1-flash'
          where id=$2",
    )
    .bind(parent)
    .bind(child)
    .execute(&pool)
    .await?;
    let execution = Uuid::now_v7();
    sqlx::query(
        "insert into executions(id, conversation_id, generation, state)
         values($1,$2,1,'stopped')",
    )
    .bind(execution)
    .bind(child)
    .execute(&pool)
    .await?;
    let start_command = Uuid::now_v7();
    let turn_command = Uuid::now_v7();
    for (command, kind) in [(start_command, "go_start"), (turn_command, "go_input")] {
        sqlx::query(
            "insert into commands
               (id, machine_id, conversation_id, execution_id, execution_generation,
                kind, payload, delivery_state)
             values($1,$2,$3,$4,1,$5,'{}'::jsonb,'pending')",
        )
        .bind(command)
        .bind(machine)
        .bind(child)
        .bind(execution)
        .bind(kind)
        .execute(&pool)
        .await?;
    }
    let approval = {
        let mut tx = crate::db::begin(&pool).await?;
        let requested = go_policy::request_explicit_approval_in_tx(
            &mut tx,
            owner,
            &ExplicitApprovalRequest {
                requester_conversation_id: parent,
                operation_key: "spawn:approval-review-10a".into(),
                target_conversation_id: None,
            },
            &choice(owner, machine),
            at(0),
        )
        .await?;
        let granted = go_policy::decide_explicit_approval_in_tx(
            &mut tx,
            owner,
            requested.approval_id,
            true,
            at(1),
        )
        .await?;
        assert_eq!(granted.state, "granted");
        let consumed = go_policy::consume_explicit_approval_in_tx(
            &mut tx,
            owner,
            &ApprovalConsumption {
                approval_id: requested.approval_id,
                conversation_id: child,
                turn_command_id: turn_command,
                start_command_id: Some(start_command),
            },
            at(2),
        )
        .await?;
        assert_eq!(consumed.state, "consumed");
        assert_eq!(consumed.consumed_conversation_id, Some(child));
        assert_eq!(consumed.consumed_turn_id, Some(turn_command));
        assert_eq!(consumed.consumed_start_command_id, Some(start_command));
        tx.commit().await?;
        requested
    };
    let bystander_approval = Uuid::now_v7();
    sqlx::query(
        "insert into go_explicit_approvals
           (approval_id, owner_id, operation_key, requested_by_conversation_id,
            target_conversation_id, machine_id, harness, account, profile_id,
            binding_revision, account_revision, catalog_generation, model, pricing,
            state, requested_at, decided_at, consumed_at, consumed_conversation_id,
            consumed_turn_id, consumed_start_command_id, updated_at)
         values($1,$2,'spawn:approval-review-10a-bystander',$3,null,$4,'opencode',
                 'go-primary',$5,$6,1,1,'opencode-go/deepseek-v4.1-flash','paid',
                 'consumed',$7,$8,$9,$10,null,null,$9)",
    )
    .bind(bystander_approval)
    .bind(owner)
    .bind(parent)
    .bind(machine)
    .bind(PROFILE)
    .bind(REVISION)
    .bind(at(0))
    .bind(at(1))
    .bind(at(2))
    .bind(bystander)
    .execute(&pool)
    .await?;

    let (_directory, store) = store_blob()?;
    crate::deletion::trash(&pool, owner, child, "trash-approved-child", Uuid::now_v7()).await?;
    crate::deletion::purge(
        &pool,
        store.as_ref(),
        owner,
        child,
        DateTime::<Utc>::MAX_UTC,
        "purge-approved-child",
        Uuid::now_v7(),
    )
    .await?;

    let parent_alive: bool =
        sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
            .bind(parent)
            .fetch_one(&pool)
            .await?;
    let child_alive: bool =
        sqlx::query_scalar("select exists(select 1 from conversations where id=$1)")
            .bind(child)
            .fetch_one(&pool)
            .await?;
    assert!(parent_alive, "parent must survive the child cleanup");
    assert!(!child_alive, "child cleanup must finish");
    let mut tx = crate::db::begin(&pool).await?;
    let after = go_policy::load_explicit_approval_in_tx(&mut tx, owner, approval.approval_id)
        .await?
        .expect("approval stays with the parent");
    assert_eq!(after.state, "revoked", "cleanup must not revive approval");
    assert!(after.consumed_conversation_id.is_none());
    assert!(after.consumed_turn_id.is_none());
    assert!(after.consumed_start_command_id.is_none());
    let child_reference: bool = sqlx::query_scalar(
        "select exists(
           select 1 from go_explicit_approvals
            where approval_id=$1
              and (consumed_conversation_id=$2 or consumed_turn_id=$3
                   or consumed_start_command_id=$4))",
    )
    .bind(after.approval_id)
    .bind(child)
    .bind(turn_command)
    .bind(start_command)
    .fetch_one(&mut *tx)
    .await?;
    assert!(!child_reference, "approval must not keep child identity");
    let consume_again = go_policy::consume_explicit_approval_in_tx(
        &mut tx,
        owner,
        &ApprovalConsumption {
            approval_id: after.approval_id,
            conversation_id: parent,
            turn_command_id: turn_command,
            start_command_id: Some(start_command),
        },
        at(3),
    )
    .await;
    assert!(
        matches!(consume_again, Err(GoPolicyError::ApprovalConflict(_))),
        "revoked approval must not be consumable again: {consume_again:?}"
    );
    let decide_again = go_policy::decide_explicit_approval_in_tx(
        &mut tx,
        owner,
        after.approval_id,
        true,
        at(3),
    )
    .await;
    assert!(
        matches!(decide_again, Err(GoPolicyError::ApprovalConflict(_))),
        "revoked approval must not be granted again: {decide_again:?}"
    );
    let bystander_row = go_policy::load_explicit_approval_in_tx(&mut tx, owner, bystander_approval)
        .await?
        .expect("bystander approval");
    assert_eq!(bystander_row.state, "consumed");
    assert_eq!(bystander_row.consumed_conversation_id, Some(bystander));
    tx.rollback().await?;
    Ok(())
}
