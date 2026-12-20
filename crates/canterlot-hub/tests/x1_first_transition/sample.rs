use std::{fs, io::ErrorKind};

use reqwest::Method;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::fixture::{Api, CheckHttp, Side, read_attachment, seed_session_hash, sha};

pub const LINKED: &[u8] = b"Synthetic report for X1\n\x00\x01\xff\n";
pub const COLLECTABLE: &[u8] = b"Unlinked synthetic upload for X1\n\x00\x02\xfe\n";
pub const HELD: &str = "X1 held due";
pub const ORDINARY: &str = "X1 ordinary receipt";
pub const LOST: &str = "X1 lost receipt";
pub const HISTORY: &str = "X1 historical receipt";
pub const LATE: &str = "X1 late source write";

pub async fn conversation(db: &PgPool) -> Uuid {
    let owner: Uuid = sqlx::query_scalar("select owner_id from installation")
        .fetch_one(db)
        .await
        .unwrap();
    let machine = Uuid::now_v7();
    let conversation = Uuid::now_v7();
    let mut tx = db.begin().await.unwrap();
    sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'x1-machine')")
        .bind(machine)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into conversations(id,owner_id,machine_id,harness,workdir,title)
         values($1,$2,$3,'codex','/tmp/x1-project','X1 conversation')",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("insert into queue_state(conversation_id) values($1)")
        .bind(conversation)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "insert into owner_sessions(id,owner_id,token_sha256,method,authenticated_at)
         values($1,$2,$3,'recovery',now())",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(seed_session_hash())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    conversation
}

pub async fn enqueue(db: &PgPool, label: &str, due: bool) {
    sqlx::query(
        "insert into owner_pushes(id,kind,dedupe_key,payload,run_at)
         values($1,'sign_in',$2,$3,case when $4 then clock_timestamp()
                                       else clock_timestamp()+interval '1 day' end)",
    )
    .bind(Uuid::now_v7())
    .bind(label)
    .bind(json!({"title": label, "body": "Synthetic X1 notice"}))
    .bind(due)
    .execute(db)
    .await
    .unwrap();
}

pub async fn historical(db: &PgPool) {
    sqlx::query(
        "insert into owner_pushes(id,kind,dedupe_key,payload,run_at,state,attempts,last_status,created_at,updated_at)
         values($1,'sign_in',$2,'{}',now()-interval '10 days','sent',2,'204',
                now()-interval '10 days',now()-interval '10 days')",
    )
    .bind(Uuid::now_v7()).bind(HISTORY).execute(db).await.unwrap();
}

pub async fn lost_ack_push(db: &PgPool, conversation: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    let mut tx = db.begin().await.unwrap();
    sqlx::query(
        "insert into routine_reports(id,owner_id,conversation_id,title,state,body,completed_at)
         select $1, owner_id, $2, $3, 'ready', 'Synthetic routine', now() from installation",
    )
    .bind(id)
    .bind(conversation)
    .bind(LOST)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "insert into owner_pushes(id,conversation_id,kind,dedupe_key,payload,run_at)
         values($1,$2,'routine_report',$3,$4,clock_timestamp())",
    )
    .bind(Uuid::now_v7())
    .bind(conversation)
    .bind(LOST)
    .bind(json!({"report_id": id, "schedule_name": LOST}))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    id
}

pub async fn upload(api: &Api, conversation: Uuid, name: &str, bytes: &[u8]) -> Uuid {
    let payload: Value = api.request(Method::POST, "/api/v1/attachments")
        .header("Idempotency-Key", Uuid::now_v7().simple().to_string())
        .json(&json!({
            "conversation_id": conversation, "name": name, "size": bytes.len(), "sha256": sha(bytes),
        }))
        .send().await.unwrap().checked(201).await.json().await.unwrap();
    let id: Uuid = payload["id"].as_str().unwrap().parse().unwrap();
    api.request(Method::PATCH, &format!("/api/v1/attachments/{id}/content"))
        .header("Content-Type", "application/octet-stream")
        .header("Upload-Offset", "0")
        .body(bytes.to_vec())
        .send()
        .await
        .unwrap()
        .checked(204)
        .await;
    let ready: Value = api
        .request(Method::POST, &format!("/api/v1/attachments/{id}/complete"))
        .header("Idempotency-Key", Uuid::now_v7().simple().to_string())
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .checked(200)
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ready["state"], "ready");
    read_attachment(api, id, bytes).await;
    id
}

#[derive(Clone, Copy)]
pub struct Files {
    pub conversation: Uuid,
    pub linked: Uuid,
    pub collectable: Uuid,
}

impl Files {
    pub async fn link(self, api: &Api) {
        let path = self.draft_path();
        let reply: Value = api
            .request(Method::PUT, &path)
            .json(&json!({"text": "Draft at export", "attachment_ids": [self.linked]}))
            .send()
            .await
            .unwrap()
            .checked(200)
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(reply["attachment_ids"], json!([self.linked]));
        assert_eq!(api.view(&path, 200).await["revision"], reply["revision"]);
    }

    pub async fn readable(self, api: &Api, include_unlinked: bool) {
        let draft = api.view(&self.draft_path(), 200).await;
        assert_eq!(draft["text"], "Draft at export");
        assert_eq!(draft["attachment_ids"], json!([self.linked]));
        read_attachment(api, self.linked, LINKED).await;
        if include_unlinked {
            read_attachment(api, self.collectable, COLLECTABLE).await;
        }
    }

    fn draft_path(self) -> String {
        format!("/api/v1/conversations/{}/draft", self.conversation)
    }

    pub async fn snapshot(self, side: &Side) -> Value {
        let mut conn = side.db.acquire().await.unwrap();
        self.snapshot_on(&mut conn, side).await
    }

    pub async fn snapshot_on(self, conn: &mut PgConnection, side: &Side) -> Value {
        let mut value: Value = sqlx::query_scalar(
            "select jsonb_build_object(
               'pushes', coalesce((select jsonb_object_agg(dedupe_key, to_jsonb(p))
                                    from owner_pushes p), '{}'::jsonb),
               'installation', (select to_jsonb(i) from installation i),
               'draft', (select to_jsonb(d) from composer_drafts d where conversation_id=$1),
               'linked', (select to_jsonb(a) from attachments a where id=$2),
               'collectable', (select to_jsonb(a) from attachments a where id=$3)
             )",
        )
        .bind(self.conversation)
        .bind(self.linked)
        .bind(self.collectable)
        .fetch_one(conn)
        .await
        .unwrap();
        value["linked_file"] = file(side, self.linked);
        value["collectable_file"] = file(side, self.collectable);
        value
    }
}

fn file(side: &Side, id: Uuid) -> Value {
    match fs::read(side.blob(id)) {
        Ok(bytes) => json!({"size": bytes.len(), "sha256": sha(&bytes), "bytes": bytes}),
        Err(error) if error.kind() == ErrorKind::NotFound => Value::Null,
        Err(error) => panic!("read attachment {id}: {error}"),
    }
}

pub async fn row(db: &PgPool, label: &str, state: &str, attempts: i32, status: Option<&str>) {
    let actual: (String, i32, Option<String>) =
        sqlx::query_as("select state, attempts, last_status from owner_pushes where dedupe_key=$1")
            .bind(label)
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        (actual.0.as_str(), actual.1, actual.2.as_deref()),
        (state, attempts, status),
        "{label}"
    );
}

pub async fn make_due(conn: &mut PgConnection, label: &str) {
    assert_eq!(
        sqlx::query("update owner_pushes set run_at=clock_timestamp()-interval '1 second' where dedupe_key=$1")
            .bind(label).execute(conn).await.unwrap().rows_affected(),
        1,
    );
}

pub async fn defer(db: &PgPool) {
    assert_eq!(
        sqlx::query(
            "update owner_pushes set run_at=clock_timestamp()+interval '1 day' where dedupe_key=$1"
        )
        .bind(HELD)
        .execute(db)
        .await
        .unwrap()
        .rows_affected(),
        1,
    );
}
