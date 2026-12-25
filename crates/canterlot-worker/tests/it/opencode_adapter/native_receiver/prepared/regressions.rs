use super::*;

fn seed_primary(local: &Local) -> PathBuf {
    let path = local.roots[TARGET].join(".local/share/opencode/opencode.db");
    // Двойник сообщает состояние входа по HTTP. Адаптеру достаточно метаданных файла.
    fs::write(&path, b"synthetic primary").unwrap();
    path
}

#[tokio::test]
async fn sqlite_only_connected_profile_accepts_prompt() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    fs::remove_file(local.roots[TARGET].join(".local/share/opencode/auth.json")).unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());

    let started = bench.start_ok().await;
    prompt(&mut bench, &started.native_conversation_id, "SQLite only").await;
    assert!(find_exact(&bench.fake.requests(), "GET", "/api/integration/opencode").is_some());
    bench.close(CloseMode::Graceful).await;
    local.assert_no_key_opens();
}

#[tokio::test]
async fn wal_churn_allows_prompt_but_primary_replacement_blocks_next_prompt() {
    let (mut bench, local, _) = fixture();
    bench.fake.rewrite(native_script(with_go_session_reply(
        resumable(two_turns()).0,
        PermissionMode::Bypass,
    )));
    let primary = seed_primary(&local);
    let wal = primary.with_file_name("opencode.db-wal");
    fs::write(&wal, b"initial WAL").unwrap();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;

    fs::write(&wal, b"changed WAL contents").unwrap();
    prompt(
        &mut bench,
        &started.native_conversation_id,
        "after WAL churn",
    )
    .await;

    // Содержимое, метка входа, auth.json и HTTP-ответы остаются прежними.
    let replacement = primary.with_file_name("replacement.db");
    fs::copy(&primary, &replacement).unwrap();
    fs::rename(replacement, primary).unwrap();
    let mark = bench.fake.requests().len();
    let input = bench.input("after primary replacement");
    let outcome = bench.transmit(&input).await;
    let requests = bench.since(mark);
    bench.close(CloseMode::Graceful).await;
    assert_eq!(
        session_effects(&requests),
        0,
        "paid input after replacement"
    );
    assert!(
        matches!(outcome, TransmitOutcome::Rejected(_)),
        "{outcome:?}"
    );
    local.assert_no_key_opens();
}

#[tokio::test]
async fn empty_connection_reply_is_checked_with_local_login_present() {
    let (mut bench, local, _) = fixture();
    seed_primary(&local);
    bench
        .fake
        .set_override("GET", "/api/integration/opencode", &connections(false));
    configure(&mut bench, &local, local.pins[TARGET].clone());

    let result = bench.start().await;
    let requests = bench.fake.requests();
    assert!(find_exact(&requests, "GET", "/api/integration/opencode").is_some());
    assert_eq!(
        session_effects(&requests),
        0,
        "session effect without connection"
    );
    assert!(result.is_err());
    local.assert_no_key_opens();
}

#[tokio::test]
async fn late_allow_does_not_reach_server_after_login_rotation() {
    let (mut bench, local, _) = fixture();
    bench.fake.rewrite(native_script(with_go_session_reply(
        resumable(permission_script(vec![(reply_204(), false)])).0,
        PermissionMode::Ask,
    )));
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.spec.permission_mode = "ask".into();
    bench.start_ok().await;
    let input = bench.input("open permission request");
    bench.accepted(&input).await;
    let (request, _, _) = bench.until_request().await;
    assert!(bench.replies().is_empty());

    fs::write(local.roots[TARGET].join(STAMP), "rotated login").unwrap();
    let outcome = bench.deliver(&request, &allow()).await;
    let replies = bench.replies();
    bench.close(CloseMode::Graceful).await;
    assert!(
        replies.is_empty(),
        "Allow reached the server after rotation"
    );
    assert!(!outcome.is_applied(), "{outcome:?}");
    local.assert_no_key_opens();
}
