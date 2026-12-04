#![forbid(unsafe_code)]

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use canterlot_proto::worker::v1::{RemoveWorktree, WorktreeSpec};
use canterlot_worker::worktree::{prepare, remove};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .status
        .success()
}

struct Fixture {
    _dir: TempDir,
    source: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = TempDir::new().unwrap();
        let source = dir.path().join("source");
        let root = dir.path().join("worktrees");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::create_dir_all(&root).unwrap();
        let (source, root) = (
            fs::canonicalize(source).unwrap(),
            fs::canonicalize(root).unwrap(),
        );
        git(&source, &["init", "-q", "-b", "main"]);
        fs::write(source.join("src/a.txt"), "alpha\n").unwrap();
        fs::write(source.join("b.txt"), "beta\n").unwrap();
        git(&source, &["add", "-A"]);
        git(&source, &["commit", "-q", "-m", "first"]);
        Fixture {
            _dir: dir,
            source,
            root,
        }
    }

    fn target(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn spec(&self, branch: &str) -> WorktreeSpec {
        WorktreeSpec {
            source_workdir: self.source.to_string_lossy().into_owned(),
            branch: branch.into(),
            base: "HEAD".into(),
        }
    }

    fn removal(&self, target: &Path, branch: &str, force: bool) -> RemoveWorktree {
        RemoveWorktree {
            source_workdir: self.source.to_string_lossy().into_owned(),
            path: target.to_string_lossy().into_owned(),
            branch: branch.into(),
            force,
        }
    }
}

/// Содержимое каталога с байтами файлов; `skip` пропускает первый компонент относительного пути.
fn snapshot(root: &Path, skip: &str) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, skip: &str, into: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if relative == skip {
                continue;
            }
            if path.is_dir() {
                into.insert(format!("{relative}/"), Vec::new());
                walk(root, &path, skip, into);
            } else {
                into.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut into = BTreeMap::new();
    walk(root, root, skip, &mut into);
    into
}

#[tokio::test]
async fn prepare_creates_worktree_outside_repo() {
    let fixture = Fixture::new();
    let tree_before = snapshot(&fixture.source, ".git");
    let git_before = snapshot(&fixture.source.join(".git"), "");
    let target = fixture.target("c1");
    prepare(
        &target,
        &fixture.source,
        &fixture.spec("canterlot/0190abcd"),
    )
    .await
    .unwrap();
    assert!(!target.starts_with(&fixture.source));
    assert_eq!(
        fs::read_to_string(target.join("src/a.txt")).unwrap(),
        "alpha\n"
    );
    assert_eq!(
        git(&target, &["symbolic-ref", "--short", "HEAD"]),
        "canterlot/0190abcd"
    );
    assert_eq!(
        git(&target, &["rev-parse", "HEAD"]),
        git(&fixture.source, &["rev-parse", "HEAD"])
    );
    assert_eq!(snapshot(&fixture.source, ".git"), tree_before);
    let git_after = snapshot(&fixture.source.join(".git"), "");
    for (path, bytes) in &git_before {
        if path == "HEAD" || path == "index" || path == "config" || path == "packed-refs" {
            assert_eq!(git_after.get(path), Some(bytes), "{path} changed");
        }
    }
    let added: Vec<_> = git_after
        .keys()
        .filter(|path| !git_before.contains_key(*path))
        .collect();
    assert!(
        added.iter().all(|path| path.starts_with("worktrees/")
            || path.starts_with("refs/heads/canterlot")
            || path.starts_with("logs/refs/heads/canterlot")
            || *path == "logs/"
            || *path == "logs/refs/"
            || *path == "logs/refs/heads/"
            || *path == "refs/heads/canterlot/"),
        "unexpected additions: {added:?}"
    );
    assert!(added.iter().any(|path| path.starts_with("worktrees/")));
}

#[tokio::test]
async fn prepare_is_idempotent() {
    let fixture = Fixture::new();
    let target = fixture.target("c2");
    let spec = fixture.spec("canterlot/0190abce");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("work.txt"), "in progress\n").unwrap();
    prepare(&target, &fixture.source, &spec).await.unwrap();
    assert_eq!(
        fs::read_to_string(target.join("work.txt")).unwrap(),
        "in progress\n"
    );
    let list = git(&fixture.source, &["worktree", "list", "--porcelain"]);
    assert_eq!(list.matches("worktree ").count(), 2);
}

/// Состояние, которое оставляет `git worktree add`, убитый посреди распаковки: замок
/// `initializing` в метаданных копии, часть файлов и брошенный `index.lock`.
fn interrupt_the_add(fixture: &Fixture, target: &Path) {
    let meta = fixture
        .source
        .join(".git/worktrees")
        .join(target.file_name().unwrap());
    fs::write(meta.join("locked"), "initializing\n").unwrap();
    fs::write(meta.join("index.lock"), "").unwrap();
    fs::remove_file(target.join("b.txt")).unwrap();
}

/// Опубликованную копию готовит только успешный `add`, поэтому замок `initializing` на ней
/// не доказывает, что распаковка оборвалась: так запер её владелец (или оборвался `add`
/// прежней версии). Неизвестно, чьи в ней правки, поэтому копия, её файлы и ветка остаются,
/// а запуск отказывает.
#[tokio::test]
async fn prepare_keeps_a_published_copy_locked_as_initializing() {
    let fixture = Fixture::new();
    let target = fixture.target("c2i");
    let spec = fixture.spec("canterlot/0190abc1");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("work.txt"), "uncommitted\n").unwrap();
    git(
        &fixture.source,
        &[
            "worktree",
            "lock",
            "--reason",
            "initializing",
            target.to_str().unwrap(),
        ],
    );
    git(&fixture.source, &["branch", "canterlot/0190abc1-side"]);

    let mut other = spec.clone();
    other.branch = "canterlot/0190abc1-side".into();
    for spec in [&spec, &other] {
        assert_eq!(
            prepare(&target, &fixture.source, spec).await.unwrap_err(),
            "worktree_failed"
        );
        assert_eq!(
            fs::read_to_string(target.join("work.txt")).unwrap(),
            "uncommitted\n"
        );
    }
    for branch in ["canterlot/0190abc1", "canterlot/0190abc1-side"] {
        assert!(git_ok(
            &fixture.source,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}")
            ]
        ));
    }
}

/// Копия, которую владелец запер сам, готова к работе: её замок запуску не мешает.
#[tokio::test]
async fn prepare_keeps_a_finished_copy_locked_by_the_owner() {
    let fixture = Fixture::new();
    let target = fixture.target("c2o");
    let spec = fixture.spec("canterlot/0190abc2");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("work.txt"), "in progress\n").unwrap();
    git(
        &fixture.source,
        &[
            "worktree",
            "lock",
            "--reason",
            "kept by the owner",
            target.to_str().unwrap(),
        ],
    );
    prepare(&target, &fixture.source, &spec).await.unwrap();
    assert_eq!(
        fs::read_to_string(target.join("work.txt")).unwrap(),
        "in progress\n"
    );
}

/// Каталог недоделанной копии уже удалён, а её запертые метаданные и ветка остались в
/// репозитории владельца: уборка обязана снять и их.
#[tokio::test]
async fn removing_a_lost_interrupted_copy_clears_its_locked_entry_and_branch() {
    let fixture = Fixture::new();
    let target = fixture.target("r10i");
    let spec = fixture.spec("canterlot/0190abc3");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    interrupt_the_add(&fixture, &target);
    fs::remove_dir_all(&target).unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(!done.branch_kept);
    let listed = git(&fixture.source, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("r10i"), "{listed}");
    assert!(!git_ok(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/canterlot/0190abc3"
        ]
    ));
}

#[tokio::test]
async fn prepare_refuses_a_foreign_existing_directory() {
    let fixture = Fixture::new();
    let target = fixture.target("c3");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("x"), "x").unwrap();
    let reason = prepare(
        &target,
        &fixture.source,
        &fixture.spec("canterlot/0190abcf"),
    )
    .await
    .unwrap_err();
    assert_eq!(reason, "worktree_failed");
    assert_eq!(fs::read_to_string(target.join("x")).unwrap(), "x");
    let other = Fixture::new();
    let foreign = fixture.target("c4");
    prepare(&foreign, &other.source, &other.spec("canterlot/0190abd0"))
        .await
        .unwrap();
    assert_eq!(
        prepare(
            &foreign,
            &fixture.source,
            &fixture.spec("canterlot/0190abd0")
        )
        .await
        .unwrap_err(),
        "worktree_failed"
    );
}

#[tokio::test]
async fn prepare_rejects_non_git_source() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let plain = fs::canonicalize(plain.path()).unwrap();
    let spec = WorktreeSpec {
        source_workdir: plain.to_string_lossy().into_owned(),
        branch: "canterlot/0190abd1".into(),
        base: "HEAD".into(),
    };
    let target = fixture.target("c5");
    assert_eq!(
        prepare(&target, &plain, &spec).await.unwrap_err(),
        "worktree_not_git"
    );
    assert!(!target.exists());
}

#[tokio::test]
async fn prepare_reports_unknown_base() {
    let fixture = Fixture::new();
    let mut spec = fixture.spec("canterlot/0190abd2");
    spec.base = "no-such-ref".into();
    let target = fixture.target("c6");
    assert_eq!(
        prepare(&target, &fixture.source, &spec).await.unwrap_err(),
        "worktree_base_unknown"
    );
    spec.base = "--upload-pack=x".into();
    assert_eq!(
        prepare(&target, &fixture.source, &spec).await.unwrap_err(),
        "worktree_base_unknown"
    );
    assert!(!target.exists());
    assert!(!git_ok(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/canterlot/0190abd2"
        ]
    ));
    let empty = TempDir::new().unwrap();
    let empty = fs::canonicalize(empty.path()).unwrap();
    git(&empty, &["init", "-q", "-b", "main"]);
    let spec = WorktreeSpec {
        source_workdir: empty.to_string_lossy().into_owned(),
        branch: "canterlot/0190abd3".into(),
        base: "HEAD".into(),
    };
    assert_eq!(
        prepare(&fixture.target("c7"), &empty, &spec)
            .await
            .unwrap_err(),
        "worktree_base_unknown"
    );
}

#[tokio::test]
async fn prepare_uses_the_requested_base_and_refuses_foreign_branch_names() {
    let fixture = Fixture::new();
    let first = git(&fixture.source, &["rev-parse", "HEAD"]);
    fs::write(fixture.source.join("b.txt"), "second\n").unwrap();
    git(&fixture.source, &["commit", "-q", "-am", "second"]);
    let mut spec = fixture.spec("canterlot/0190abd4");
    spec.base = first.clone();
    let target = fixture.target("c8");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    assert_eq!(git(&target, &["rev-parse", "HEAD"]), first);
    let mut main = fixture.spec("main");
    main.base = "HEAD".into();
    assert_eq!(
        prepare(&fixture.target("c9"), &fixture.source, &main)
            .await
            .unwrap_err(),
        "worktree_failed"
    );
    spec.branch = "canterlot/0190abd4".into();
    assert_eq!(
        prepare(&fixture.target("c10"), &fixture.source, &spec)
            .await
            .unwrap_err(),
        "worktree_failed",
        "an existing branch is never taken over"
    );
}

#[tokio::test]
async fn remove_refuses_dirty_without_force() {
    let fixture = Fixture::new();
    let target = fixture.target("r1");
    let spec = fixture.spec("canterlot/0190abe0");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("new.txt"), "untracked\n").unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("dirty", "dirty"));
    assert!(target.join("new.txt").exists());
    fs::remove_file(target.join("new.txt")).unwrap();
    fs::write(target.join("b.txt"), "edited\n").unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "dirty");
    assert!(target.exists());
}

#[tokio::test]
async fn remove_refuses_commits_that_only_a_detached_head_reaches() {
    let fixture = Fixture::new();
    let target = fixture.target("r-detached");
    let spec = fixture.spec("canterlot/0190abe5");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    git(&target, &["checkout", "-q", "--detach"]);
    fs::write(target.join("work.txt"), "work\n").unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-q", "-m", "on no branch"]);
    let commit = git(&target, &["rev-parse", "HEAD"]);

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("dirty", "dirty"));
    assert!(target.exists(), "the only way to reach the commit stays");
    assert!(git_ok(&fixture.source, &["cat-file", "-e", &commit]));

    let forced = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, true),
    )
    .await;
    assert_eq!(forced.outcome, "removed", "force is the explicit discard");
    assert!(!target.exists());
}

#[tokio::test]
async fn remove_takes_a_detached_head_with_nothing_of_its_own() {
    let fixture = Fixture::new();
    let target = fixture.target("r-detached-clean");
    let spec = fixture.spec("canterlot/0190abe6");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    git(&target, &["checkout", "-q", "--detach"]);
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(!target.exists());
}

#[tokio::test]
async fn remove_leaves_commits_on_the_childs_own_branch_alone() {
    let fixture = Fixture::new();
    let target = fixture.target("r-own-branch");
    let spec = fixture.spec("canterlot/0190abe7");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    git(&target, &["checkout", "-q", "-b", "feature"]);
    fs::write(target.join("work.txt"), "work\n").unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-q", "-m", "on its own branch"]);

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(!done.branch_kept);
    assert_eq!(
        git(&fixture.source, &["log", "-1", "--format=%s", "feature"]),
        "on its own branch"
    );
}

#[tokio::test]
async fn remove_force_keeps_branch_with_commits() {
    let fixture = Fixture::new();
    let target = fixture.target("r2");
    let spec = fixture.spec("canterlot/0190abe1");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("done.txt"), "done\n").unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-q", "-m", "work"]);
    fs::write(target.join("dirty.txt"), "dirty\n").unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, true),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(done.branch_kept);
    assert!(!target.exists());
    assert!(git_ok(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/canterlot/0190abe1"
        ]
    ));
    assert_eq!(
        git(
            &fixture.source,
            &["log", "-1", "--format=%s", "canterlot/0190abe1"]
        ),
        "work"
    );
}

#[tokio::test]
async fn remove_deletes_branch_without_unique_commits() {
    let fixture = Fixture::new();
    let tree_before = snapshot(&fixture.source, ".git");
    let target = fixture.target("r3");
    let spec = fixture.spec("canterlot/0190abe2");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("removed", ""));
    assert!(!done.branch_kept);
    assert!(!target.exists());
    assert!(!git_ok(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            "refs/heads/canterlot/0190abe2"
        ]
    ));
    assert_eq!(snapshot(&fixture.source, ".git"), tree_before);
    assert_eq!(
        git(&fixture.source, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[tokio::test]
async fn remove_deletes_a_branch_already_merged_elsewhere() {
    let fixture = Fixture::new();
    let target = fixture.target("r4");
    let spec = fixture.spec("canterlot/0190abe3");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("c.txt"), "c\n").unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-q", "-m", "unique"]);
    git(
        &fixture.source,
        &["merge", "-q", "--ff-only", "canterlot/0190abe3"],
    );
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(
        !done.branch_kept,
        "commits reachable from main are not unique"
    );
}

#[tokio::test]
async fn remove_reports_a_missing_copy_in_a_non_git_source_as_removed() {
    let fixture = Fixture::new();
    let plain = TempDir::new().unwrap();
    let plain = fs::canonicalize(plain.path()).unwrap();
    fs::write(plain.join("keep"), "keep").unwrap();
    let before = snapshot(&plain, "");
    let target = fixture.target("never-created");

    let done = remove(
        &fixture.root,
        &plain,
        &RemoveWorktree {
            source_workdir: plain.to_string_lossy().into_owned(),
            path: target.to_string_lossy().into_owned(),
            branch: "canterlot/0190abf1".into(),
            force: false,
        },
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("removed", ""));
    assert!(!done.branch_kept);
    assert!(!target.exists());
    assert_eq!(snapshot(&plain, ""), before);
}

#[tokio::test]
async fn remove_refuses_path_outside_root() {
    let fixture = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let outside = fs::canonicalize(elsewhere.path()).unwrap().join("wt");
    let spec = fixture.spec("canterlot/0190abe4");
    prepare(&outside, &fixture.source, &spec).await.unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&outside, &spec.branch, true),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("failed", "path_outside_root"));
    assert!(outside.join("b.txt").exists());
    let inside = fixture.target("r5");
    prepare(
        &inside,
        &fixture.source,
        &fixture.spec("canterlot/0190abe5"),
    )
    .await
    .unwrap();
    let dotdot = fixture.root.join("r5/../r5");
    let nested = fixture.root.join("r5/src");
    let link = fixture.target("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    for path in [
        dotdot,
        nested,
        link,
        fixture.root.clone(),
        PathBuf::from("/"),
        PathBuf::from("relative"),
    ] {
        let done = remove(
            &fixture.root,
            &fixture.source,
            &fixture.removal(&path, "canterlot/0190abe5", true),
        )
        .await;
        assert_eq!(done.outcome, "failed", "{path:?}");
    }
    assert!(inside.join("b.txt").exists());
    assert!(outside.join("b.txt").exists());
}

#[tokio::test]
async fn remove_refuses_foreign_branches_and_plain_directories() {
    let fixture = Fixture::new();
    let target = fixture.target("r6");
    prepare(
        &target,
        &fixture.source,
        &fixture.spec("canterlot/0190abe6"),
    )
    .await
    .unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, "main", true),
    )
    .await;
    assert_eq!(
        (done.outcome, done.detail),
        ("failed", "branch_not_allowed")
    );
    assert!(target.exists());
    let plain = fixture.target("r7");
    fs::create_dir_all(&plain).unwrap();
    fs::write(plain.join("keep"), "keep").unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&plain, "canterlot/0190abe7", true),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("failed", "not_a_worktree"));
    assert!(plain.join("keep").exists());
}

#[tokio::test]
async fn remove_is_idempotent() {
    let fixture = Fixture::new();
    let target = fixture.target("r8");
    let spec = fixture.spec("canterlot/0190abe8");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    let request = fixture.removal(&target, &spec.branch, false);
    let first = remove(&fixture.root, &fixture.source, &request).await;
    let second = remove(&fixture.root, &fixture.source, &request).await;
    assert_eq!(first.outcome, "removed");
    assert_eq!(second.outcome, "removed");
    assert!(!second.branch_kept);
    git(&fixture.source, &["worktree", "prune"]);
    // Каталог исчез сам: метаданные подчищаются, а ветка без своих коммитов уходит.
    let lost = fixture.target("r9");
    let spec = fixture.spec("canterlot/0190abe9");
    prepare(&lost, &fixture.source, &spec).await.unwrap();
    fs::remove_dir_all(&lost).unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&lost, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(!done.branch_kept);
    assert_eq!(
        git(&fixture.source, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[tokio::test]
async fn removing_a_lost_copy_leaves_foreign_stale_entries_alone() {
    let fixture = Fixture::new();
    let foreign = fixture.target("owner-own");
    git(
        &fixture.source,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "owner-branch",
            foreign.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&foreign).unwrap();
    let lost = fixture.target("r10");
    let spec = fixture.spec("canterlot/0190abea");
    prepare(&lost, &fixture.source, &spec).await.unwrap();
    fs::remove_dir_all(&lost).unwrap();
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&lost, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    let listed = git(&fixture.source, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains("owner-own"), "{listed}");
    assert!(!listed.contains("r10"), "{listed}");
}

#[tokio::test]
async fn remove_runs_no_filter_configured_by_the_repository() {
    let fixture = Fixture::new();
    let target = fixture.target("r-filter");
    let spec = fixture.spec("canterlot/0190abf0");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(
        target.join(".gitattributes"),
        "b.txt filter=evil\nsrc/a.txt filter=dot.ted\n*.md filter=long\n",
    )
    .unwrap();
    git(&target, &["add", ".gitattributes"]);
    git(&target, &["commit", "-q", "--no-verify", "-m", "attrs"]);
    let marker = fixture.root.join("filter-ran");
    let run = format!("touch {}; cat", marker.display());
    // Фильтры в общем конфиге и атрибуты в копии: так их может оставить делегат.
    git(&fixture.source, &["config", "filter.evil.clean", &run]);
    git(&fixture.source, &["config", "filter.evil.smudge", &run]);
    git(&fixture.source, &["config", "filter.dot.ted.clean", &run]);
    git(
        &fixture.source,
        &[
            "config",
            "filter.long.process",
            &format!("touch {}", marker.display()),
        ],
    );
    // Тот же размер и другое время: git status обязан пересчитать содержимое.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(target.join("b.txt"), "BETA\n").unwrap();
    fs::write(target.join("src/a.txt"), "ALPHA\n").unwrap();
    fs::write(target.join("c.md"), "new\n").unwrap();
    assert!(!marker.exists(), "the test itself ran no filter");
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!(done.outcome, "dirty");
    assert!(!marker.exists(), "git status ran a repository filter");
    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, true),
    )
    .await;
    assert_eq!(done.outcome, "removed");
    assert!(
        !marker.exists(),
        "git worktree remove ran a repository filter"
    );
}

/// Заглушка, оставшаяся от неудавшегося `git worktree remove`: git убрал метаданные копии и
/// файлы, а каталог с одним файлом `.git` остался.
fn leave_a_dead_stub(fixture: &Fixture, target: &Path) {
    let name = target.file_name().unwrap();
    for entry in fs::read_dir(target).unwrap().flatten() {
        if entry.file_name() == ".git" {
            continue;
        }
        if entry.file_type().unwrap().is_dir() {
            fs::remove_dir_all(entry.path()).unwrap();
        } else {
            fs::remove_file(entry.path()).unwrap();
        }
    }
    let worktrees = fixture.source.join(".git/worktrees");
    fs::remove_dir_all(worktrees.join(name)).unwrap();
    // Опустевший `worktrees` git удаляет вместе с последней записью.
    let _ = fs::remove_dir(worktrees);
}

fn branch_is_there(fixture: &Fixture, branch: &str) -> bool {
    git_ok(
        &fixture.source,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
}

#[tokio::test]
async fn remove_takes_a_dead_stub_and_its_merged_branch() {
    let fixture = Fixture::new();
    let target = fixture.target("s1");
    let spec = fixture.spec("canterlot/0190ac01");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    leave_a_dead_stub(&fixture, &target);
    assert!(!fixture.source.join(".git/worktrees").exists());

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("removed", ""));
    assert!(!done.branch_kept);
    assert!(!target.exists());
    assert!(!branch_is_there(&fixture, &spec.branch));
}

/// Рядом остаются чужие записи: `worktrees` на месте, а запись владельца с пропавшим каталогом
/// уборка заглушки не трогает. Ветка со своими коммитами остаётся.
#[tokio::test]
async fn removing_a_dead_stub_keeps_unique_commits_and_foreign_entries() {
    let fixture = Fixture::new();
    let foreign = fixture.target("owner-own");
    git(
        &fixture.source,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "owner-branch",
            foreign.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&foreign).unwrap();
    let target = fixture.target("s2");
    let spec = fixture.spec("canterlot/0190ac02");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::write(target.join("done.txt"), "done\n").unwrap();
    git(&target, &["add", "-A"]);
    git(&target, &["commit", "-q", "-m", "work"]);
    leave_a_dead_stub(&fixture, &target);

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("removed", ""));
    assert!(done.branch_kept);
    assert!(!target.exists());
    assert!(branch_is_there(&fixture, &spec.branch));
    let listed = git(&fixture.source, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains("owner-own"), "{listed}");
}

#[tokio::test]
async fn remove_keeps_everything_that_is_not_a_dead_stub() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    // Живая чужая копия того же репозитория: её запись существует.
    let neighbour = fixture.target("neighbour");
    prepare(
        &neighbour,
        &fixture.source,
        &fixture.spec("canterlot/0190ac03"),
    )
    .await
    .unwrap();
    git(&fixture.source, &["branch", "canterlot/0190ac04"]);

    let worktrees = fixture.source.join(".git/worktrees");
    let gone = worktrees.join("gone");
    let dead = format!("gitdir: {}\n", gone.display());
    let pointers = [
        (
            "other-repo",
            format!(
                "gitdir: {}\n",
                other.source.join(".git/worktrees/gone").display()
            ),
        ),
        (
            "live-entry",
            format!("gitdir: {}\n", worktrees.join("neighbour").display()),
        ),
        (
            "not-worktrees",
            format!("gitdir: {}\n", fixture.source.join(".git/gone").display()),
        ),
        (
            "nested",
            format!("gitdir: {}\n", worktrees.join("a/gone").display()),
        ),
        (
            "dotdot",
            format!(
                "gitdir: {}\n",
                worktrees.join("../worktrees/gone").display()
            ),
        ),
        ("relative", "gitdir: .git/worktrees/gone\n".to_owned()),
        ("no-prefix", format!("{}\n", gone.display())),
        ("two-lines", format!("{dead}more\n")),
        ("empty-file", String::new()),
    ];
    let mut cases = Vec::new();
    for (name, content) in pointers {
        let target = fixture.target(name);
        fs::create_dir(&target).unwrap();
        fs::write(target.join(".git"), content).unwrap();
        cases.push(target);
    }
    let extra_file = fixture.target("extra-file");
    fs::create_dir(&extra_file).unwrap();
    fs::write(extra_file.join(".git"), &dead).unwrap();
    fs::write(extra_file.join("work.txt"), "work\n").unwrap();
    let extra_dir = fixture.target("extra-dir");
    fs::create_dir_all(extra_dir.join("empty")).unwrap();
    fs::write(extra_dir.join(".git"), &dead).unwrap();
    let git_dir = fixture.target("git-is-a-directory");
    fs::create_dir_all(git_dir.join(".git")).unwrap();
    let git_link = fixture.target("git-is-a-link");
    let pointer = other.source.join("pointer");
    fs::write(&pointer, &dead).unwrap();
    fs::create_dir(&git_link).unwrap();
    std::os::unix::fs::symlink(&pointer, git_link.join(".git")).unwrap();
    let empty = fixture.target("empty");
    fs::create_dir(&empty).unwrap();
    cases.extend([extra_file, extra_dir, git_dir, git_link, empty]);

    for target in cases {
        let before = snapshot_names(&target);
        let done = remove(
            &fixture.root,
            &fixture.source,
            &fixture.removal(&target, "canterlot/0190ac04", true),
        )
        .await;
        // С указателем на живую запись git считает каталог копией и отказывает уже сам.
        let detail = if target.ends_with("live-entry") {
            "git_failed"
        } else {
            "not_a_worktree"
        };
        assert_eq!(
            (done.outcome, done.detail),
            ("failed", detail),
            "{target:?}"
        );
        assert_eq!(snapshot_names(&target), before, "{target:?}");
    }
    assert!(neighbour.join("b.txt").exists());
    assert!(pointer.exists());
    assert!(branch_is_there(&fixture, "canterlot/0190ac04"));
}

fn snapshot_names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    names
}

/// Ссылка на месте копии не проходит дальше проверки пути, даже если ведёт на заглушку.
#[tokio::test]
async fn remove_follows_no_symlink_to_a_dead_stub() {
    let fixture = Fixture::new();
    let elsewhere = TempDir::new().unwrap();
    let stub = fs::canonicalize(elsewhere.path()).unwrap().join("stub");
    fs::create_dir(&stub).unwrap();
    let gone = fixture.source.join(".git/worktrees/gone");
    fs::write(stub.join(".git"), format!("gitdir: {}\n", gone.display())).unwrap();
    let link = fixture.target("s-link");
    std::os::unix::fs::symlink(&stub, &link).unwrap();

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&link, "canterlot/0190ac05", true),
    )
    .await;
    assert_eq!((done.outcome, done.detail), ("failed", "path_outside_root"));
    assert!(stub.join(".git").exists());
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
}

#[derive(Clone, Default)]
struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

// Один поток: подписчик журнала действует только на своём потоке.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_removal_step_logs_the_git_status_and_stderr_on_one_line() {
    let fixture = Fixture::new();
    let target = fixture.target("l1");
    let spec = fixture.spec("canterlot/0190ad01");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    // Запертую копию git не удаляет и отвечает двумя строками.
    git(
        &fixture.source,
        &[
            "worktree",
            "lock",
            "--reason",
            "held",
            target.to_str().unwrap(),
        ],
    );
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(captured.clone())
            .with_ansi(false)
            .finish(),
    );

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;

    assert_eq!((done.outcome, done.detail), ("failed", "git_failed"));
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("kind=\"worktree_git_failed\""))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines[0];
    assert!(line.contains("step=\"worktree_remove\""), "{line}");
    assert!(line.contains("status=exit status: 128"), "{line}");
    assert!(
        line.contains("cannot remove a locked working tree"),
        "{line}"
    );
    assert!(line.contains("unlock first"), "{line}");
}

/// То, что оставляет `git worktree remove`, споткнувшийся посреди каталога: записи копии уже
/// нет, часть файлов удалена, остальные на месте.
fn leave_a_partial_copy(fixture: &Fixture, target: &Path) {
    let name = target.file_name().unwrap();
    fs::remove_dir_all(fixture.source.join(".git/worktrees").join(name)).unwrap();
    fs::remove_file(target.join("b.txt")).unwrap();
}

/// Репозиторий с исполняемым файлом и ссылкой: их остаток тоже должен узнаваться.
fn fixture_with_modes() -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let script = fixture.source.join("src/run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("a.txt", fixture.source.join("src/link")).unwrap();
    fs::write(fixture.source.join(".gitignore"), "*.log\n").unwrap();
    git(&fixture.source, &["add", "-A"]);
    git(&fixture.source, &["commit", "-q", "-m", "modes"]);
    fixture
}

#[tokio::test]
async fn remove_finishes_a_partial_copy_that_holds_only_committed_content() {
    let fixture = fixture_with_modes();
    for (name, pointer) in [("p1", false), ("p2", true)] {
        let target = fixture.target(name);
        let spec = fixture.spec(&format!("canterlot/{name}"));
        prepare(&target, &fixture.source, &spec).await.unwrap();
        leave_a_partial_copy(&fixture, &target);
        if !pointer {
            fs::remove_file(target.join(".git")).unwrap();
        }

        let done = remove(
            &fixture.root,
            &fixture.source,
            &fixture.removal(&target, &spec.branch, false),
        )
        .await;

        assert_eq!((done.outcome, done.detail), ("removed", ""), "{name}");
        assert!(!done.branch_kept, "{name}");
        assert!(!target.exists(), "{name}");
        assert!(!branch_is_there(&fixture, &spec.branch), "{name}");
    }
}

/// Git убит посреди удаления: `.git` уже стёрт, а запись копии ещё есть.
#[tokio::test]
async fn remove_finishes_a_registered_copy_that_lost_its_git_file() {
    let fixture = Fixture::new();
    let target = fixture.target("p3");
    let spec = fixture.spec("canterlot/0190ad03");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    fs::remove_file(target.join(".git")).unwrap();
    fs::remove_file(target.join("b.txt")).unwrap();

    let done = remove(
        &fixture.root,
        &fixture.source,
        &fixture.removal(&target, &spec.branch, false),
    )
    .await;

    assert_eq!((done.outcome, done.detail), ("removed", ""));
    assert!(!done.branch_kept);
    assert!(!target.exists());
    assert!(!fixture.source.join(".git/worktrees/p3").exists());
    assert!(!branch_is_there(&fixture, &spec.branch));
}

#[tokio::test]
async fn remove_keeps_a_partial_copy_with_anything_not_in_its_branch() {
    use std::os::unix::fs::PermissionsExt;
    type Damage = fn(&Fixture, &Path);
    let unregister: Damage = |fixture, target| {
        leave_a_partial_copy(fixture, target);
        fs::remove_file(target.join(".git")).unwrap();
    };
    let cases: [(&str, Damage); 8] = [
        ("modified", |_, target| {
            fs::write(target.join("src/a.txt"), "changed\n").unwrap();
        }),
        ("untracked", |_, target| {
            fs::write(target.join("src/new.txt"), "new\n").unwrap();
        }),
        ("ignored", |_, target| {
            fs::write(target.join("build.log"), "log\n").unwrap();
        }),
        ("mode", |_, target| {
            fs::set_permissions(target.join("src/a.txt"), fs::Permissions::from_mode(0o755))
                .unwrap();
        }),
        ("retargeted", |_, target| {
            fs::remove_file(target.join("src/link")).unwrap();
            std::os::unix::fs::symlink("run.sh", target.join("src/link")).unwrap();
        }),
        ("nested-repository", |_, target| {
            fs::create_dir(target.join("src/.git")).unwrap();
            fs::write(target.join("src/.git/HEAD"), "x\n").unwrap();
        }),
        ("foreign-pointer", |_, target| {
            fs::write(target.join(".git"), "gitdir: /nonexistent/worktrees/x\n").unwrap();
        }),
        // Одни пустые каталоги ничем не связаны с этой копией.
        ("empty-directories", |_, target| {
            fs::remove_dir_all(target).unwrap();
            fs::create_dir_all(target.join("src")).unwrap();
        }),
    ];
    let fixture = fixture_with_modes();
    for (name, damage) in cases {
        let target = fixture.target(name);
        let spec = fixture.spec(&format!("canterlot/{name}"));
        prepare(&target, &fixture.source, &spec).await.unwrap();
        unregister(&fixture, &target);
        damage(&fixture, &target);
        let before = snapshot_names(&target.join("src"));

        let done = remove(
            &fixture.root,
            &fixture.source,
            &fixture.removal(&target, &spec.branch, true),
        )
        .await;

        assert_eq!(
            (done.outcome, done.detail),
            ("failed", "not_a_worktree"),
            "{name}"
        );
        assert_eq!(snapshot_names(&target.join("src")), before, "{name}");
        assert!(branch_is_there(&fixture, &spec.branch), "{name}");
    }
}

/// Пока запись копии есть, в ней может лежать то, чего нет на диске: подготовленные правки,
/// коммиты отсоединённого HEAD. Замок владельца тоже держит копию.
#[tokio::test]
async fn remove_keeps_a_registered_partial_copy_whose_entry_holds_something() {
    type Damage = fn(&Fixture, &Path);
    let cases: [(&str, Damage); 4] = [
        ("staged", |_, target| {
            fs::write(target.join("src/a.txt"), "staged\n").unwrap();
            git(target, &["add", "src/a.txt"]);
            fs::write(target.join("src/a.txt"), "alpha\n").unwrap();
        }),
        ("detached", |_, target| {
            git(target, &["checkout", "-q", "--detach"]);
            git(target, &["commit", "-q", "--allow-empty", "-m", "loose"]);
        }),
        ("locked", |fixture, target| {
            git(
                &fixture.source,
                &["worktree", "lock", target.to_str().unwrap()],
            );
        }),
        ("other-branch", |_, target| {
            git(target, &["checkout", "-q", "-b", "elsewhere"]);
        }),
    ];
    let fixture = Fixture::new();
    for (name, damage) in cases {
        let target = fixture.target(name);
        let spec = fixture.spec(&format!("canterlot/{name}"));
        prepare(&target, &fixture.source, &spec).await.unwrap();
        damage(&fixture, &target);
        fs::remove_file(target.join(".git")).unwrap();

        let done = remove(
            &fixture.root,
            &fixture.source,
            &fixture.removal(&target, &spec.branch, true),
        )
        .await;

        assert_eq!(
            (done.outcome, done.detail),
            ("failed", "not_a_worktree"),
            "{name}"
        );
        assert!(target.join("src/a.txt").exists(), "{name}");
        assert!(
            fixture.source.join(".git/worktrees").join(name).exists(),
            "{name}"
        );
    }
}

/// Настоящий частичный отказ git: из каталога без права записи файл не удалить.
#[tokio::test]
async fn a_removal_that_git_left_halfway_succeeds_once_the_obstacle_is_gone() {
    use std::os::unix::fs::PermissionsExt;
    // Суперпользователю права не помеха: частичного отказа не вызвать.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let fixture = Fixture::new();
    let target = fixture.target("p4");
    let spec = fixture.spec("canterlot/0190ad04");
    prepare(&target, &fixture.source, &spec).await.unwrap();
    let blocked = target.join("src");
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o500)).unwrap();
    let removal = fixture.removal(&target, &spec.branch, false);

    let first = remove(&fixture.root, &fixture.source, &removal).await;
    let still_blocked = remove(&fixture.root, &fixture.source, &removal).await;
    let kept = blocked.join("a.txt").exists();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    let last = remove(&fixture.root, &fixture.source, &removal).await;

    assert_eq!((first.outcome, first.detail), ("failed", "git_failed"));
    assert_eq!(still_blocked.outcome, "failed");
    assert!(kept);
    assert_eq!((last.outcome, last.detail), ("removed", ""));
    assert!(!target.exists());
    assert!(!branch_is_there(&fixture, &spec.branch));
}
