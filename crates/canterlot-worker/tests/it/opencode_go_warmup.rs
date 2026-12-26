//! Проверки привязки реестра Go к OpenCode, прогрева и времени жизни.

use canterlot_worker::{
    adapter::opencode::{
        go_warmup::{
            GoOpenCodeError, GoOpenCodeLease, GoOpenCodeLifecycle, OpenCodeIdentity,
            ReadyAdmission, ReadyMarker, WarmupExecutor, WarmupGuard, WarmupOutcome, WarmupRequest,
        },
        process::DataLayout,
    },
    containment::{Member, signal_member, start_ticks},
    go_profiles::{GoProfileError, GoProfiles, GuardHarness, GuardRole, GuardSpec, PublicProfile},
};
use rustix::fs::{FlockOperation, flock};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write as _},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;

struct RegistryFixture {
    root: TempDir,
    data_dir: PathBuf,
    profiles: GoProfiles,
    profile: PublicProfile,
    executable: PathBuf,
}

const LIFECYCLE_DIR: &str = ".opencode-lifecycle";
const MARKER_FILE: &str = "marker.json";
const GATE_LOCK: &str = "gate.lock";
const WARMUP_LOCK: &str = "warmup.lock";
const LIFETIME_LOCK: &str = "lifetime.lock";
const DRAIN_LOCK: &str = "drain.lock";
const CHILD_DEADLINE: Duration = Duration::from_secs(10);

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set fixture permissions");
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for &byte in digest.iter() {
        text.push(HEX[(byte >> 4) as usize] as char);
        text.push(HEX[(byte & 0x0f) as usize] as char);
    }
    text
}

fn replace_file(path: &Path, contents: &[u8], mode: u32) {
    let temp = path.with_extension("replacement");
    fs::write(&temp, contents).expect("write fixture replacement");
    set_mode(&temp, mode);
    fs::rename(&temp, path).expect("replace fixture file");
}

fn create_private_parents(path: &Path) {
    let mut missing = Vec::new();
    let mut current = path.parent();
    while let Some(dir) = current {
        if dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        current = dir.parent();
    }
    for dir in missing.into_iter().rev() {
        fs::create_dir(&dir).expect("create private fixture directory");
        set_mode(&dir, 0o700);
    }
}

fn production_database(profile_root: &Path) -> PathBuf {
    DataLayout::for_profile(profile_root.to_path_buf())
        .data_home()
        .join("opencode")
        .join("opencode.db")
}

fn expect_profile_ok<T>(result: Result<T, GoProfileError>, context: &'static str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {}", error.code()),
    }
}

fn expect_profile_error<T>(result: Result<T, GoProfileError>, expected: &'static str) {
    match result {
        Ok(_) => panic!("expected profile error {expected}, got success"),
        Err(error) => assert_eq!(error.code(), expected),
    }
}

fn expect_lifecycle_ok<T>(result: Result<T, GoOpenCodeError>, context: &'static str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {}", error.code()),
    }
}

fn expect_lifecycle_error<T>(result: Result<T, GoOpenCodeError>, expected: &'static str) {
    match result {
        Ok(_) => panic!("expected lifecycle error {expected}, got success"),
        Err(error) => assert_eq!(error.code(), expected),
    }
}

fn registry_fixture(account: &str, harnesses: &[&str]) -> RegistryFixture {
    let root = tempfile::tempdir().expect("create fixture root");
    set_mode(root.path(), 0o700);
    let base = root.path().to_path_buf();
    let data_dir = base.join("store");
    let bin_dir = base.join("bin");
    for dir in [&data_dir, &bin_dir] {
        fs::create_dir_all(dir).expect("create fixture directory");
        set_mode(dir, 0o700);
    }
    let executable = bin_dir.join("opencode");
    fs::write(&executable, b"#!/bin/sh\nexit 0\n").expect("write fixture executable");
    set_mode(&executable, 0o700);
    let profiles = GoProfiles::new(data_dir.clone());
    let harnesses: Vec<String> = harnesses.iter().map(|name| (*name).to_owned()).collect();
    let key = format!("synthetic-go-key-{account}");
    let profile = expect_profile_ok(
        profiles.create(account, &harnesses, true, true, key.as_bytes()),
        "create fixture profile",
    );
    RegistryFixture {
        root,
        data_dir,
        profiles,
        profile,
        executable,
    }
}

fn lifecycle_fixture() -> (
    RegistryFixture,
    GoOpenCodeLease,
    OpenCodeIdentity,
    GoOpenCodeLifecycle,
) {
    let fixture = registry_fixture("alpha", &["opencode", "pi"]);
    assert!(fixture.root.path().is_dir());
    let lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &fixture.profile.account,
            &fixture.profile.profile_id,
            &fixture.profile.binding_revision,
        ),
        "bind opencode profile",
    );
    let database = production_database(lease.profile_root());
    let identity = OpenCodeIdentity::new(fixture.executable.clone(), "2.4.6", database);
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(lease.profile_root().to_path_buf()),
        "lifecycle",
    );
    (fixture, lease, identity, lifecycle)
}

struct FakeWarmup {
    outcome: WarmupOutcome,
    replace_executable: Option<Vec<u8>>,
    replace_database_inode: bool,
    mutate_key: Option<PathBuf>,
    calls: AtomicUsize,
    requests: Mutex<Vec<WarmupRequest>>,
}

impl FakeWarmup {
    fn clean() -> Self {
        Self {
            outcome: WarmupOutcome::Clean,
            replace_executable: None,
            replace_database_inode: false,
            mutate_key: None,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn with_outcome(outcome: WarmupOutcome) -> Self {
        Self {
            outcome,
            ..Self::clean()
        }
    }

    fn replacing_executable(mut self, contents: &[u8]) -> Self {
        self.replace_executable = Some(contents.to_vec());
        self
    }

    fn replacing_database_inode(mut self) -> Self {
        self.replace_database_inode = true;
        self
    }

    fn mutating_key(mut self, path: PathBuf) -> Self {
        self.mutate_key = Some(path);
        self
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<WarmupRequest> {
        self.requests.lock().expect("request log").clone()
    }
}

impl WarmupExecutor for FakeWarmup {
    fn warmup(&self, request: &WarmupRequest) -> WarmupOutcome {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.requests
            .lock()
            .expect("request log")
            .push(request.clone());
        create_private_parents(request.database());
        let database_contents = format!("fake-warmup-database-{call}");
        fs::write(request.database(), database_contents.as_bytes()).expect("write fake database");
        set_mode(request.database(), 0o600);
        if self.replace_database_inode {
            let replacement = request.database().with_extension("during-warmup");
            fs::write(&replacement, b"replaced-database-inode")
                .expect("write replacement database");
            set_mode(&replacement, 0o600);
            fs::rename(&replacement, request.database()).expect("replace database inode");
        }
        if let Some(key_path) = &self.mutate_key {
            let mut bytes = fs::read(key_path).expect("read acquired key source");
            let first = bytes[0];
            bytes[0] = if first == b's' { b't' } else { b's' };
            set_mode(key_path, 0o600);
            fs::write(key_path, &bytes).expect("mutate acquired key source");
            set_mode(key_path, 0o600);
        }
        if let Some(contents) = &self.replace_executable {
            replace_file(request.executable(), contents, 0o700);
        }
        self.outcome
    }
}

fn marker_of(admission: &ReadyAdmission) -> ReadyMarker {
    admission.marker().clone()
}

fn bind_fixture(fixture: &RegistryFixture) -> GoOpenCodeLease {
    expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &fixture.profile.account,
            &fixture.profile.profile_id,
            &fixture.profile.binding_revision,
        ),
        "bind fixture profile",
    )
}

struct ChildHolder {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    lines: mpsc::Receiver<String>,
    reader: Option<std::thread::JoinHandle<()>>,
    exited: bool,
}

impl ChildHolder {
    fn spawn(
        fixture: &RegistryFixture,
        profile: &PublicProfile,
        executable: &Path,
        version: &str,
        database: &Path,
    ) -> Self {
        let mut child = Command::new(std::env::current_exe().expect("current test executable"))
            .args([
                "--exact",
                "opencode_go_warmup::warmup_child_holder_helper",
                "--nocapture",
            ])
            .env("CANTERLOT_GO_WARMUP_CHILD", "holder")
            .env("CANTERLOT_GO_WARMUP_DATA_DIR", fixture.data_dir.as_os_str())
            .env("CANTERLOT_GO_WARMUP_ACCOUNT", profile.account.as_str())
            .env(
                "CANTERLOT_GO_WARMUP_PROFILE_ID",
                profile.profile_id.as_str(),
            )
            .env(
                "CANTERLOT_GO_WARMUP_REVISION",
                profile.binding_revision.as_str(),
            )
            .env("CANTERLOT_GO_WARMUP_EXECUTABLE", executable.as_os_str())
            .env("CANTERLOT_GO_WARMUP_VERSION", version)
            .env("CANTERLOT_GO_WARMUP_DATABASE", database.as_os_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child holder");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("child stdout");
        let (lines_tx, lines) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            reader: Some(reader),
            exited: false,
        }
    }

    fn wait_for(&self, expected: &str) {
        loop {
            match self.lines.recv_timeout(CHILD_DEADLINE) {
                Ok(line) if line.trim() == expected => return,
                Ok(_) => continue,
                Err(error) => panic!("child did not report {expected}: {error:?}"),
            }
        }
    }

    fn wait_for_exit(&self) {
        loop {
            match self.lines.recv_timeout(CHILD_DEADLINE) {
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("child did not exit within bounded wait")
                }
            }
        }
    }

    fn release(mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"release\n");
            let _ = stdin.flush();
        }
        self.wait_for("DONE");
        self.wait_for_exit();
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join child reader");
        }
        let status = self.child.wait().expect("wait child holder");
        self.exited = true;
        assert!(status.success(), "child holder failed: {status}");
    }
}

impl Drop for ChildHolder {
    fn drop(&mut self) {
        if !self.exited && !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.exited = true;
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn lock_is_exclusively_held(file: &fs::File) -> bool {
    match flock(file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {
            let _ = flock(file, FlockOperation::Unlock);
            false
        }
        Err(rustix::io::Errno::WOULDBLOCK) => true,
        Err(error) => panic!("lock probe failed: {error:?}"),
    }
}

fn directory_has_shared_lease(profile_root: &Path) -> bool {
    let file = fs::File::open(profile_root).expect("open profile directory probe");
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => {
            let _ = flock(&file, FlockOperation::Unlock);
            false
        }
        Err(rustix::io::Errno::WOULDBLOCK) => true,
        Err(error) => panic!("directory lease probe failed: {error:?}"),
    }
}

fn wait_for_condition(mut condition: impl FnMut() -> bool, context: &'static str) {
    for _ in 0..100_000 {
        if condition() {
            return;
        }
        std::thread::yield_now();
    }
    panic!("{context}");
}

#[test]
fn verified_registry_lease_binds_opencode_profile_by_exact_identity_and_revision() {
    let fixture = registry_fixture("alpha", &["opencode", "pi"]);
    let lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &fixture.profile.account,
            &fixture.profile.profile_id,
            &fixture.profile.binding_revision,
        ),
        "bind opencode profile",
    );
    assert_eq!(lease.account(), fixture.profile.account.as_str());
    assert_eq!(lease.profile_id(), fixture.profile.profile_id.as_str());
    assert_eq!(
        lease.binding_revision(),
        fixture.profile.binding_revision.as_str()
    );
    assert_eq!(lease.harnesses(), fixture.profile.harnesses.as_slice());
    assert!(lease.binding_revision().len() > 20);
    assert!(lease.key_file().exists());

    for wrong_profile in ["00000000-0000-4000-8000-000000000099", "opencode"] {
        expect_lifecycle_error(
            GoOpenCodeLease::from_registry(
                &fixture.profiles,
                &fixture.profile.account,
                wrong_profile,
                &fixture.profile.binding_revision,
            ),
            "go_profile_revision_stale",
        );
    }
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &fixture.profile.account,
            &fixture.profile.profile_id,
            "00000000-0000-4000-8000-000000000098",
        ),
        "go_profile_revision_stale",
    );
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            "missing",
            &fixture.profile.profile_id,
            &fixture.profile.binding_revision,
        ),
        "go_profile_not_found",
    );

    let pi_only = registry_fixture("beta", &["pi"]);
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &pi_only.profiles,
            &pi_only.profile.account,
            &pi_only.profile.profile_id,
            &pi_only.profile.binding_revision,
        ),
        "go_opencode_harness_disabled",
    );
}

#[test]
fn changed_or_missing_source_rejects_opencode_binding() {
    let changed = registry_fixture("alpha", &["opencode"]);
    let raw = expect_profile_ok(changed.profiles.acquire("alpha"), "acquire alpha");
    let source = raw.key_file().to_path_buf();
    drop(raw);
    let mut bytes = fs::read(&source).expect("read key source");
    let first = bytes[0];
    bytes[0] = if first == b's' { b't' } else { b's' };
    set_mode(&source, 0o600);
    fs::write(&source, &bytes).expect("tamper key source");
    set_mode(&source, 0o600);
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &changed.profiles,
            &changed.profile.account,
            &changed.profile.profile_id,
            &changed.profile.binding_revision,
        ),
        "go_profile_source_changed",
    );

    let missing = registry_fixture("beta", &["opencode"]);
    let raw = expect_profile_ok(missing.profiles.acquire("beta"), "acquire beta");
    let source = raw.key_file().to_path_buf();
    drop(raw);
    set_mode(source.parent().expect("source parent"), 0o700);
    fs::remove_file(&source).expect("remove key source");
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &missing.profiles,
            &missing.profile.account,
            &missing.profile.profile_id,
            &missing.profile.binding_revision,
        ),
        "go_profile_source_missing",
    );
}

#[test]
fn clean_warmup_publishes_identity_marker_and_invalidates_on_db_or_binary_change() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    assert_eq!(
        expect_lifecycle_ok(lifecycle.ready_marker(&lease, &identity), "initial marker"),
        None
    );
    let executor = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &executor),
        "first warmup",
    );
    let marker = marker_of(&admission);
    let initial_sha = sha256_hex(&fs::read(&fixture.executable).expect("read executable"));
    assert_eq!(marker.profile_id(), lease.profile_id());
    assert_eq!(marker.binding_revision(), lease.binding_revision());
    assert_eq!(marker.version(), "2.4.6");
    assert_eq!(marker.executable_sha256(), initial_sha);
    assert!(!marker.database_instance().is_empty());
    assert_eq!(executor.calls(), 1);
    let requests = executor.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].profile_id(), lease.profile_id());
    assert_eq!(requests[0].binding_revision(), lease.binding_revision());
    assert_eq!(requests[0].executable(), fixture.executable.as_path());
    assert_eq!(requests[0].executable_sha256(), initial_sha);
    assert_eq!(requests[0].version(), "2.4.6");
    assert_eq!(requests[0].database(), identity.database());
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "published marker",
        ),
        Some(marker.clone())
    );
    drop(admission);

    let ready_executor = FakeWarmup::clean();
    let ready = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &ready_executor),
        "ready admission",
    );
    assert_eq!(ready_executor.calls(), 0);
    assert_eq!(ready.marker(), &marker);
    drop(ready);

    replace_file(identity.database(), b"replacement-database-content", 0o600);
    assert_eq!(
        expect_lifecycle_ok(lifecycle.ready_marker(&lease, &identity), "stale db marker"),
        None
    );
    let db_executor = FakeWarmup::clean();
    let db_admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &db_executor),
        "warmup after db replacement",
    );
    assert_eq!(db_executor.calls(), 1);
    let db_marker = marker_of(&db_admission);
    assert_eq!(db_marker.binding_revision(), lease.binding_revision());
    assert_ne!(db_marker.database_instance(), marker.database_instance());
    drop(db_admission);

    replace_file(&fixture.executable, b"#!/bin/sh\nexit 1\n", 0o700);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "stale binary marker",
        ),
        None
    );
    let binary_executor = FakeWarmup::clean();
    let binary_admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &binary_executor),
        "warmup after binary replacement",
    );
    assert_eq!(binary_executor.calls(), 1);
    let binary_marker = marker_of(&binary_admission);
    let new_sha = sha256_hex(&fs::read(&fixture.executable).expect("read replaced executable"));
    assert_eq!(binary_marker.version(), "2.4.6");
    assert_eq!(binary_marker.executable_sha256(), new_sha);
    assert_ne!(
        binary_marker.executable_sha256(),
        marker.executable_sha256()
    );
    drop(binary_admission);
}

#[test]
fn failed_aborted_or_crashed_warmup_never_publishes_marker() {
    for (outcome, expected) in [
        (WarmupOutcome::Failed, "go_opencode_warmup_failed"),
        (WarmupOutcome::Aborted, "go_opencode_warmup_aborted"),
        (WarmupOutcome::Crashed, "go_opencode_warmup_crashed"),
    ] {
        let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
        let executor = FakeWarmup::with_outcome(outcome);
        expect_lifecycle_error(lifecycle.admit(&lease, &identity, &executor), expected);
        assert_eq!(executor.calls(), 1);
        assert_eq!(
            expect_lifecycle_ok(
                lifecycle.ready_marker(&lease, &identity),
                "marker after failed warmup",
            ),
            None
        );
        let retry = FakeWarmup::clean();
        let admission = expect_lifecycle_ok(
            lifecycle.admit(&lease, &identity, &retry),
            "clean retry after failed warmup",
        );
        assert_eq!(retry.calls(), 1);
        assert_eq!(
            admission.marker().binding_revision(),
            lease.binding_revision()
        );
    }
}

#[test]
fn warmup_revalidates_executable_identity_before_publishing_marker() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let initial_sha = sha256_hex(&fs::read(&fixture.executable).expect("read executable"));
    let replacement = b"#!/bin/sh\nexit 9\n";
    let executor = FakeWarmup::clean().replacing_executable(replacement);
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &executor),
        "go_opencode_warmup_identity_changed",
    );
    assert_eq!(executor.calls(), 1);
    assert_eq!(executor.requests()[0].executable_sha256(), initial_sha);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "marker after identity change",
        ),
        None
    );
    let new_sha = sha256_hex(replacement);
    assert_ne!(new_sha, initial_sha);
    let retry = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &retry),
        "admission after identity change",
    );
    assert_eq!(retry.calls(), 1);
    assert_eq!(admission.marker().executable_sha256(), new_sha);
    assert_eq!(admission.marker().version(), "2.4.6");
    assert_eq!(retry.requests()[0].executable_sha256(), new_sha);
}

#[test]
fn simultaneous_admission_runs_one_warmup_and_allows_parallel_ready_holders() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let lifecycle = Arc::new(lifecycle);
    let executor = Arc::new(FakeWarmup::clean());
    const THREADS: usize = 8;
    let barrier = Arc::new(Barrier::new(THREADS));
    let (results_tx, results_rx) = mpsc::channel();
    for _ in 0..THREADS {
        let barrier = barrier.clone();
        let lifecycle = lifecycle.clone();
        let lease = lease.clone();
        let identity = identity.clone();
        let executor = executor.clone();
        let results_tx = results_tx.clone();
        std::thread::spawn(move || {
            barrier.wait();
            let result = lifecycle.admit(&lease, &identity, executor.as_ref());
            let _ = results_tx.send(result);
        });
    }
    drop(results_tx);
    let mut admissions = Vec::new();
    for _ in 0..THREADS {
        match results_rx.recv_timeout(CHILD_DEADLINE) {
            Ok(Ok(admission)) => admissions.push(admission),
            Ok(Err(error)) => panic!("simultaneous admission failed: {}", error.code()),
            Err(error) => panic!("simultaneous admission timed out: {error:?}"),
        }
    }
    assert_eq!(admissions.len(), THREADS);
    assert_eq!(executor.calls(), 1);
    for admission in &admissions {
        assert_eq!(admission.marker().profile_id(), lease.profile_id());
        assert_eq!(
            admission.marker().binding_revision(),
            lease.binding_revision()
        );
    }
    let extra = FakeWarmup::clean();
    let parallel = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &extra),
        "parallel ready admission",
    );
    assert_eq!(extra.calls(), 0);
    assert_eq!(parallel.marker(), admissions[0].marker());
    drop(parallel);
    drop(admissions);
}

#[test]
fn drain_blocks_new_admission_and_waits_for_holders_without_registry_lock() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "first holder",
    );
    let second_executor = FakeWarmup::clean();
    let second = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &second_executor),
        "second holder",
    );
    assert_eq!(first_executor.calls(), 1);
    assert_eq!(second_executor.calls(), 0);
    let mut drain = expect_lifecycle_ok(lifecycle.begin_drain(&lease), "begin drain");
    let blocked = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &blocked),
        "go_opencode_draining",
    );
    assert_eq!(blocked.calls(), 0);
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("drain finished while ready holders were alive"),
        Err(error) => panic!("drain check failed: {}", error.code()),
    }
    let other = expect_profile_ok(
        fixture.profiles.create(
            "other",
            &["pi".to_owned()],
            true,
            true,
            b"synthetic-go-key-other",
        ),
        "create another profile during drain",
    );
    assert_eq!(other.account, "other");
    drop(first);
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("drain finished while one ready holder was alive"),
        Err(error) => panic!("drain check failed: {}", error.code()),
    }
    drop(second);
    expect_lifecycle_ok(drain.wait(), "wait for drain");
    let after_executor = FakeWarmup::clean();
    let after = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &after_executor),
        "admission after drain",
    );
    assert_eq!(after_executor.calls(), 0);
    assert_eq!(after.marker().binding_revision(), lease.binding_revision());
    drop(after);
}

#[test]
fn restart_and_rotation_drain_surviving_holders_without_reusing_stale_marker() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    let survivor_executor = FakeWarmup::clean();
    let survivor = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &survivor_executor),
        "surviving holder",
    );
    let marker = marker_of(&survivor);
    assert_eq!(survivor_executor.calls(), 1);
    drop(lease);
    drop(lifecycle);

    let next_key = b"synthetic-go-key-rotated";
    expect_profile_error(
        fixture.profiles.rotate(
            "alpha",
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            next_key,
        ),
        "go_profile_rotation_busy",
    );
    let restarted = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(profile_root),
        "restarted lifecycle",
    );
    let restarted_lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &fixture.profile.account,
            &fixture.profile.profile_id,
            &fixture.profile.binding_revision,
        ),
        "rebind after restart",
    );
    assert_eq!(
        expect_lifecycle_ok(
            restarted.ready_marker(&restarted_lease, &identity),
            "marker after restart",
        ),
        Some(marker.clone())
    );
    let parallel_executor = FakeWarmup::clean();
    let parallel = expect_lifecycle_ok(
        restarted.admit(&restarted_lease, &identity, &parallel_executor),
        "parallel after restart",
    );
    assert_eq!(parallel_executor.calls(), 0);
    assert_eq!(parallel.marker(), &marker);

    replace_file(&fixture.executable, b"#!/bin/sh\nexit 7\n", 0o700);
    assert_eq!(
        expect_lifecycle_ok(
            restarted.ready_marker(&restarted_lease, &identity),
            "stale marker with surviving holder",
        ),
        None
    );
    let mut drain = expect_lifecycle_ok(
        restarted.begin_drain(&restarted_lease),
        "begin drain after restart",
    );
    expect_lifecycle_error(
        restarted.admit(&restarted_lease, &identity, &FakeWarmup::clean()),
        "go_opencode_draining",
    );
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("restart drain finished while old holders were alive"),
        Err(error) => panic!("restart drain check failed: {}", error.code()),
    }
    assert_eq!(survivor.marker(), &marker);
    drop(parallel);
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("restart drain finished while survivor was alive"),
        Err(error) => panic!("restart drain check failed: {}", error.code()),
    }
    drop(survivor);
    expect_lifecycle_ok(drain.wait(), "drain restart holders");
    drop(restarted_lease);

    let rotated = expect_profile_ok(
        fixture.profiles.rotate(
            "alpha",
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            next_key,
        ),
        "rotate after drain",
    );
    assert_eq!(rotated.profile_id, fixture.profile.profile_id);
    assert_ne!(rotated.binding_revision, fixture.profile.binding_revision);
    expect_lifecycle_error(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &rotated.account,
            &rotated.profile_id,
            &fixture.profile.binding_revision,
        ),
        "go_profile_revision_stale",
    );
    let rotated_lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &rotated.account,
            &rotated.profile_id,
            &rotated.binding_revision,
        ),
        "bind rotated profile",
    );
    assert_eq!(
        rotated_lease.binding_revision(),
        rotated.binding_revision.as_str()
    );
    assert_eq!(
        expect_lifecycle_ok(
            restarted.ready_marker(&rotated_lease, &identity),
            "old marker for new revision",
        ),
        None
    );
    let rotated_executor = FakeWarmup::clean();
    let rotated_admission = expect_lifecycle_ok(
        restarted.admit(&rotated_lease, &identity, &rotated_executor),
        "warmup rotated revision",
    );
    assert_eq!(rotated_executor.calls(), 1);
    assert_eq!(
        rotated_admission.marker().profile_id(),
        rotated.profile_id.as_str()
    );
    assert_eq!(
        rotated_admission.marker().binding_revision(),
        rotated.binding_revision.as_str()
    );
    drop(rotated_admission);
}

fn expect_state_invalid(
    lifecycle: &GoOpenCodeLifecycle,
    lease: &GoOpenCodeLease,
    identity: &OpenCodeIdentity,
) {
    expect_lifecycle_error(
        lifecycle.ready_marker(lease, identity),
        "go_opencode_state_invalid",
    );
    let executor = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(lease, identity, &executor),
        "go_opencode_state_invalid",
    );
    assert_eq!(executor.calls(), 0);
}

#[test]
fn startup_before_database_exists_does_not_create_database() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    assert!(!identity.database().exists());
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "startup marker check",
        ),
        None
    );
    assert!(
        !identity.database().exists(),
        "startup marker check must not create a database"
    );
    let mut drain = expect_lifecycle_ok(lifecycle.begin_drain(&lease), "startup drain");
    assert!(expect_lifecycle_ok(drain.try_wait(), "startup drain check"));
    drop(drain);
    assert!(
        !identity.database().exists(),
        "startup drain must not create a database"
    );
    let executor = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &executor),
        "startup warmup",
    );
    assert_eq!(executor.calls(), 1);
    assert!(identity.database().exists());
    drop(admission);
}

#[test]
fn wrong_valid_profile_lease_is_refused() {
    let alpha = registry_fixture("alpha", &["opencode"]);
    let beta = registry_fixture("beta", &["opencode"]);
    let alpha_lease = bind_fixture(&alpha);
    let beta_lease = bind_fixture(&beta);
    let alpha_identity = OpenCodeIdentity::new(
        alpha.executable.clone(),
        "2.4.6",
        production_database(alpha_lease.profile_root()),
    );
    let beta_identity = OpenCodeIdentity::new(
        beta.executable.clone(),
        "2.4.6",
        production_database(beta_lease.profile_root()),
    );
    let beta_lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(beta_lease.profile_root().to_path_buf()),
        "beta lifecycle",
    );
    let alpha_lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(alpha_lease.profile_root().to_path_buf()),
        "alpha lifecycle",
    );
    let executor = FakeWarmup::clean();
    expect_lifecycle_error(
        beta_lifecycle.ready_marker(&alpha_lease, &alpha_identity),
        "go_opencode_profile_mismatch",
    );
    expect_lifecycle_error(
        beta_lifecycle.admit(&alpha_lease, &alpha_identity, &executor),
        "go_opencode_profile_mismatch",
    );
    expect_lifecycle_error(
        alpha_lifecycle.admit(&beta_lease, &beta_identity, &executor),
        "go_opencode_profile_mismatch",
    );
    assert_eq!(executor.calls(), 0);
}

#[test]
fn invalid_roots_and_database_targets_are_refused() {
    let fixture = registry_fixture("alpha", &["opencode"]);
    let lease = bind_fixture(&fixture);
    let identity = OpenCodeIdentity::new(
        fixture.executable.clone(),
        "2.4.6",
        production_database(lease.profile_root()),
    );
    expect_lifecycle_error(
        GoOpenCodeLifecycle::new(PathBuf::from("relative-root")),
        "go_opencode_identity_invalid",
    );
    expect_lifecycle_error(
        GoOpenCodeLifecycle::new(lease.profile_root().join("..")),
        "go_opencode_identity_invalid",
    );
    let root_link = fixture.root.path().join("root-link");
    symlink(lease.profile_root(), &root_link).expect("symlink profile root");
    expect_lifecycle_error(
        GoOpenCodeLifecycle::new(root_link),
        "go_opencode_identity_invalid",
    );
    let external_root = fixture.root.path().join("external-root");
    fs::create_dir(&external_root).expect("create external root");
    set_mode(&external_root, 0o700);
    let external_lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(external_root),
        "external private lifecycle root",
    );
    expect_lifecycle_error(
        external_lifecycle.ready_marker(&lease, &identity),
        "go_opencode_profile_mismatch",
    );

    for variant in ["external", "mismatch", "traversal", "symlink", "hardlink"] {
        let fixture = registry_fixture("alpha", &["opencode"]);
        let lease = bind_fixture(&fixture);
        let good_db = production_database(lease.profile_root());
        let bad_db = match variant {
            "external" => fixture.root.path().join("external.db"),
            "mismatch" => {
                let other = registry_fixture("beta", &["opencode"]);
                let other_lease = bind_fixture(&other);
                production_database(other_lease.profile_root())
            }
            "traversal" => lease
                .profile_root()
                .join("data")
                .join("..")
                .join("opencode.db"),
            "symlink" => {
                create_private_parents(&good_db);
                let target = fixture.root.path().join("database-target");
                fs::write(&target, b"external-target").expect("write database target");
                set_mode(&target, 0o600);
                symlink(&target, &good_db).expect("symlink database target");
                good_db.clone()
            }
            "hardlink" => {
                create_private_parents(&good_db);
                let target = fixture.root.path().join("database-target");
                fs::write(&target, b"external-target").expect("write database target");
                set_mode(&target, 0o600);
                fs::hard_link(&target, &good_db).expect("hard link database target");
                good_db.clone()
            }
            _ => unreachable!(),
        };
        let identity = OpenCodeIdentity::new(fixture.executable.clone(), "2.4.6", bad_db);
        let lifecycle = expect_lifecycle_ok(
            GoOpenCodeLifecycle::new(lease.profile_root().to_path_buf()),
            "lifecycle for invalid database",
        );
        expect_lifecycle_error(
            lifecycle.ready_marker(&lease, &identity),
            "go_opencode_identity_invalid",
        );
        let executor = FakeWarmup::clean();
        expect_lifecycle_error(
            lifecycle.admit(&lease, &identity, &executor),
            "go_opencode_identity_invalid",
        );
        assert_eq!(executor.calls(), 0);
    }
}

#[test]
fn unsafe_marker_and_lock_targets_are_refused() {
    for variant in [
        "dir-mode",
        "dir-symlink",
        "marker-symlink",
        "marker-hardlink",
        "lock-symlink",
        "lock-hardlink",
        "warmup-lock-symlink",
        "warmup-lock-hardlink",
        "drain-lock-symlink",
        "drain-lock-hardlink",
    ] {
        let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
        let dir = lease.profile_root().join(LIFECYCLE_DIR);
        match variant {
            "dir-mode" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o755);
            }
            "dir-symlink" => {
                let target = fixture.root.path().join("external-lifecycle-dir");
                fs::create_dir(&target).expect("create external lifecycle directory");
                set_mode(&target, 0o700);
                symlink(&target, &dir).expect("symlink lifecycle directory");
            }
            "marker-symlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("marker-target");
                fs::write(&target, b"{}").expect("write marker target");
                set_mode(&target, 0o600);
                symlink(&target, dir.join(MARKER_FILE)).expect("symlink marker target");
            }
            "marker-hardlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("marker-target");
                fs::write(&target, b"{}").expect("write marker target");
                set_mode(&target, 0o600);
                fs::hard_link(&target, dir.join(MARKER_FILE)).expect("hard link marker target");
            }
            "lock-symlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                symlink(&target, dir.join(GATE_LOCK)).expect("symlink gate lock");
            }
            "lock-hardlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                fs::hard_link(&target, dir.join(LIFETIME_LOCK)).expect("hard link lifetime lock");
            }
            "warmup-lock-symlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                symlink(&target, dir.join(WARMUP_LOCK)).expect("symlink warmup lock");
            }
            "warmup-lock-hardlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                fs::hard_link(&target, dir.join(WARMUP_LOCK)).expect("hard link warmup lock");
            }
            "drain-lock-symlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                symlink(&target, dir.join(DRAIN_LOCK)).expect("symlink drain lock");
            }
            "drain-lock-hardlink" => {
                fs::create_dir(&dir).expect("create lifecycle directory");
                set_mode(&dir, 0o700);
                let target = fixture.root.path().join("lock-target");
                fs::write(&target, b"").expect("write lock target");
                set_mode(&target, 0o600);
                fs::hard_link(&target, dir.join(DRAIN_LOCK)).expect("hard link drain lock");
            }
            _ => unreachable!(),
        }
        expect_state_invalid(&lifecycle, &lease, &identity);
    }
}

#[test]
fn warmup_rejects_database_inode_change_during_reinitialization() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "initial warmup",
    );
    drop(first);
    replace_file(&fixture.executable, b"#!/bin/sh\nexit 2\n", 0o700);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "marker before changed binary warmup",
        ),
        None
    );
    let mutation = FakeWarmup::clean().replacing_database_inode();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &mutation),
        "go_opencode_warmup_identity_changed",
    );
    assert_eq!(mutation.calls(), 1);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "marker after failed inode change",
        ),
        None
    );
    let retry = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &retry),
        "retry after database inode change",
    );
    assert_eq!(retry.calls(), 1);
    assert_eq!(
        admission.marker().binding_revision(),
        lease.binding_revision()
    );
    drop(admission);
}

#[test]
fn warmup_rejects_key_mutation_under_acquired_lease() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let key_path = lease.key_file().to_path_buf();
    let executor = FakeWarmup::clean().mutating_key(key_path);
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &executor),
        "go_profile_source_changed",
    );
    assert_eq!(executor.calls(), 1);
    expect_lifecycle_error(
        lifecycle.ready_marker(&lease, &identity),
        "go_profile_source_changed",
    );
    let retry = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &retry),
        "go_profile_source_changed",
    );
    assert_eq!(retry.calls(), 0);
}

#[test]
fn failed_warmup_invalidates_previous_marker_after_identity_reverts() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "initial marker",
    );
    assert_eq!(first.marker().binding_revision(), lease.binding_revision());
    drop(first);
    let original_executable = fs::read(&fixture.executable).expect("read original executable");
    replace_file(&fixture.executable, b"#!/bin/sh\nexit 4\n", 0o700);
    let failed = FakeWarmup::with_outcome(WarmupOutcome::Failed);
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &failed),
        "go_opencode_warmup_failed",
    );
    assert_eq!(failed.calls(), 1);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "marker after failed replacement",
        ),
        None
    );
    replace_file(&fixture.executable, &original_executable, 0o700);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "old marker after identity reverted",
        ),
        None
    );
    let retry = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &retry),
        "warmup after identity reverted",
    );
    assert_eq!(retry.calls(), 1);
    assert_eq!(
        admission.marker().binding_revision(),
        lease.binding_revision()
    );
    drop(admission);
}

#[test]
fn healthy_database_writes_do_not_require_rewarming() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "initial warmup",
    );
    let marker = marker_of(&first);
    drop(first);
    fs::write(
        identity.database(),
        b"ordinary sqlite write with a different size",
    )
    .expect("write ordinary database update");
    set_mode(identity.database(), 0o600);
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &identity),
            "marker after ordinary database write",
        ),
        Some(marker.clone())
    );
    let executor = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &executor),
        "admission after ordinary database write",
    );
    assert_eq!(executor.calls(), 0);
    assert_eq!(admission.marker(), &marker);
    drop(admission);
}

#[test]
fn incompatible_version_alone_requires_rewarming() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "version 2.4.6 warmup",
    );
    assert_eq!(first.marker().version(), "2.4.6");
    drop(first);
    let newer = OpenCodeIdentity::new(
        identity.executable().to_path_buf(),
        "2.5.0",
        identity.database().to_path_buf(),
    );
    assert_eq!(
        expect_lifecycle_ok(
            lifecycle.ready_marker(&lease, &newer),
            "newer version marker before warmup",
        ),
        None
    );
    let newer_executor = FakeWarmup::clean();
    let newer_admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &newer, &newer_executor),
        "version 2.5.0 warmup",
    );
    assert_eq!(newer_executor.calls(), 1);
    assert_eq!(newer_admission.marker().version(), "2.5.0");
    drop(newer_admission);
    let older_executor = FakeWarmup::clean();
    let older_admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &older_executor),
        "version 2.4.6 rewarmup",
    );
    assert_eq!(older_executor.calls(), 1);
    assert_eq!(older_admission.marker().version(), "2.4.6");
    drop(older_admission);
}

struct LifetimeWaitProbe {
    executor: FakeWarmup,
    marker_path: PathBuf,
    entered: Mutex<Option<mpsc::Sender<()>>>,
}

impl WarmupExecutor for LifetimeWaitProbe {
    fn warmup(&self, request: &WarmupRequest) -> WarmupOutcome {
        self.executor.warmup(request)
    }

    fn cancelled(&self) -> bool {
        // После удаления маркера первая проверка отмены происходит в ожидании lifetime-аренды.
        // К этому моменту завершена сверка источника под замком реестра.
        let mut entered = self.entered.lock().expect("lock lifetime wait probe");
        if let Some(entered) = entered.take_if(|_| {
            fs::symlink_metadata(&self.marker_path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        }) {
            entered.send(()).expect("signal lifetime wait");
        }
        false
    }
}

#[test]
fn held_generation_blocks_changed_binary_admission_across_processes() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    let lifecycle_dir = profile_root.join(LIFECYCLE_DIR);
    let marker_path = lifecycle_dir.join(MARKER_FILE);
    let first_executor = FakeWarmup::clean();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "initial warmup for child holder",
    );
    let original_marker = marker_of(&first);
    drop(first);
    drop(lease);
    drop(lifecycle);
    let child = ChildHolder::spawn(
        &fixture,
        &fixture.profile,
        &fixture.executable,
        identity.version(),
        identity.database(),
    );
    child.wait_for("READY");
    assert!(directory_has_shared_lease(&profile_root));
    let warmup_probe =
        fs::File::open(lifecycle_dir.join(WARMUP_LOCK)).expect("open warmup lock probe");
    let gate_probe = fs::File::open(lifecycle_dir.join(GATE_LOCK)).expect("open gate lock probe");

    let next_key = b"synthetic-go-key-rotated-child";
    expect_profile_error(
        fixture.profiles.rotate(
            "alpha",
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            next_key,
        ),
        "go_profile_rotation_busy",
    );

    let replacement = b"#!/bin/sh\nexit 3\n";
    replace_file(&fixture.executable, replacement, 0o700);
    let changed_lease = bind_fixture(&fixture);
    let changed_lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(changed_lease.profile_root().to_path_buf()),
        "changed lifecycle",
    );
    let changed_identity = OpenCodeIdentity::new(
        fixture.executable.clone(),
        identity.version(),
        identity.database().to_path_buf(),
    );
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let waiter_executor = Arc::new(LifetimeWaitProbe {
        executor: FakeWarmup::clean(),
        marker_path: marker_path.clone(),
        entered: Mutex::new(Some(waiting_tx)),
    });
    let executor_for_thread = waiter_executor.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let result = changed_lifecycle.admit(
            &changed_lease,
            &changed_identity,
            executor_for_thread.as_ref(),
        );
        let _ = done_tx.send(result);
    });
    waiting_rx
        .recv_timeout(CHILD_DEADLINE)
        .expect("changed-binary contender did not reach lifetime wait");
    assert!(!marker_path.exists());
    assert!(lock_is_exclusively_held(&warmup_probe));
    assert!(lock_is_exclusively_held(&gate_probe));
    assert_eq!(waiter_executor.executor.calls(), 0);
    match done_rx.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {}
        Ok(Ok(_)) => panic!("changed-binary admission succeeded while old holder was alive"),
        Ok(Err(error)) => panic!(
            "changed-binary admission failed while old holder was alive: {}",
            error.code()
        ),
        Err(mpsc::TryRecvError::Disconnected) => {
            panic!("changed-binary admission thread exited unexpectedly")
        }
    }

    let beta_profile = expect_profile_ok(
        fixture.profiles.create(
            "beta",
            &["opencode".to_owned()],
            true,
            true,
            b"synthetic-go-key-beta-child",
        ),
        "create beta profile",
    );
    let beta_lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(
            &fixture.profiles,
            &beta_profile.account,
            &beta_profile.profile_id,
            &beta_profile.binding_revision,
        ),
        "bind beta profile",
    );
    let beta_identity = OpenCodeIdentity::new(
        fixture.executable.clone(),
        "2.4.6",
        production_database(beta_lease.profile_root()),
    );
    let beta_lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(beta_lease.profile_root().to_path_buf()),
        "beta lifecycle",
    );
    let beta_executor = FakeWarmup::clean();
    let beta_admission = expect_lifecycle_ok(
        beta_lifecycle.admit(&beta_lease, &beta_identity, &beta_executor),
        "beta admission while alpha waits",
    );
    assert_eq!(beta_executor.calls(), 1);
    drop(beta_admission);

    child.release();
    let result = match done_rx.recv_timeout(CHILD_DEADLINE) {
        Ok(result) => result,
        Err(error) => panic!("changed-binary admission did not finish: {error:?}"),
    };
    let admission = expect_lifecycle_ok(result, "changed-binary admission after holder exited");
    waiter.join().expect("join changed-binary admission thread");
    assert_eq!(waiter_executor.executor.calls(), 1);
    let expected_sha = sha256_hex(replacement);
    assert_eq!(admission.marker().executable_sha256(), expected_sha);
    assert_ne!(
        admission.marker().executable_sha256(),
        original_marker.executable_sha256()
    );
    assert!(marker_path.exists());
    assert!(!lock_is_exclusively_held(&warmup_probe));
    assert!(directory_has_shared_lease(&profile_root));
    drop(admission);
    assert!(!directory_has_shared_lease(&profile_root));
}

fn replace_lifetime_lock(lease: &GoOpenCodeLease) {
    let dir = lease.profile_root().join(LIFECYCLE_DIR);
    let lock = dir.join(LIFETIME_LOCK);
    let moved = dir.join("lifetime.lock.replaced");
    fs::write(&lock, b"harmless placeholder").expect("write harmless placeholder");
    set_mode(&lock, 0o600);
    fs::rename(&lock, &moved).expect("move placeholder lock aside");
    fs::write(&lock, b"").expect("recreate placeholder lock file");
    set_mode(&lock, 0o600);
}

#[test]
fn missing_lifetime_lock_cannot_report_drained_while_holder_alive() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let holder = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "holder admission",
    );
    let lock = lease.profile_root().join(LIFECYCLE_DIR).join(LIFETIME_LOCK);
    if lock.exists() {
        fs::remove_file(&lock).expect("remove placeholder lock file");
    }
    assert!(!lock.exists());
    assert!(directory_has_shared_lease(lease.profile_root()));
    let mut drain = expect_lifecycle_ok(lifecycle.begin_drain(&lease), "begin drain");
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("begin_drain reported drained with missing lock while holder alive"),
        Err(error) => panic!("unexpected drain error: {}", error.code()),
    }
    drop(holder);
    assert!(!directory_has_shared_lease(lease.profile_root()));
    match drain.try_wait() {
        Ok(true) => {}
        Ok(false) => panic!("drain did not progress after holder release"),
        Err(error) => panic!("unexpected drain error after release: {}", error.code()),
    }
}

#[test]
fn replaced_lifetime_lock_cannot_report_drained_while_holder_alive() {
    let (_fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first_executor = FakeWarmup::clean();
    let holder = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "holder admission",
    );
    replace_lifetime_lock(&lease);
    assert!(directory_has_shared_lease(lease.profile_root()));
    let mut drain = expect_lifecycle_ok(lifecycle.begin_drain(&lease), "begin drain");
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("begin_drain reported drained while replaced-lock holder was alive"),
        Err(error) => panic!("unexpected drain error: {}", error.code()),
    }
    drop(holder);
    assert!(!directory_has_shared_lease(lease.profile_root()));
    match drain.try_wait() {
        Ok(true) => {}
        Ok(false) => panic!("drain did not progress after holder release"),
        Err(error) => panic!("unexpected drain error after release: {}", error.code()),
    }
}

#[test]
fn replaced_lifetime_lock_cannot_admit_changed_binary_while_holder_alive() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    let lifecycle_dir = profile_root.join(LIFECYCLE_DIR);
    let marker_path = lifecycle_dir.join(MARKER_FILE);
    let first_executor = FakeWarmup::clean();
    let holder = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &first_executor),
        "holder admission",
    );
    assert!(directory_has_shared_lease(lease.profile_root()));
    let replacement = b"#!/bin/sh\nexit 5\n";
    replace_file(&fixture.executable, replacement, 0o700);
    replace_lifetime_lock(&lease);
    let changed_identity = OpenCodeIdentity::new(
        fixture.executable.clone(),
        identity.version(),
        identity.database().to_path_buf(),
    );
    let warmup_probe =
        fs::File::open(lifecycle_dir.join(WARMUP_LOCK)).expect("open warmup lock probe");
    let gate_probe = fs::File::open(lifecycle_dir.join(GATE_LOCK)).expect("open gate lock probe");
    let changed_executor = Arc::new(FakeWarmup::clean());
    let executor_for_thread = changed_executor.clone();
    let (done_tx, done_rx) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let result = lifecycle.admit(&lease, &changed_identity, executor_for_thread.as_ref());
        let _ = done_tx.send(result);
    });
    wait_for_condition(
        || {
            fs::symlink_metadata(&marker_path).is_err()
                && lock_is_exclusively_held(&warmup_probe)
                && lock_is_exclusively_held(&gate_probe)
        },
        "changed-binary contender did not invalidate marker and hold warmup/gate locks",
    );
    assert_eq!(changed_executor.calls(), 0);
    match done_rx.try_recv() {
        Err(mpsc::TryRecvError::Empty) => {}
        Ok(Ok(_)) => panic!("admitted changed binary while replaced-lock holder was alive"),
        Ok(Err(error)) => panic!(
            "changed-binary admission failed before holder release: {}",
            error.code()
        ),
        Err(mpsc::TryRecvError::Disconnected) => {
            panic!("changed-binary admission thread exited unexpectedly")
        }
    }
    drop(holder);
    let result = match done_rx.recv_timeout(CHILD_DEADLINE) {
        Ok(result) => result,
        Err(error) => panic!("changed-binary admission did not finish: {error:?}"),
    };
    let admission = expect_lifecycle_ok(result, "changed-binary admission after holder release");
    waiter.join().expect("join changed-binary admission thread");
    assert_eq!(changed_executor.calls(), 1);
    assert_eq!(
        admission.marker().executable_sha256(),
        sha256_hex(replacement)
    );
    assert!(marker_path.exists());
    assert!(!lock_is_exclusively_held(&warmup_probe));
    assert!(directory_has_shared_lease(&profile_root));
    drop(admission);
    assert!(!directory_has_shared_lease(&profile_root));
}

fn process_identity_running(pid: u32, start_ticks: u64) -> bool {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(end) = text.rfind(')') else {
        return false;
    };
    let fields: Vec<&str> = text[end + 1..].split_whitespace().collect();
    let Some(state) = fields.first() else {
        return false;
    };
    let Some(actual) = fields.get(19).and_then(|value| value.parse::<u64>().ok()) else {
        return false;
    };
    !matches!(*state, "Z" | "X") && actual == start_ticks
}

fn spawn_live_guard_child() -> Child {
    Command::new("/bin/sh")
        .args(["-c", "exec sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn synthetic live child")
}

fn reserve_live_opencode_guard(fixture: &RegistryFixture, child: &Child) -> String {
    let verified = expect_profile_ok(
        fixture.profiles.acquire(&fixture.profile.account),
        "acquire fixture profile for guard",
    );
    let mut guard = expect_profile_ok(
        verified.reserve_process_guard(
            GuardSpec::new(
                GuardHarness::Opencode,
                Uuid::now_v7(),
                1,
                "gen-red-live-guard",
            )
            .expect("guard spec")
            .with_role(GuardRole::Server),
        ),
        "reserve live guard",
    );
    let pid = child.id();
    let ticks = start_ticks(pid).expect("child start ticks");
    expect_profile_ok(
        guard.pin_process(
            &verified,
            Member {
                pid,
                start_ticks: ticks,
            },
        ),
        "pin live guard",
    );
    let id = guard.guard_id().to_owned();
    drop(guard);
    drop(verified);
    id
}

fn guard_path_for(profile_root: &Path, guard_id: &str) -> PathBuf {
    profile_root.join("guards").join(format!("{guard_id}.json"))
}

fn guard_records(profile_root: &Path) -> Vec<String> {
    let dir = profile_root.join("guards");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

struct ObservingExecutor {
    guards_dir: PathBuf,
    saw_guard: Arc<std::sync::atomic::AtomicBool>,
}

impl WarmupExecutor for ObservingExecutor {
    fn warmup(&self, request: &WarmupRequest) -> WarmupOutcome {
        let saw = fs::read_dir(&self.guards_dir).is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry
                    .ok()
                    .is_some_and(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
            })
        });
        self.saw_guard.store(saw, Ordering::SeqCst);
        FakeWarmup::clean().warmup(request)
    }
}

#[test]
fn live_opencode_guard_blocks_marker_drain_and_rewarm_until_proven_exit() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let first = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &FakeWarmup::clean()),
        "initial warmup",
    );
    let first_marker = marker_of(&first);
    drop(first);
    drop(lease);
    drop(lifecycle);

    let mut child = spawn_live_guard_child();
    let guard_id = reserve_live_opencode_guard(&fixture, &child);
    let lease = bind_fixture(&fixture);
    let profile_root = lease.profile_root().to_path_buf();
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(profile_root.clone()),
        "live guard lifecycle",
    );
    let guard_path = guard_path_for(&profile_root, &guard_id);
    assert!(guard_path.is_file(), "live guard record must be durable");

    let shared_executor = FakeWarmup::clean();
    let shared = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &shared_executor),
        "shared live server marker acceptance",
    );
    assert_eq!(
        shared_executor.calls(),
        0,
        "healthy live server guard must preserve shared marker concurrency"
    );
    assert_eq!(shared.marker(), &first_marker);
    drop(shared);
    let mut drain = expect_lifecycle_ok(
        lifecycle.begin_drain(&lease),
        "begin drain with durable live guard",
    );
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("drain reported done while durable live guard existed"),
        Err(error) => panic!("unexpected drain error: {}", error.code()),
    }
    drop(drain);

    replace_file(&fixture.executable, b"#!/bin/sh\nexit 8\n", 0o700);
    let changed = OpenCodeIdentity::new(
        fixture.executable.clone(),
        identity.version(),
        identity.database().to_path_buf(),
    );
    let blocked = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &changed, &blocked),
        "go_profile_rotation_busy",
    );
    assert_eq!(
        blocked.calls(),
        0,
        "rewarm must not spawn while conflicting live guard survives"
    );

    let _ = child.kill();
    let status = child.wait().expect("reap synthetic live child");
    assert!(!status.success(), "synthetic live child must be terminated");
    let retry = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &changed, &retry),
        "rewarm after proven live guard exit",
    );
    assert_eq!(retry.calls(), 1);
    assert_eq!(admission.marker().version(), identity.version());
    drop(admission);
    assert!(
        !guard_path.exists(),
        "proven dead guard must be recovered before rewarm"
    );
}

#[test]
fn prepared_guard_blocks_admission_and_recovers_after_reboot() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    drop(lease);
    drop(lifecycle);
    let verified = expect_profile_ok(
        fixture.profiles.acquire(&fixture.profile.account),
        "acquire fixture profile",
    );
    let guard = expect_profile_ok(
        verified.reserve_process_guard(
            GuardSpec::new(
                GuardHarness::Opencode,
                Uuid::now_v7(),
                1,
                "gen-red-prepared-guard",
            )
            .expect("guard spec"),
        ),
        "reserve prepared guard",
    );
    let guard_id = guard.guard_id().to_owned();
    drop(guard);
    drop(verified);

    let lease = bind_fixture(&fixture);
    let profile_root = lease.profile_root().to_path_buf();
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(profile_root.clone()),
        "prepared guard lifecycle",
    );
    let guard_path = guard_path_for(&profile_root, &guard_id);
    assert!(guard_path.is_file(), "prepared guard must survive drop");
    let executor = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &executor),
        "go_profile_rotation_busy",
    );
    assert_eq!(executor.calls(), 0);
    let mut drain = expect_lifecycle_ok(
        lifecycle.begin_drain(&lease),
        "begin drain with prepared guard",
    );
    match drain.try_wait() {
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
        Ok(value) => panic!("prepared guard must not allow drain result: {value}"),
    }
    drop(drain);

    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&guard_path).expect("read guard record"))
            .expect("parse guard record");
    record["boot_id"] = serde_json::json!("019a0000-0000-4000-8000-000000000001");
    fs::write(
        &guard_path,
        serde_json::to_vec(&record).expect("encode guard record"),
    )
    .expect("rewrite guard boot id");

    let retry = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &retry),
        "admission after reboot recovery",
    );
    assert_eq!(retry.calls(), 1);
    assert_eq!(
        admission.marker().binding_revision(),
        lease.binding_revision()
    );
    drop(admission);
    assert!(
        !guard_path.exists(),
        "rebooted prepared guard must be removed"
    );
}

#[test]
fn warmup_reserves_durable_guard_before_executor_and_releases_it() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    let saw_guard = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executor = ObservingExecutor {
        guards_dir: profile_root.join("guards"),
        saw_guard: saw_guard.clone(),
    };
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &executor),
        "guarded warmup",
    );
    assert!(
        saw_guard.load(Ordering::SeqCst),
        "lifecycle must publish a durable guard before running warmup"
    );
    drop(admission);
    drop(lease);
    assert!(
        guard_records(&profile_root).is_empty(),
        "successful legacy warmup guard must be aborted/cleaned before return: {:?}",
        guard_records(&profile_root)
    );
    let rotated = expect_profile_ok(
        fixture.profiles.rotate(
            &fixture.profile.account,
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            b"synthetic-go-key-after-warmup-guard",
        ),
        "rotation after guarded warmup",
    );
    assert_ne!(rotated.binding_revision, fixture.profile.binding_revision);
}

struct CancelledWarmup;

impl WarmupExecutor for CancelledWarmup {
    fn warmup(&self, _request: &WarmupRequest) -> WarmupOutcome {
        panic!("cancelled warmup must not run the legacy path")
    }

    fn warmup_with_guard(
        &self,
        _request: &WarmupRequest,
        guard: &mut WarmupGuard<'_>,
    ) -> WarmupOutcome {
        guard.confirm_not_launched();
        WarmupOutcome::Aborted
    }
}

struct AmbiguousWarmup;

impl WarmupExecutor for AmbiguousWarmup {
    fn warmup(&self, _request: &WarmupRequest) -> WarmupOutcome {
        WarmupOutcome::Failed
    }

    fn warmup_with_guard(
        &self,
        _request: &WarmupRequest,
        _guard: &mut WarmupGuard<'_>,
    ) -> WarmupOutcome {
        WarmupOutcome::Failed
    }
}

#[test]
fn cancelled_warmup_before_spawn_releases_prepared_guard_and_marker() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &CancelledWarmup),
        "go_opencode_warmup_aborted",
    );
    assert!(
        guard_records(&profile_root).is_empty(),
        "cancelled warmup before spawn must abort its prepared guard"
    );
    assert!(
        !profile_root.join(LIFECYCLE_DIR).join(MARKER_FILE).exists(),
        "cancelled warmup must not publish a marker"
    );
    drop(lease);
    let rotated = expect_profile_ok(
        fixture.profiles.rotate(
            &fixture.profile.account,
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            b"synthetic-go-key-after-cancelled-warmup",
        ),
        "rotation after cancelled warmup",
    );
    assert_ne!(rotated.binding_revision, fixture.profile.binding_revision);
}

#[test]
fn ambiguous_warmup_guard_blocks_admission_and_rotation_until_reboot_recovery() {
    let (fixture, lease, identity, lifecycle) = lifecycle_fixture();
    let profile_root = lease.profile_root().to_path_buf();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &AmbiguousWarmup),
        "go_opencode_warmup_failed",
    );
    let records = guard_records(&profile_root);
    assert_eq!(
        records.len(),
        1,
        "unreported warmup launch must leave a prepared durable guard"
    );
    let guard_path = profile_root.join("guards").join(&records[0]);
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&guard_path).expect("read ambiguous guard"))
            .expect("parse ambiguous guard");
    assert_eq!(record["state"], "prepared");
    assert_eq!(record["role"], "warmup");
    let retry = FakeWarmup::clean();
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &retry),
        "go_profile_rotation_busy",
    );
    assert_eq!(retry.calls(), 0);
    drop(lease);
    drop(lifecycle);
    match fixture.profiles.rotate(
        &fixture.profile.account,
        &fixture.profile.binding_revision,
        true,
        true,
        true,
        b"synthetic-go-key-with-ambiguous-guard",
    ) {
        Ok(_) => panic!("rotation succeeded with ambiguous prepared guard"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }
    let lease = bind_fixture(&fixture);
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(profile_root.clone()),
        "reboot recovery lifecycle",
    );
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&guard_path).expect("reread ambiguous guard"))
            .expect("parse ambiguous guard");
    record["boot_id"] = serde_json::json!("019a0000-0000-4000-8000-000000000001");
    fs::write(
        &guard_path,
        serde_json::to_vec(&record).expect("encode rebooted guard"),
    )
    .expect("rewrite guard boot id");
    let recovered = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &recovered),
        "admission after reboot recovery",
    );
    assert_eq!(recovered.calls(), 1);
    drop(admission);
    assert!(
        !guard_path.exists(),
        "rebooted ambiguous guard must be removed during recovery"
    );
}

#[test]
fn supervisor_death_keeps_durable_warmup_guard_until_verified_child_exit() {
    let fixture = registry_fixture("supervised", &["opencode", "pi"]);
    let mut supervisor = Command::new(std::env::current_exe().expect("current test executable"))
        .args([
            "--exact",
            "opencode_go_warmup::supervisor_guard_helper",
            "--nocapture",
        ])
        .env("CANTERLOT_GO_GUARD_SUPERVISOR", "1")
        .env("CANTERLOT_GO_GUARD_DATA_DIR", fixture.data_dir.as_os_str())
        .env(
            "CANTERLOT_GO_GUARD_ACCOUNT",
            fixture.profile.account.as_str(),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn guard supervisor");
    let stdout = supervisor.stdout.take().expect("supervisor stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).expect("read supervisor line");
        assert!(read > 0, "supervisor exited before reporting child");
        if let Some(rest) = line.trim().strip_prefix("CHILD ") {
            let mut parts = rest.split_whitespace();
            let pid: u32 = parts.next().expect("pid").parse().expect("numeric pid");
            let ticks: u64 = parts.next().expect("ticks").parse().expect("numeric ticks");
            line = format!("{pid} {ticks}");
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let child_pid: u32 = parts.next().expect("pid").parse().expect("numeric pid");
    let child_ticks: u64 = parts.next().expect("ticks").parse().expect("numeric ticks");

    let _ = supervisor.kill();
    let _ = supervisor.wait();
    let child = Member {
        pid: child_pid,
        start_ticks: child_ticks,
    };
    let child_alive = || process_identity_running(child_pid, child_ticks);
    assert!(
        child_alive(),
        "synthetic child must survive supervisor death"
    );

    let lease = bind_fixture(&fixture);
    let profile_root = lease.profile_root().to_path_buf();
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(profile_root.clone()),
        "supervised lifecycle",
    );
    let identity = OpenCodeIdentity::new(
        fixture.executable.clone(),
        "2.4.6",
        production_database(&profile_root),
    );
    expect_lifecycle_error(
        lifecycle.admit(&lease, &identity, &FakeWarmup::clean()),
        "go_profile_rotation_busy",
    );
    let mut drain = expect_lifecycle_ok(
        lifecycle.begin_drain(&lease),
        "drain with surviving supervisor guard",
    );
    match drain.try_wait() {
        Ok(false) => {}
        Ok(true) => panic!("drain completed while surviving synthetic child was alive"),
        Err(error) => panic!("unexpected drain error: {}", error.code()),
    }
    drop(drain);
    drop(lease);
    drop(lifecycle);
    match fixture.profiles.rotate(
        &fixture.profile.account,
        &fixture.profile.binding_revision,
        true,
        true,
        true,
        b"synthetic-go-key-while-child-alive",
    ) {
        Ok(_) => panic!("rotation succeeded while surviving child was alive"),
        Err(error) => assert_eq!(error.code(), "go_profile_rotation_busy"),
    }

    assert!(
        signal_member(&child, rustix::process::Signal::KILL),
        "verified child signal must be delivered"
    );
    if !wait_until(|| !child_alive()) {
        panic!("synthetic child did not exit after verified signal");
    }
    let rotated = expect_profile_ok(
        fixture.profiles.rotate(
            &fixture.profile.account,
            &fixture.profile.binding_revision,
            true,
            true,
            true,
            b"synthetic-go-key-after-child-exit",
        ),
        "rotation after proven child exit",
    );
    assert_ne!(rotated.binding_revision, fixture.profile.binding_revision);
}

fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    for _ in 0..1_000_000 {
        if condition() {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

#[test]
fn supervisor_guard_helper() {
    if std::env::var("CANTERLOT_GO_GUARD_SUPERVISOR")
        .ok()
        .as_deref()
        != Some("1")
    {
        return;
    }
    let data_dir =
        PathBuf::from(std::env::var_os("CANTERLOT_GO_GUARD_DATA_DIR").expect("guard data dir"));
    let account = std::env::var("CANTERLOT_GO_GUARD_ACCOUNT").expect("guard account");
    let profiles = GoProfiles::new(data_dir);
    let verified = expect_profile_ok(profiles.acquire(&account), "helper acquire profile");
    let mut guard = expect_profile_ok(
        verified.reserve_process_guard(
            GuardSpec::new(
                GuardHarness::Opencode,
                Uuid::now_v7(),
                1,
                "gen-supervisor-warmup",
            )
            .expect("guard spec")
            .with_role(GuardRole::Warmup),
        ),
        "helper reserve guard",
    );
    let child = spawn_live_guard_child();
    let pid = child.id();
    let ticks = start_ticks(pid).expect("child start ticks");
    expect_profile_ok(
        guard.pin_process(
            &verified,
            Member {
                pid,
                start_ticks: ticks,
            },
        ),
        "helper pin guard",
    );
    println!("CHILD {pid} {ticks}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    std::mem::forget(child);
    std::mem::forget(guard);
}

#[test]
fn warmup_child_holder_helper() {
    if std::env::var("CANTERLOT_GO_WARMUP_CHILD").ok().as_deref() != Some("holder") {
        return;
    }
    let data_dir = std::env::var_os("CANTERLOT_GO_WARMUP_DATA_DIR")
        .map(PathBuf::from)
        .expect("child data dir");
    let account = std::env::var("CANTERLOT_GO_WARMUP_ACCOUNT").expect("child account");
    let profile_id = std::env::var("CANTERLOT_GO_WARMUP_PROFILE_ID").expect("child profile id");
    let revision = std::env::var("CANTERLOT_GO_WARMUP_REVISION").expect("child revision");
    let executable = std::env::var_os("CANTERLOT_GO_WARMUP_EXECUTABLE")
        .map(PathBuf::from)
        .expect("child executable");
    let version = std::env::var("CANTERLOT_GO_WARMUP_VERSION").expect("child version");
    let database = std::env::var_os("CANTERLOT_GO_WARMUP_DATABASE")
        .map(PathBuf::from)
        .expect("child database");
    let profiles = GoProfiles::new(data_dir);
    let lease = expect_lifecycle_ok(
        GoOpenCodeLease::from_registry(&profiles, &account, &profile_id, &revision),
        "child bind",
    );
    let identity = OpenCodeIdentity::new(executable, version, database);
    let lifecycle = expect_lifecycle_ok(
        GoOpenCodeLifecycle::new(lease.profile_root().to_path_buf()),
        "child lifecycle",
    );
    let executor = FakeWarmup::clean();
    let admission = expect_lifecycle_ok(
        lifecycle.admit(&lease, &identity, &executor),
        "child admission",
    );
    println!("READY");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    drop(admission);
    println!("DONE");
    let _ = std::io::stdout().flush();
}
