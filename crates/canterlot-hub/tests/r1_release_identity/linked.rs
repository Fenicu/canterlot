use super::drafts::{linked, manual};
use super::*;
use canterlot_hub::releases::{self, Binding};

impl Board<'_> {
    fn binding(&self, project: Uuid, repository: Uuid) -> Binding {
        Binding {
            conversation: self.caller.conversation_id,
            project,
            repository,
            domain: "work".into(),
            machine: self.caller.machine_id,
            workdir: "/tmp/w".into(),
        }
    }

    async fn confirm(&self, project: Uuid, repository: Uuid) {
        self.writable().await;
        releases::bind(
            &self.context.pool,
            self.caller.owner_id,
            &self.binding(project, repository),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn equal_paths_are_not_authority_and_revocation_blocks_replay() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    let owner = a.caller.owner_id;
    let machine = Uuid::now_v7();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'machine-b')")
        .bind(machine)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    let b = Board {
        context: &ctx,
        caller: Caller {
            machine_id: machine,
            conversation_id: testkit::seed_conversation(&pool, owner, machine).await,
            ..a.caller
        },
    };
    let first = Uuid::now_v7();
    let second = Uuid::now_v7();
    let repo = Uuid::now_v7();
    a.confirm(first, repo).await;
    let mut wrong = b.binding(first, repo);
    wrong.machine = a.caller.machine_id;
    assert!(releases::bind(&pool, owner, &wrong).await.is_err());
    b.confirm(second, Uuid::now_v7()).await;
    let other = a.sibling().await;
    other.writable().await;
    assert!(
        releases::bind(&pool, owner, &other.binding(second, repo))
            .await
            .is_err()
    );
    let mut args = manual("key", "2.4");
    args["project_id"] = json!(first);
    let r = a.call("release.create", args.clone()).await.unwrap();
    for denied in [&b, &other] {
        assert_eq!(
            denied.get(&r).await.unwrap_err().code.as_str(),
            "release_not_found"
        );
        assert_eq!(denied.releases().await["releases"], json!([]));
        assert_eq!(
            denied
                .call("release.create", args.clone())
                .await
                .unwrap_err()
                .code
                .as_str(),
            "release_not_found"
        );
    }
    let mut own = args.clone();
    own["project_id"] = json!(second);
    assert_ne!(id(&r), id(&b.call("release.create", own).await.unwrap()));
    other.confirm(first, repo).await;
    assert_eq!(other.get(&r).await.unwrap(), r);
    assert_eq!(
        other
            .call("release.create", args.clone())
            .await
            .unwrap_err()
            .code
            .as_str(),
        "release_conflict"
    );
    sqlx::query("update conversations set memory_domain='personal' where id=$1")
        .bind(other.caller.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        other.get(&r).await.unwrap_err().code.as_str(),
        "release_not_found"
    );
    releases::revoke(&pool, owner, a.caller.conversation_id, first)
        .await
        .unwrap();
    assert_eq!(
        a.get(&r).await.unwrap_err().code.as_str(),
        "release_not_found"
    );
    assert_eq!(
        a.call("release.create", args)
            .await
            .unwrap_err()
            .code
            .as_str(),
        "release_not_found"
    );
}

#[tokio::test]
async fn membership_survives_atomic_adoption_archive_and_both_deletions() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    let b = a.sibling().await;
    let wrong = a.sibling().await;
    let survivor = a.sibling().await;
    let project = Uuid::now_v7();
    let repo = Uuid::now_v7();
    for board in [&a, &b, &survivor] {
        board.confirm(project, repo).await;
    }
    wrong.confirm(Uuid::now_v7(), Uuid::now_v7()).await;
    a.add(2).await;
    a.call(
        "plan.update",
        json!({"number":1,"note":"board-only-text","title":"private-title"}),
    )
    .await
    .unwrap();
    let task = a.task(1).await;
    let args = linked(project, &task, "one");
    let r = a.call("release.create", args.clone()).await.unwrap();
    assert_eq!(r["tasks"][0]["task_id"], task["id"]);
    assert_eq!(r["tasks"][0]["revision"], task["revision"]);
    assert!(!r.to_string().contains("board-only-text"));
    assert!(!r.to_string().contains("private-title"));
    let before = a.list().await;
    assert!(wrong.adopt(a.caller.conversation_id).await.is_err());
    assert_eq!(a.list().await, before);
    assert_eq!(wrong.list().await["tasks"], json!([]));
    sqlx::query("update conversations set permission_mode='read_only' where id=$1")
        .bind(b.caller.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        b.adopt(a.caller.conversation_id).await.unwrap_err().code,
        ToolErrorCode::ReadOnlySession
    );
    assert_eq!(a.list().await, before);
    b.writable().await;
    b.add(1).await;
    b.adopt(a.caller.conversation_id).await.unwrap();
    let moved = b.task(2).await;
    assert_eq!(id(&moved), id(&task));
    assert_eq!(
        b.call("release.create", linked(project, &moved, "two"))
            .await
            .unwrap_err()
            .code
            .as_str(),
        "release_conflict"
    );
    assert_eq!(a.call("release.create", args).await.unwrap(), r);
    a.delete().await;
    b.call(
        "plan.update",
        json!({"number":2,"state":"done","title":"changed"}),
    )
    .await
    .unwrap();
    b.call("plan.archive", json!({"numbers":[2]}))
        .await
        .unwrap();
    assert_eq!(b.get(&r).await.unwrap(), r);
    b.delete().await;
    let rows: i64 = sqlx::query_scalar("select count(*) from plan_tasks where id=$1")
        .bind(id(&task))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(survivor.get(&r).await.unwrap(), r);
}

#[tokio::test]
async fn two_controllers_cannot_claim_one_task_and_stale_snapshots_roll_back() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    let project = Uuid::now_v7();
    a.confirm(project, Uuid::now_v7()).await;
    a.add(2).await;
    let one = a.task(1).await;
    let two = a.task(2).await;
    let mut stale = linked(project, &one, "a");
    stale["tasks"]
        .as_array_mut()
        .unwrap()
        .push(linked(project, &two, "b")["tasks"][0].clone());
    let mut edit = canterlot_hub::db::begin(&pool).await.unwrap();
    sqlx::query("update plan_tasks set revision=revision+1,state='done' where id=$1")
        .bind(id(&two))
        .execute(&mut *edit)
        .await
        .unwrap();
    let (result, commit) = tokio::join!(a.call("release.create", stale), edit.commit());
    commit.unwrap();
    assert_eq!(result.unwrap_err().code.as_str(), "release_conflict");
    assert_eq!(a.releases().await["releases"], json!([]));
    let (x, y) = tokio::join!(
        a.call("release.create", linked(project, &one, "a")),
        a.call("release.create", linked(project, &one, "b"))
    );
    let (winner, loser) = if x.is_ok() { (x, y) } else { (y, x) };
    assert_eq!(loser.unwrap_err().code.as_str(), "release_conflict");
    let r = winner.unwrap();
    assert_eq!(r["tasks"][0]["task_id"], one["id"]);
    assert_eq!(a.releases().await["releases"].as_array().unwrap().len(), 1);
}
