use super::*;

fn observe(bench: &Bench) -> PathBuf {
    let dir = bench._root.path();
    let node = bench.cfg.node.as_ref().unwrap();
    let original = dir.join("node-replay");
    fs::rename(node, &original).unwrap();
    let observer = dir.join("observe-pi.py");
    fs::write(&observer, include_str!("observe.py")).unwrap();
    fs::write(
        node,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' '{}' \"$@\"\n",
            observer.display(),
            original.display()
        ),
    )
    .unwrap();
    fs::set_permissions(node, fs::Permissions::from_mode(0o700)).unwrap();
    dir.join("receivers.jsonl")
}

fn observations(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn seed_agent(agent: &Path, marker: &str) {
    fs::create_dir_all(agent).unwrap();
    fs::write(
        agent.join("auth.json"),
        json!({"opencode-go": {"type": "api_key", "key": marker}}).to_string(),
    )
    .unwrap();
    fs::write(
        agent.join("models.json"),
        json!({"marker": marker}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn ordinary_receiver_keeps_its_agent_across_prompt_and_resume() {
    let mut bench = Bench::fixture("turn");
    seed_agent(bench.cfg.agent_dir.as_deref().unwrap(), "ordinary-pi");
    let log = observe(&bench);
    let started = bench.start_ok().await;
    bench.turn("Say hi").await;
    bench.close().await;

    bench.resume(&started.native_conversation_id).await;
    bench.turn("Say hi").await;
    bench.close().await;

    let rows = observations(&log);
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row["login"], "ordinary-pi");
        assert_eq!(row["config"], "ordinary-pi");
        assert_eq!(row["paths"]["HOME"], "home");
        assert_eq!(row["agent"], "data/executions/one/pi-agent");
    }
    assert_eq!(rows[0]["resume"], false);
    assert_eq!(rows[1]["resume"], true);
    let frames = bench.log_frames();
    let starts = start_positions(&frames);
    assert_eq!(starts.len(), 2);
    for slice in [&frames[starts[0]..starts[1]], &frames[starts[1]..]] {
        assert!(prompt_position(slice, "Say hi").is_some());
    }
}

#[cfg(feature = "test-seams")]
mod prepared;
