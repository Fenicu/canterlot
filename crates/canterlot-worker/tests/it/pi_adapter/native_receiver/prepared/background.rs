use super::*;

fn owner_settings(bench: &mut Bench, local: &Local) -> Vec<(PathBuf, String)> {
    bench.spec.instructions.mode = InstructionMode::Owner;
    bench.spec.isolate_mcp = false;
    let project = bench.spec.workdir.join(".pi");
    fs::create_dir(&project).unwrap();
    let prepared = local.roots[TARGET].join(".pi/agent");
    let files = vec![
        (
            project.join("settings.json"),
            r#"{"compaction":{"enabled":true},"cacheWarming":"idle"}"#.to_owned(),
        ),
        (
            prepared.join("settings.json"),
            r#"{"compaction":{"enabled":true},"cacheWarming":"streaming"}"#.to_owned(),
        ),
        (prepared.join("trust.json"), "{}".to_owned()),
    ];
    for (path, contents) in &files {
        fs::write(path, contents).unwrap();
    }
    files
}

fn assert_policy(log: &Path, expected_children: usize) {
    let rows = observations(log);
    let children: Vec<_> = rows.iter().filter(|row| row["op"] == "exec").collect();
    assert_eq!(children.len(), expected_children);
    for row in children {
        assert_receiver(row);
        assert_eq!(row["no_approve"], true);
        assert_eq!(row["private_settings"]["auto_compaction"], false);
        assert_eq!(row["private_settings"]["cache_warming"], "off");
    }
}

fn state_fault(bench: &Bench, states: &str) {
    fs::write(bench._root.path().join("fixture-compaction-state"), states).unwrap();
}

#[tokio::test]
async fn g2_376_fresh_resume_and_replacement_use_private_background_policy() {
    let (mut bench, local, log) = fixture();
    let files = owner_settings(&mut bench, &local);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let fresh = bench.start_ok().await;
    bench.turn("Fresh prompt").await;
    bench.close().await;
    assert_gone(&fresh);

    bench.spec.execution_id = Uuid::now_v7();
    bench.spec.native_conversation_id = Some(fresh.native_conversation_id);
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    let mut input = bench.input("Replacement prompt");
    input.settings = Some(SettingsChange {
        instructions: Some(preset("Fixture instructions")),
        ..Default::default()
    });
    let outcome = bench.transmit(&input).await;
    assert!(
        matches!(outcome, TransmitOutcome::Accepted(_)),
        "{outcome:?}"
    );
    assert_eq!(bench.until_finished().await.0, RunEnd::Completed);
    bench.close().await;
    assert_policy(&log, 3);
    for (path, contents) in files {
        assert_eq!(fs::read_to_string(path).unwrap(), contents);
    }
    local.assert_no_key_opens();
}

#[tokio::test]
async fn g2_376_fresh_and_resume_reject_unverified_background_state() {
    for fault in ["missing", "true", r#""false""#] {
        let (mut bench, local, log) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let fresh = bench.start_ok().await;
        bench.close().await;
        for resume in [false, true] {
            bench.spec.execution_id = Uuid::now_v7();
            bench.spec.native_conversation_id =
                resume.then(|| fresh.native_conversation_id.clone());
            configure(&mut bench, &local, local.pins[TARGET].clone());
            state_fault(&bench, fault);
            let result = bench.start().await;
            bench.close().await;
            assert!(result.is_err(), "{fault}, resume={resume}: {result:?}");
        }
        let rows = observations(&log);
        let children: Vec<_> = rows.iter().filter(|row| row["op"] == "exec").collect();
        assert_eq!(children.len(), 3);
        assert_eq!(children[2]["resume"], true);
    }
}

#[tokio::test]
async fn g2_376_fallback_requires_verified_background_state() {
    for (fallback, accepts_followup) in [("effective", true), ("missing", false), ("true", false)] {
        let (mut bench, local, log) = fixture();
        configure(&mut bench, &local, local.pins[TARGET].clone());
        bench.start_ok().await;
        bench.turn("Before restart").await;
        state_fault(&bench, &format!("true\n{fallback}"));
        let mut input = bench.input("Rejected replacement prompt");
        input.settings = Some(SettingsChange {
            instructions: Some(preset("Fixture instructions")),
            ..Default::default()
        });
        let result = bench.transmit(&input).await;
        let followup = bench.input("Fallback prompt");
        let followup_result = if matches!(result, TransmitOutcome::Rejected(_)) {
            let outcome = bench.transmit(&followup).await;
            if matches!(outcome, TransmitOutcome::Accepted(_)) {
                assert_eq!(bench.until_finished().await.0, RunEnd::Completed);
            }
            Some(outcome)
        } else {
            None
        };
        bench.close().await;
        assert!(matches!(result, TransmitOutcome::Rejected(_)), "{result:?}");
        assert_eq!(
            matches!(followup_result, Some(TransmitOutcome::Accepted(_))),
            accepts_followup,
            "{followup_result:?}"
        );
        let frames = bench.log_frames();
        assert!(prompt_position(&frames, &input.text).is_none());
        assert_eq!(
            prompt_position(&frames, &followup.text).is_some(),
            accepts_followup
        );
        assert_policy(&log, 3);
    }
}

#[tokio::test]
async fn g2_376_manual_compaction_uses_the_authorized_path() {
    let (mut bench, local, _) = prepare_fixture(Bench::fixture("compaction"), "pi");
    configure(&mut bench, &local, local.pins[TARGET].clone());
    bench.start_ok().await;
    assert_eq!(
        bench.adapter.compact(Uuid::now_v7()).await,
        CompactOutcome::Accepted
    );
    loop {
        if let AdapterEvent::Compacted { ok } = bench.event().await {
            assert!(ok);
            break;
        }
    }
    bench.close().await;
    let frames = bench.log_frames();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "compact")
            .count(),
        1
    );
    assert!(
        !frames
            .iter()
            .any(|frame| frame["type"] == "set_auto_compaction")
    );
}
