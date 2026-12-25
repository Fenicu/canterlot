use super::*;
use std::os::unix::fs::MetadataExt as _;
use tokio::net::UnixListener;

fn scenario() -> Script {
    native_script(with_go_session_reply(
        resumable(ready()).0,
        PermissionMode::Bypass,
    ))
}

fn hold_get(script: &mut Script, route: &str, gate: &Path) {
    let reply = &mut script
        .routes
        .iter_mut()
        .find(|row| row.method == "GET" && row.path == route)
        .unwrap()
        .replies[0];
    reply.release_socket = Some(gate.to_path_buf());
}

fn replace_file(path: &Path) {
    let replacement = path.with_extension("replacement");
    let inode = fs::metadata(path).unwrap().ino();
    fs::copy(path, &replacement).unwrap();
    fs::rename(replacement, path).unwrap();
    assert_ne!(fs::metadata(path).unwrap().ino(), inode);
}

async fn during_reply(listener: UnixListener, gate: &Path, change: impl FnOnce()) {
    let (connection, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("scripted GET did not reach the barrier")
        .unwrap();
    fs::remove_file(gate).unwrap();
    change();
    drop(connection);
}

fn primary(local: &Local) -> PathBuf {
    local.roots[TARGET].join(".local/share/opencode/opencode.db")
}

async fn prompt_during_model_reply(replace_primary: bool) {
    let (mut bench, local, _) = fixture();
    let database = primary(&local);
    fs::write(&database, b"synthetic primary").unwrap();
    let gate = bench.fake.dir.path().join("model.sock");
    let mut script = scenario();
    hold_get(&mut script, "/api/model", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    let mark = bench.fake.requests().len();

    let listener = UnixListener::bind(&gate).unwrap();
    let input = bench.input("native prompt held at model lookup");
    let (outcome, ()) = tokio::join!(
        bench.transmit(&input),
        during_reply(listener, &gate, || {
            if replace_primary {
                replace_file(&database);
            } else {
                // Создание WAL меняет метаданные каталога без смены входа.
                fs::write(database.with_file_name("opencode.db-wal"), b"synthetic WAL").unwrap();
            }
        }),
    );
    let requests = bench.since(mark);
    bench.close(CloseMode::Graceful).await;

    assert!(find_exact(&requests, "GET", "/api/model").is_some());
    if replace_primary {
        assert_eq!(
            session_effects(&requests),
            0,
            "effect after primary replacement"
        );
        assert!(
            matches!(outcome, TransmitOutcome::Rejected(_)),
            "{outcome:?}"
        );
    } else {
        let path = format!("/api/session/{}/prompt", started.native_conversation_id);
        let request = find_exact(&requests, "POST", &path).expect("prompt after WAL creation");
        assert_eq!(request["body"]["text"], input.text);
        assert!(
            matches!(outcome, TransmitOutcome::Accepted(_)),
            "{outcome:?}"
        );
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn primary_replaced_while_model_reply_is_held_blocks_prompt() {
    prompt_during_model_reply(true).await;
}

#[tokio::test]
async fn wal_created_while_model_reply_is_held_allows_prompt() {
    prompt_during_model_reply(false).await;
}

async fn startup_identity(replace_auth: bool) {
    let (mut bench, local, _) = fixture();
    let database = primary(&local);
    let auth = database.with_file_name("auth.json");
    let stamp = local.roots[TARGET].join(STAMP);
    let stamp_before = fs::read(&stamp).unwrap();
    if replace_auth {
        fs::write(&database, b"synthetic primary").unwrap();
    }
    let gate = bench.fake.dir.path().join("info.sock");
    let mut script = scenario();
    hold_get(&mut script, "/api/info", &gate);
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());

    let listener = UnixListener::bind(&gate).unwrap();
    let (result, ()) = tokio::join!(
        bench.start(),
        during_reply(listener, &gate, || {
            // До первого снимка после запуска, с тем же успешным ответом /api/info.
            if replace_auth {
                replace_file(&auth);
            } else {
                assert!(!database.exists());
                fs::write(&database, b"first synthetic primary").unwrap();
            }
        }),
    );
    let requests = bench.fake.requests();
    if result.is_ok() {
        bench.close(CloseMode::Graceful).await;
    }
    assert_eq!(fs::read(stamp).unwrap(), stamp_before);
    if replace_auth {
        assert_eq!(
            session_effects(&requests),
            0,
            "effect after auth replacement"
        );
        assert!(
            matches!(
                result,
                Err(AdapterError::StartFailed("native_go_login_changed"))
            ),
            "{result:?}"
        );
    } else {
        assert!(result.is_ok(), "{result:?}");
        assert!(find_exact(&requests, "POST", "/api/session").is_some());
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn legacy_auth_replaced_during_startup_blocks_session_create() {
    startup_identity(true).await;
}

#[tokio::test]
async fn first_primary_created_during_startup_with_stable_auth_allows_session_create() {
    startup_identity(false).await;
}

#[tokio::test]
async fn native_locked_prompt_post_is_not_replayed() {
    let (mut bench, local, _) = fixture();
    let mut script = scenario();
    let index = script
        .steps
        .iter()
        .position(|step| {
            matches!(step, Step::Expect { method, path, .. }
            if method == "POST" && path.ends_with("/prompt"))
        })
        .unwrap();
    let path = script.steps[index].expected_path().unwrap().to_owned();
    script.steps.insert(
        index,
        Step::Expect {
            method: "POST".into(),
            path,
            reply: Reply {
                status: 500,
                body: Some(
                    json!({"_tag": "UnknownError", "message": "Failed to execute statement"}),
                ),
                ..Default::default()
            },
            bind: Default::default(),
        },
    );
    bench.fake.rewrite(script);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    // Повтор сразу получил бы успешный ответ без зависимости от смены входа.
    bench.adapter.set_db_lock_delays(vec![Duration::ZERO]);

    let started = bench.start_ok().await;
    let input = bench.input("locked native prompt");
    let outcome = bench.transmit(&input).await;
    let path = format!("/api/session/{}/prompt", started.native_conversation_id);
    let posts: Vec<_> = bench
        .fake
        .requests()
        .into_iter()
        .filter(|row| row["method"] == "POST" && path_of(row) == path)
        .collect();
    bench.close(CloseMode::Graceful).await;

    assert_eq!(posts.len(), 1, "locked native prompt was replayed");
    assert_eq!(posts[0]["body"]["text"], input.text);
    assert!(
        !matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    local.assert_no_key_opens();
}
