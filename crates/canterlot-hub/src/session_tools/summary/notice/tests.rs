use super::super::*;

fn answer(text: &str) -> Answer {
    Answer {
        block_id: Uuid::from_u128(1),
        head: text.chars().take(ANSWER_LIMIT).collect(),
        total_bytes: text.len(),
        tail: text[text.ceil_char_boundary(text.len().saturating_sub(2048))..].to_owned(),
    }
}

fn report(text: &str) -> SessionSummary {
    SessionSummary {
        id: Uuid::nil(),
        title: "Parser".into(),
        harness: "synthetic".into(),
        model: "example".into(),
        state: "idle".into(),
        turns: Some(1),
        unfinished: vec![],
        last_unfinished: None,
        last_unfinished_git: false,
        duration_ms: Some(1234),
        working_ms: Some(1234),
        tokens: Some((13, 30)),
        tokens_partial: false,
        git: None,
        tests: vec![],
        worktree: Some(("/srv/worktrees/task".into(), "example".into())),
        alarms: None,
        nudges: None,
        nudge_exhausted: false,
        nudge_signals: None,
        detail: Detail::None,
        answer: Some(answer(text)),
        previous_answer: None,
    }
}

#[test]
fn brief_reports_are_verbatim_and_idle_is_not_a_verdict() {
    for result in [
        "Fixed parser.\nSTATUS: DONE",
        "Missing approval.\nSTATUS: BLOCKED",
        "WAITING FOR FAST JOB example",
        "Still investigating. Should I continue?",
    ] {
        let summary = report(result);
        let notice = summary.notice(TEXT_LIMIT, None);
        assert!(notice.starts_with(&format!(
            "[canterlot] Session \"Parser\" (id {}, synthetic, model example) is now idle.\n",
            summary.id
        )));
        assert!(
            notice.contains(result) && notice.contains("Next:"),
            "{notice}"
        );
        assert!(!notice.contains("truncated") && !notice.contains("/srv/"));
        assert!(!notice.contains("success") && !notice.contains("tokens"));
        assert!(notice.len() < render(&summary).len());
    }
}

#[test]
fn long_lists_and_build_output_do_not_bury_the_blocker() {
    let body = format!(
        "Parser changed.\n{}\nBlocked on schema approval.\n{}\nSTATUS: BLOCKED",
        "- src/changed.rs\n".repeat(150),
        "   Compiling library v1.0.0\n".repeat(100)
    );
    let mut summary = report(&body);
    summary.git = Some(Git {
        head_before: "abcdef0".into(),
        head_after: "abcdef1".into(),
        dirty: true,
        truncated: true,
        commits: vec![
            Commit {
                sha: "abcdef1".into(),
                subject: "Commit subject".into()
            };
            200
        ],
        files: vec![
            File {
                path: "generated/file.rs".into(),
                status: "M".into()
            };
            500
        ],
    });
    let full = render(&summary);
    let notice = summary.notice(TEXT_LIMIT, None);
    assert!(
        notice.len() * 4 < full.len(),
        "{} vs {}",
        notice.len(),
        full.len()
    );
    for part in [
        "HEAD abcdef1",
        "commits: 200",
        "files: 500",
        "dirty",
        "partial",
        "Parser changed.",
        "Blocked on schema approval.",
        "STATUS: BLOCKED",
        "truncated",
        "next_offset",
    ] {
        assert!(notice.contains(part), "{part}: {notice}");
    }
    assert!(!notice.contains("generated/file.rs") && !notice.contains("Commit subject"));
    assert!(notice.matches("Compiling").count() <= 2);
    assert!(notice.matches("src/changed.rs").count() <= 2);
    assert_eq!(render(&summary), full);
    assert_eq!(summary.hub_event().answer.as_deref(), Some(body.as_str()));
}

#[test]
fn byte_budgets_reserve_the_pointer_and_real_end_even_in_a_batch() {
    let mut summary = report(&format!(
        "Start\n{}\nWAITING FOR FAST JOB example",
        "界𐍈".repeat(9000)
    ));
    summary.title = "名".repeat(200);
    summary.model = "界".repeat(200);
    for budget in [720, 768, 1024, 2047, 2048, TEXT_LIMIT] {
        let text = summary.notice(budget, None);
        assert!(text.len() <= budget.min(2048));
        for part in [
            "Start",
            "WAITING FOR FAST JOB example",
            "truncated",
            "next_offset",
            "Next:",
        ] {
            assert!(text.contains(part), "{budget}: {text}");
        }
        assert!(text.contains(&format!(
            "session_inspect(session_id={}, block_id={}, offset=0)",
            summary.id,
            Uuid::from_u128(1)
        )));
    }
}

#[test]
fn tight_stopped_batch_keeps_the_outcome_and_retrieval_instruction() {
    let mut summary = report(&format!("Start\n{}\nNeed input?", "中".repeat(10_000)));
    summary.state = "stopped".into();
    summary.title = "я".repeat(200);
    summary.harness = "x".repeat(200);
    summary.model = "界".repeat(200);
    summary.detail = Detail::Stopped {
        outcome: "stopped: ".to_owned() + &"я".repeat(160),
    };
    summary.last_unfinished = Some(Unfinished::Interrupted);
    summary.nudges = Some(3);
    summary.nudge_exhausted = true;
    let text = summary.notice(720, None);
    assert!(text.len() <= 720);
    for fact in [
        "is now stopped",
        "Outcome: stopped",
        "interrupted",
        "exhausted",
        "Need input?",
        "offset=0",
        "next_offset",
        "Next:",
    ] {
        assert!(text.contains(fact), "{fact}: {text}");
    }
}

#[test]
fn interrupted_and_failed_turns_do_not_turn_old_prose_into_a_result() {
    let mut summary = report("All green.\nSTATUS: DONE");
    summary.unfinished.push((Unfinished::Interrupted, 5000));
    summary.last_unfinished = Some(Unfinished::Interrupted);
    for (state, detail, reason) in [
        (
            "failed",
            Detail::Failed {
                reason: "cli_crashed".into(),
            },
            "cli_crashed",
        ),
        (
            "stopped",
            Detail::Stopped {
                outcome: MACHINE_SHUTDOWN.into(),
            },
            "machine_shutdown",
        ),
        (
            "failed",
            Detail::Failed {
                reason: OWNER_LOST.into(),
            },
            "stay subscribed",
        ),
    ] {
        summary.state = state.into();
        summary.detail = detail;
        let text = summary.notice(TEXT_LIMIT, None);
        for part in [
            state,
            reason,
            "interrupted",
            "Last message",
            "STATUS: DONE",
            "Next:",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("Final answer"));
    }
}

#[test]
fn request_preview_does_not_claim_to_be_a_retrievable_answer() {
    let mut summary = report("Previous text");
    summary.state = "waiting_for_user".into();
    summary.detail = Detail::Waiting {
        question: Some("я".repeat(120)),
    };
    summary.answer = None;
    let text = summary.notice(TEXT_LIMIT, None);
    assert!(text.contains(&"я".repeat(120)) && text.contains("truncated"));
    assert!(text.contains("owner") && text.contains("app") && text.contains("do not answer"));
    assert!(!text.contains("block_id"));
}

#[test]
fn a_short_nudge_marker_keeps_the_earlier_report_addressable() {
    let mut summary = report("STATUS: BLOCKED");
    summary.nudges = Some(2);
    summary.nudge_exhausted = true;
    let mut previous = answer(&format!("Missing input.\n{}", "x".repeat(5000)));
    previous.block_id = Uuid::from_u128(2);
    summary.previous_answer = Some(previous);
    let text = summary.notice(TEXT_LIMIT, None);
    assert!(text.contains("exhausted") && text.contains("STATUS: BLOCKED"));
    assert!(
        text.contains("Missing input.")
            && text.contains(&format!("block_id={}", Uuid::from_u128(2)))
    );
    assert!(text.len() <= 2048);
}
