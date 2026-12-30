use super::*;

pub(super) fn manual(key: &str, version: &str) -> Value {
    json!({"idempotency_key":key,"version":version,"goal":"Проверить импорт",
           "tasks":[{"title":"Импорт", "acceptance":"Есть пример"}]})
}

pub(super) fn linked(project: Uuid, task: &Value, key: &str) -> Value {
    let mut args = manual(key, key);
    args["project_id"] = json!(project);
    args["tasks"][0]["task_id"] = task["id"].clone();
    args["tasks"][0]["revision"] = task["revision"].clone();
    args
}

impl Board<'_> {
    pub(super) async fn writable(&self) {
        sqlx::query(
            "update conversations set permission_mode='ask', memory_project='/tmp/w' where id=$1",
        )
        .bind(self.caller.conversation_id)
        .execute(&self.context.pool)
        .await
        .unwrap();
    }

    pub(super) async fn get(&self, release: &Value) -> Result<Value, ToolError> {
        self.call("release.get", json!({"release_id":release["id"]}))
            .await
    }

    pub(super) async fn releases(&self) -> Value {
        self.call("release.list", json!({})).await.unwrap()
    }

    pub(super) async fn delete(&self) {
        let dir = testkit::scratch_dir().unwrap();
        let (_, blobs) = testkit::test_blob_store(dir.path());
        deletion::delete(
            &self.context.pool,
            blobs.as_ref(),
            self.caller.owner_id,
            self.caller.conversation_id,
            &format!("delete-{}", self.caller.conversation_id),
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn manual_without_board_is_private_and_replays_only_the_same_intent() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    a.writable().await;
    let args = manual("first", "  Straße\u{301}  ");
    let (a1, a2) = tokio::join!(
        a.call("release.create", args.clone()),
        a.call("release.create", args.clone())
    );
    let r = a1.unwrap();
    assert_eq!(r, a2.unwrap());
    assert_eq!(r["version"], "Straßé");
    assert_eq!(r["state"], "draft");
    assert_eq!(r["revision"], 1);
    assert!(r["project_id"].is_null());
    assert_eq!(r["tasks"][0]["acceptance"], "Есть пример");
    assert_eq!(a.get(&r).await.unwrap(), r);
    assert_eq!(a.releases().await["releases"][0]["id"], r["id"]);
    for conflict in [manual("first", "other"), manual("second", "STRASSÉ")] {
        assert_eq!(
            a.call("release.create", conflict)
                .await
                .unwrap_err()
                .code
                .as_str(),
            "release_conflict"
        );
    }
    let b = a.sibling().await;
    b.writable().await;
    assert_eq!(b.releases().await["releases"], json!([]));
    assert_eq!(
        b.get(&r).await.unwrap_err().code.as_str(),
        "release_not_found"
    );
    assert_ne!(id(&r), id(&b.call("release.create", args).await.unwrap()));
    let count: i64 = sqlx::query_scalar("select count(*) from plan_boards")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn combined_permission_change_serializes_before_create_and_retry() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    a.writable().await;
    let args = manual("first", "1");
    let r = a.call("release.create", args.clone()).await.unwrap();
    let mut tx = canterlot_hub::db::begin(&pool).await.unwrap();
    let pid: i32 = sqlx::query_scalar(
        "select pg_backend_pid() from queue_state where conversation_id=$1 for update",
    )
    .bind(a.caller.conversation_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let change = async {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let blocked: bool = sqlx::query_scalar("select exists(select 1 from pg_stat_activity where datname=current_database() and $1=any(pg_blocking_pids(pid)))")
                    .bind(pid).fetch_one(&pool).await.unwrap();
                if blocked { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("create must wait for the settings queue");
        sqlx::query(
            "update conversations set permission_mode='bypass',pending_settings=$2 where id=$1",
        )
        .bind(a.caller.conversation_id)
        .bind(json!({"permission_mode":"read_only","model":"synthetic"}))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    };
    let ((), result) = tokio::join!(change, a.call("release.create", manual("new", "2")));
    assert_eq!(result.unwrap_err().code, ToolErrorCode::ReadOnlySession);
    assert_eq!(
        a.call("release.create", args.clone())
            .await
            .unwrap_err()
            .code,
        ToolErrorCode::ReadOnlySession
    );
    sqlx::query(
        "update conversations set permission_mode='read_only',pending_settings=$2 where id=$1",
    )
    .bind(a.caller.conversation_id)
    .bind(json!({"permission_mode":"bypass"}))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        a.call("release.create", args).await.unwrap_err().code,
        ToolErrorCode::ReadOnlySession
    );
    assert_eq!(a.get(&r).await.unwrap(), r);
    assert_eq!(a.releases().await["releases"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn no_implicit_project_from_path_or_arguments() {
    let pool = canterlot_hub::testkit::db().await;
    let ctx = context(&pool);
    let a = Board::new(&ctx).await;
    a.writable().await;
    let task = &a.add(1).await["tasks"][0];
    let mut args = linked(Uuid::now_v7(), task, "first");
    assert_eq!(
        a.call("release.create", args.clone())
            .await
            .unwrap_err()
            .code
            .as_str(),
        "release_not_found"
    );
    args["git_origin"] = json!("https://example.com/repo");
    assert_eq!(
        a.call("release.create", args.clone())
            .await
            .unwrap_err()
            .code,
        ToolErrorCode::InvalidArguments
    );
    args.as_object_mut().unwrap().remove("git_origin");
    args.as_object_mut().unwrap().remove("project_id");
    assert_eq!(
        a.call("release.create", args).await.unwrap_err().code,
        ToolErrorCode::InvalidArguments
    );
    assert_eq!(a.releases().await["releases"], json!([]));
}
