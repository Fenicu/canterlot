use std::{
    fs,
    path::{Path, PathBuf},
};

use super::*;

fn observe(bench: &Bench) -> PathBuf {
    let dir = bench.fake.dir.path();
    let replay = dir.join("opencode-replay");
    fs::rename(&bench.fake.exe, &replay).unwrap();
    let observer = dir.join("observe-opencode.py");
    fs::write(&observer, include_str!("observe.py")).unwrap();
    fs::write(
        &bench.fake.exe,
        format!(
            "#!/bin/sh\nexec /usr/bin/python3 '{}' '{}' \"$@\"\n",
            observer.display(),
            replay.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&bench.fake.exe, fs::Permissions::from_mode(0o700)).unwrap();
    dir.join("receivers.jsonl")
}

fn observations(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn ordinary_and_managed_receivers_keep_their_own_execution_layouts() {
    let script = with_go_session_reply(resumable(two_turns()).0, PermissionMode::Bypass);
    let mut managed = use_go_profile(Bench::new(script), "bypass");
    let mut ordinary = Bench::new(ready());

    for (bench, managed) in [(&mut ordinary, false), (&mut managed, true)] {
        let log = observe(bench);
        bench.start_ok().await;
        let input = bench.input("receiver control");
        bench.accepted(&input).await;
        bench.until_finished(input.command_id).await;
        assert_eq!(
            find(&bench.fake.requests(), "POST", "/prompt").unwrap()["body"]["text"],
            input.text
        );
        bench.close(CloseMode::Graceful).await;
        let rows = observations(&log);
        let serves: Vec<_> = rows.iter().filter(|row| row["op"] == "serve").collect();
        assert_eq!(serves.len(), 1);
        assert_eq!(
            serves[0]["paths"]["XDG_DATA_HOME"],
            if managed {
                "go-profile/data"
            } else {
                "data/opencode/data"
            }
        );
        assert_eq!(serves[0]["managed_projection"], managed);
    }
}

#[cfg(feature = "test-seams")]
mod prepared {
    include!("native_receiver/prepared/mod.rs");
    mod compaction_config;
    mod continuation;
}
