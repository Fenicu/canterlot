use super::*;

fn compact_frames(bench: &Bench) -> Vec<Value> {
    bench
        .requests()
        .into_iter()
        .filter(|frame| frame["type"] == "compact")
        .collect()
}

#[tokio::test]
async fn native_compact_correlates_single_frame_and_terminal_or_reply_loss() {
    for lose_reply in [false, true] {
        let flags: &[&str] = if lose_reply {
            &["--compact-exit-after-start"]
        } else {
            &[]
        };
        let (mut bench, local, _) =
            prepare_fixture(Bench::new(&evidence_path("compaction"), flags), "pi");
        configure(&mut bench, &local, local.pins[TARGET].clone());
        let started = bench.start_ok().await;
        let command = Uuid::nil();
        assert_eq!(
            bench.adapter.compact(command).await,
            CompactOutcome::Accepted
        );

        let mut events = Vec::new();
        loop {
            let event = bench.event().await;
            let terminal = matches!(
                event,
                AdapterEvent::Compacted { .. } | AdapterEvent::ProcessExited { .. }
            );
            events.push(event);
            if terminal {
                break;
            }
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AdapterEvent::CompactionStarted { manual: true })),
            "{events:?}"
        );
        if lose_reply {
            assert!(
                matches!(events.last(), Some(AdapterEvent::ProcessExited { .. })),
                "{events:?}"
            );
            assert!(
                !events.iter().any(|event| matches!(
                    event,
                    AdapterEvent::CompactionFinished { .. } | AdapterEvent::Compacted { .. }
                )),
                "{events:?}"
            );
        } else {
            assert!(
                matches!(events.last(), Some(AdapterEvent::Compacted { ok: true })),
                "{events:?}"
            );
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    AdapterEvent::CompactionFinished {
                        manual: true,
                        ok: true,
                        ..
                    }
                )),
                "{events:?}"
            );
        }

        bench.close().await;
        assert_gone(&started);
        assert_eq!(bench.starts().len(), 1);
        assert_eq!(
            compact_frames(&bench),
            [json!({"id": format!("m_{command}_1"), "type": "compact"})],
            "lose_reply={lose_reply}"
        );
        local.assert_no_key_opens();
    }
}

#[tokio::test]
async fn native_compact_stale_source_refuses_before_writing_frame() {
    let (mut bench, local, _) = fixture();
    configure(&mut bench, &local, local.pins[TARGET].clone());
    let started = bench.start_ok().await;
    local.assert_catalog_available(TARGET);
    local.rotate_source(TARGET);
    assert_eq!(
        bench.adapter.compact(Uuid::nil()).await,
        CompactOutcome::Failed
    );
    bench.close().await;
    assert_gone(&started);
    assert!(compact_frames(&bench).is_empty());
    assert_eq!(bench.starts().len(), 1);
    local.assert_no_key_opens();
}
