use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use canterlot_proto::worker::v1::{GitFacts, WorktreeSpec};
use canterlot_worker::{supervisor::git_facts, worktree::prepare};
use tempfile::TempDir;

pub(super) const SOURCE_BRANCH: &str = "canterlot/source";
pub(super) const SOURCE: &str = "refs/heads/canterlot/source";
pub(super) const TARGET_BRANCH: &str = "canterlot/destination";
pub(super) const TARGET: &str = "refs/heads/canterlot/destination";

pub(super) async fn isolated(case: &str, body: impl AsyncFnOnce(&Path)) {
    const PROFILE: &str = "CANTERLOT_K2_FIXTURE_PROFILE";
    let completion = format!("fixture completed {case}");
    if let Some(profile) = env::var_os(PROFILE) {
        body(Path::new(&profile)).await;
        println!("{completion}");
        return;
    }

    // prepare запускает Git в окружении процесса, поэтому изоляция одной команды не годится.
    let profile = TempDir::new().unwrap();
    let path = profile.path().canonicalize().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", case, "--nocapture"])
        .current_dir(&path)
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env(PROFILE, &path)
        .env("HOME", &path)
        .env("XDG_CONFIG_HOME", &path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CEILING_DIRECTORIES", &path)
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.lines().any(|line| line == completion),
        "isolated {case} failed with {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    print!("{stdout}");
}

pub(super) fn git_output(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_output(dir, args);
    assert!(
        output.status.success(),
        "git {args:?} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim_end().into()
}

pub(super) fn commit_file(dir: &Path, name: &str, content: &str, message: &str) -> String {
    fs::write(dir.join(name), content).unwrap();
    git(dir, &["add", "--", name]);
    git(dir, &["commit", "-qm", message]);
    git(dir, &["rev-parse", "HEAD"])
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Checkout {
    head: String,
    index: Vec<u8>,
    files: BTreeMap<PathBuf, Vec<u8>>,
    state: BTreeMap<PathBuf, Vec<u8>>,
}

impl Checkout {
    fn read(path: &Path) -> Self {
        fn files_at(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".git" {
                    continue;
                }
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    files_at(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().into(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }

        let git_dir = PathBuf::from(git(path, &["rev-parse", "--absolute-git-dir"]));
        let mut files = BTreeMap::new();
        files_at(path, path, &mut files);
        let mut state = BTreeMap::new();
        for name in [
            "ORIG_HEAD",
            "MERGE_HEAD",
            "MERGE_MSG",
            "MERGE_MODE",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
        ] {
            let path = git_dir.join(name);
            if path.is_file() {
                state.insert(name.into(), fs::read(path).unwrap());
            } else if path.is_dir() {
                state.insert(name.into(), Vec::new());
                files_at(&git_dir, &path, &mut state);
            }
        }
        Self {
            head: fs::read_to_string(git_dir.join("HEAD")).unwrap(),
            index: fs::read(git_dir.join("index")).unwrap(),
            files,
            state,
        }
    }
}

pub(super) struct Fixture {
    pub repo: PathBuf,
    pub source: PathBuf,
    pub sibling: PathBuf,
    pub base: String,
    pub accepted: String,
}

impl Fixture {
    pub(super) async fn new(profile: &Path, name: &str) -> Self {
        let root = profile.join(name);
        let repo = root.join("primary");
        let source = root.join("source");
        let sibling = root.join("sibling");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "--template=", "-b", "main"]);
        let base = commit_file(&repo, "shared.txt", "common\n", "base");
        let primary = Checkout::read(&repo);

        for (path, branch) in [(&source, SOURCE_BRANCH), (&sibling, "canterlot/sibling")] {
            prepare(
                path,
                &repo,
                &WorktreeSpec {
                    source_workdir: repo.to_str().unwrap().into(),
                    branch: branch.into(),
                    base: base.clone(),
                },
            )
            .await
            .expect("worker prepares a linked worktree from the exact base");
            assert_eq!(git(path, &["rev-parse", "HEAD"]), base);
            assert_eq!(
                git(path, &["symbolic-ref", "HEAD"]),
                format!("refs/heads/{branch}")
            );
            assert_eq!(
                git(
                    path,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"]
                ),
                git(&repo, &["rev-parse", "--absolute-git-dir"])
            );
        }
        assert_eq!(Checkout::read(&repo), primary);
        assert!(git(&repo, &["remote"]).is_empty());

        fs::write(sibling.join("shared.txt"), "staged in sibling\n").unwrap();
        git(&sibling, &["add", "--", "shared.txt"]);
        fs::write(sibling.join("shared.txt"), "unstaged in sibling\n").unwrap();
        fs::write(sibling.join("private.txt"), "untracked in sibling\n").unwrap();
        let accepted = commit_file(&source, "change.txt", "accepted\n", "accepted source");
        git(&repo, &["branch", TARGET_BRANCH, &base]);

        let facts = git_facts::collect(&source, Some(&base), &[]).await;
        assert!(
            facts.available && !facts.dirty && !facts.truncated,
            "{facts:?}"
        );
        assert_eq!(facts.head_before, base);
        assert_eq!(facts.head_after, accepted);
        assert_eq!(facts.commits.len(), 1);
        assert_eq!(facts.commits[0].sha, accepted);
        assert_eq!(facts.files.len(), 1);
        assert_eq!(facts.files[0].path, "change.txt");
        assert_eq!(facts.files[0].status, "A");
        println!("worker control {name}: prepared source and sibling; B={base} S={accepted}");
        Self {
            repo,
            source,
            sibling,
            base,
            accepted,
        }
    }

    pub(super) async fn facts(&self) -> GitFacts {
        let facts = git_facts::collect(
            &self.repo,
            None,
            &[SOURCE_BRANCH.into(), TARGET_BRANCH.into()],
        )
        .await;
        assert!(
            facts.available && !facts.truncated && !facts.dirty,
            "{facts:?}"
        );
        assert_eq!(facts.head_after, self.base);
        assert_eq!(facts.merges.len(), 2);
        for (probe, (name, reference)) in facts
            .merges
            .iter()
            .zip([(SOURCE_BRANCH, SOURCE), (TARGET_BRANCH, TARGET)])
        {
            assert_eq!(probe.branch, name);
            assert!(!probe.missing);
            assert_eq!(probe.tip, self.tip(reference));
        }
        facts
    }

    pub(super) fn tip(&self, revision: &str) -> String {
        git(&self.repo, &["rev-parse", "--verify", revision])
    }

    pub(super) fn refs(&self) -> BTreeMap<String, String> {
        git(
            &self.repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (name.into(), oid.into())
        })
        .collect()
    }

    pub(super) fn registrations(&self) -> String {
        git(&self.repo, &["worktree", "list", "--porcelain"])
    }

    pub(super) fn assert_occupied(&self, occupied: bool) {
        assert_eq!(
            self.registrations()
                .lines()
                .any(|line| line.strip_prefix("branch ") == Some(TARGET)),
            occupied,
            "{TARGET} occupancy"
        );
    }

    pub(super) fn checkouts(&self, extra: &[&Path]) -> Vec<Checkout> {
        [self.repo.as_path(), &self.source, &self.sibling]
            .into_iter()
            .chain(extra.iter().copied())
            .map(Checkout::read)
            .collect()
    }

    pub(super) fn target_checkout(&self, detach: bool) -> PathBuf {
        let path = self.repo.with_file_name("destination");
        let mut args = vec!["worktree", "add", "-q"];
        if detach {
            args.push("--detach");
        }
        args.extend([path.to_str().unwrap(), TARGET_BRANCH]);
        git(&self.repo, &args);
        self.assert_occupied(!detach);
        path
    }

    pub(super) fn assert_only_target_changed(
        &self,
        mut refs: BTreeMap<String, String>,
        old: &str,
        new: &str,
    ) {
        assert_eq!(refs.insert(TARGET.into(), new.into()).as_deref(), Some(old));
        assert_eq!(self.refs(), refs);
        println!("only {TARGET} moved T={old} C={new}; refs={refs:?}");
    }
}
