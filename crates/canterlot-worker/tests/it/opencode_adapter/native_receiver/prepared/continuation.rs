use super::*;

/// Отказ общей базы не продолжает нативный ход сам: после смены входа
/// автоматический POST `continue` не должен обходить проверку.
#[tokio::test]
async fn native_locked_turn_has_no_unguarded_auto_continuation() {
    let (mut bench, local, _) = fixture();
    let mut script = ready();
    script_with_locked_runs(&mut script, 1);
    bench.fake.rewrite(native_script(with_go_session_reply(
        resumable(script).0,
        PermissionMode::Bypass,
    )));
    configure(&mut bench, &local, local.pins[TARGET].clone());

    bench.start_ok().await;
    let input = bench.input("native locked run");
    bench.accepted(&input).await;
    let events = bench.until_finished(input.command_id).await;
    let end = events.iter().find_map(|event| match event {
        AdapterEvent::RunFinished {
            input_command_id,
            end,
            ..
        } if *input_command_id == input.command_id => Some(*end),
        _ => None,
    });
    let prompts: Vec<Value> = bench
        .fake
        .requests()
        .into_iter()
        .filter(|request| path_of(request).ends_with("/prompt"))
        .collect();
    bench.close(CloseMode::Graceful).await;

    assert!(
        end.is_some_and(|end| end != RunEnd::Completed),
        "native lock failure must finish non-completed: {end:?}"
    );
    assert_eq!(
        prompts.len(),
        1,
        "only the original prompt may be posted: {prompts:?}"
    );
    assert!(
        prompts
            .iter()
            .all(|request| request["body"]["text"] != json!("continue")),
        "{prompts:?}"
    );
    local.assert_no_key_opens();
}
