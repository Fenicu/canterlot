//! Проба `--version` на двойниках: кэш, повтор по таймауту и уборка процесса.

use canterlot_worker::adapter::{
    claude_code::version as claude_version,
    cli_version::{CliVersion, VersionError},
    codex::version as codex_version,
    opencode::version,
};
use std::time::Duration;

use crate::fake_exec;

fn count(path: &std::path::Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.lines().count() as u32)
        .unwrap_or(0)
}

fn process_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        !matches!(
            stat[stat.rfind(')').unwrap() + 1..]
                .trim_start()
                .chars()
                .next(),
            Some('Z' | 'X')
        )
    })
}

#[tokio::test]
async fn a_slow_first_probe_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("opencode");
    let runs = dir.path().join("runs");
    let marker = dir.path().join("slow-once");
    std::fs::write(&marker, "1").unwrap();
    fake_exec::write_executable(
        &exe,
        format!(
            "#!/bin/sh\necho run >> '{}'\nif [ -e '{}' ]; then rm '{}'; sleep 0.4; fi\necho 'opencode v2.1.4'\n",
            runs.display(),
            marker.display(),
            marker.display()
        ),
        0o700,
    );
    let started = std::time::Instant::now();
    let result = version::check_with_deadline(&exe, &[], Duration::from_millis(100)).await;
    assert_eq!(result, Ok(CliVersion::Verified("2.1.4".into())));
    assert!(
        started.elapsed() >= Duration::from_millis(90),
        "the first probe was expected to hit its deadline"
    );
    // Под нагрузкой и повтор может не уложиться в 100 мс: важно, что первый не был последним.
    assert!(
        count(&runs) >= 2,
        "the first probe timed out and was retried"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_hung_probe_times_out_after_bounded_retries_and_is_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("opencode");
    let pids = dir.path().join("pids");
    fake_exec::write_executable(
        &exe,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo $$ >> '{}'; exec sleep 300; fi\n",
            pids.display()
        ),
        0o700,
    );
    let started = std::time::Instant::now();
    let result = version::check_with_deadline(&exe, &[], Duration::from_millis(100)).await;
    assert_eq!(result, Err(VersionError::Timeout));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the retries are bounded: {:?}",
        started.elapsed()
    );
    let pids: Vec<u32> = std::fs::read_to_string(&pids)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 3, "three attempts in total");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while pids.iter().any(|pid| process_alive(*pid)) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !pids.iter().any(|pid| process_alive(*pid)),
        "a timed-out probe was left behind: {pids:?}"
    );
}

#[tokio::test]
async fn a_failing_probe_is_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("opencode");
    let runs = dir.path().join("runs");
    fake_exec::write_executable(
        &exe,
        format!("#!/bin/sh\necho run >> '{}'\nexit 1\n", runs.display()),
        0o700,
    );
    let started = std::time::Instant::now();
    let result = version::check_with_deadline(&exe, &[], Duration::from_millis(100)).await;
    assert_eq!(result, Err(VersionError::Failed));
    assert_eq!(count(&runs), 1);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn an_unchanged_binary_is_not_probed_again() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("opencode");
    let runs = dir.path().join("runs");
    let script = format!(
        "#!/bin/sh\necho run >> '{}'\necho 'opencode v2.1.4'\n",
        runs.display()
    );
    fake_exec::write_executable(&exe, &script, 0o700);
    let cache = dir.path().join(".cli-versions.json");
    let first =
        version::check_with_cache(&exe, &[], Duration::from_millis(200), Some(cache.as_path()))
            .await;
    assert_eq!(first, Ok(CliVersion::Verified("2.1.4".into())));
    assert!(cache.exists(), "the shared cache file is written");
    assert_eq!(count(&runs), 1);
    // Второй старт того же неизменённого бинарника пробу не запускает.
    let second =
        version::check_with_cache(&exe, &[], Duration::from_millis(200), Some(cache.as_path()))
            .await;
    assert_eq!(second, first);
    assert_eq!(count(&runs), 1);
    // Бинарник изменился (новый inode и mtime) — проба идёт заново.
    fake_exec::write_executable(&exe, format!("{script}\n# changed\n"), 0o700);
    let third =
        version::check_with_cache(&exe, &[], Duration::from_millis(200), Some(cache.as_path()))
            .await;
    assert_eq!(third, first);
    assert_eq!(count(&runs), 2);
}

#[derive(Clone, Copy)]
enum Harness {
    Codex,
    OpenCode,
    Claude,
}

struct SeededPair {
    // Живёт до конца теста: внутри лежат двойник и файл кэша.
    _dir: tempfile::TempDir,
    runs: std::path::PathBuf,
    exe: std::path::PathBuf,
    cache: std::path::PathBuf,
}

async fn check_harness(
    harness: Harness,
    exe: &std::path::Path,
    cache: &std::path::Path,
) -> Result<CliVersion, VersionError> {
    match harness {
        Harness::Codex => {
            codex_version::check_with_cache(exe, Duration::from_secs(1), Some(cache)).await
        }
        Harness::OpenCode => {
            version::check_with_cache(exe, &[], Duration::from_secs(1), Some(cache)).await
        }
        Harness::Claude => {
            claude_version::check_with_cache(exe, Duration::from_secs(1), Some(cache)).await
        }
    }
}

/// Первая проба заполняет файловый кэш; затем его запись подменяется на ту,
/// которую оставил бы прежний воркер (другая подпись при той же метке),
/// а бинарник продолжается жёсткой ссылкой под другим именем: личность
/// файла та же, а память этого процесса запись не видела.
async fn seeded_pair(harness: Harness, output: &str, seeded: serde_json::Value) -> SeededPair {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let first = dir.path().join("cli-first");
    let script = format!(
        "#!/bin/sh\necho run >> '{}'\necho '{}'\n",
        runs.display(),
        output
    );
    fake_exec::write_executable(&first, &script, 0o700);
    let cache = dir.path().join(".cli-versions.json");
    check_harness(harness, &first, &cache)
        .await
        .expect("the populating probe succeeds");
    assert_eq!(count(&runs), 1);
    let text = std::fs::read_to_string(&cache).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let entries = value.as_object_mut().unwrap();
    let key = entries.keys().next().unwrap().clone();
    let mut entry = entries.remove(&key).unwrap();
    entry["version"] = seeded;
    let exe = dir.path().join("cli-second");
    std::fs::hard_link(&first, &exe).unwrap();
    let canonical = std::fs::canonicalize(&exe).unwrap();
    entries.insert(canonical.to_string_lossy().into_owned(), entry);
    std::fs::write(&cache, serde_json::to_string(&value).unwrap()).unwrap();
    SeededPair {
        _dir: dir,
        runs,
        exe,
        cache,
    }
}

#[tokio::test]
async fn a_stale_untested_cache_entry_is_promoted_when_the_version_is_now_verified() {
    let pair = seeded_pair(
        Harness::Codex,
        "codex-cli 0.177.3",
        serde_json::json!({ "UntestedNewer": "0.177.3" }),
    )
    .await;
    let result =
        codex_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(result, Ok(CliVersion::Verified("0.177.3".into())));
    assert_eq!(count(&pair.runs), 1, "a cache hit must not spawn the CLI");
}

#[tokio::test]
async fn a_cached_version_now_below_the_minimum_is_rejected_without_a_probe() {
    let pair = seeded_pair(
        Harness::Codex,
        "codex-cli 0.177.3",
        serde_json::json!({ "Verified": "0.163.0" }),
    )
    .await;
    let result =
        codex_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(result, Err(VersionError::BelowMinimum("0.163.0".into())));
    assert_eq!(count(&pair.runs), 1, "a cache hit must not spawn the CLI");
}

#[tokio::test]
async fn a_cached_prerelease_is_never_promoted_and_is_below_minimum_at_the_minimum() {
    let pair = seeded_pair(
        Harness::Codex,
        "codex-cli 0.177.3",
        serde_json::json!({ "Verified": "0.177.3-rc.1" }),
    )
    .await;
    let result =
        codex_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(result, Ok(CliVersion::UntestedNewer("0.177.3-rc.1".into())));
    assert_eq!(count(&pair.runs), 1);

    let pair = seeded_pair(
        Harness::Codex,
        "codex-cli 0.177.3",
        serde_json::json!({ "UntestedNewer": "0.164.0-rc.1" }),
    )
    .await;
    let result =
        codex_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(
        result,
        Err(VersionError::BelowMinimum("0.164.0-rc.1".into()))
    );
    assert_eq!(count(&pair.runs), 1);
}

#[tokio::test]
async fn a_stale_verified_opencode_entry_is_demoted_when_not_verified_now() {
    let pair = seeded_pair(
        Harness::OpenCode,
        "opencode v2.4.6",
        serde_json::json!({ "Verified": "2.9.9" }),
    )
    .await;
    let result =
        version::check_with_cache(&pair.exe, &[], Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(result, Ok(CliVersion::UntestedNewer("2.9.9".into())));
    assert_eq!(count(&pair.runs), 1, "a cache hit must not spawn the CLI");
}

#[tokio::test]
async fn a_stale_untested_claude_entry_is_promoted_when_now_verified() {
    let pair = seeded_pair(
        Harness::Claude,
        "2.1.332 (Claude Code)",
        serde_json::json!({ "UntestedNewer": "2.1.332" }),
    )
    .await;
    let result =
        claude_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache))
            .await;
    assert_eq!(result, Ok(CliVersion::Verified("2.1.332".into())));
    assert_eq!(count(&pair.runs), 1, "a cache hit must not spawn the CLI");
}

#[tokio::test]
async fn an_unchanged_claude_cache_entry_still_avoids_the_probe() {
    let pair = seeded_pair(
        Harness::Claude,
        "2.1.332 (Claude Code)",
        serde_json::json!({ "Verified": "2.1.332" }),
    )
    .await;
    let result =
        claude_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache))
            .await;
    assert_eq!(result, Ok(CliVersion::Verified("2.1.332".into())));
    assert_eq!(count(&pair.runs), 1, "a cache hit must not spawn the CLI");
}

#[tokio::test]
async fn a_malformed_cached_label_is_invalidated_and_reprobed() {
    let pair = seeded_pair(
        Harness::Codex,
        "codex-cli 0.177.3",
        serde_json::json!({ "Verified": "not-a-version" }),
    )
    .await;
    let result =
        codex_version::check_with_cache(&pair.exe, Duration::from_secs(1), Some(&pair.cache)).await;
    assert_eq!(result, Ok(CliVersion::Verified("0.177.3".into())));
    assert_eq!(
        count(&pair.runs),
        2,
        "the malformed entry forces a fresh probe"
    );
}
