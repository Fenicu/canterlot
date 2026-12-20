use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

use canterlot_proto::worker::v1::GitFacts;
use canterlot_worker::supervisor::git_facts::{self, DEADLINE};
use tempfile::TempDir;

pub(super) struct Repo {
    _profile: TempDir,
    root: PathBuf,
    git: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub mode: String,
    pub kind: String,
    pub oid: String,
}

impl Repo {
    pub fn new() -> Self {
        let profile = tempfile::tempdir().expect("temporary Git profile");
        let root = profile.path().join("repo");
        fs::create_dir(&root).expect("create synthetic repository");
        let git = profile.path().join("isolated-git");
        // Сборщик запускает настоящий Git с тем же изолированным профилем, что и фикстура.
        fs::write(
            &git,
            r#"#!/bin/sh
exec env -i PATH="$PATH" HOME="${0%/*}" XDG_CONFIG_HOME="${0%/*}" \
    LC_ALL=C GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_ALLOW_PROTOCOL= \
    GIT_AUTHOR_DATE=2000-01-01T00:00:00Z GIT_COMMITTER_DATE=2000-01-01T00:00:00Z \
    GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0 git "$@"
"#,
        )
        .expect("write Git launcher");
        fs::set_permissions(&git, fs::Permissions::from_mode(0o700))
            .expect("make Git launcher executable");

        let repo = Self {
            _profile: profile,
            root,
            git,
        };
        repo.git(&["init", "--quiet", "--initial-branch=main", "--template="]);
        for (key, value) in [
            ("user.name", "Fixture Author"),
            ("user.email", "fixture@example.invalid"),
            ("core.autocrlf", "false"),
            ("core.filemode", "true"),
            ("core.symlinks", "true"),
        ] {
            repo.git(&["config", "--local", key, value]);
        }
        repo
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub fn git(&self, args: &[&str]) -> String {
        let output = Command::new(&self.git)
            .args(args)
            .current_dir(&self.root)
            .output()
            .unwrap_or_else(|error| panic!("run git {args:?}: {error}"));
        assert!(
            output.status.success(),
            "git {args:?} exited {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("UTF-8 Git fixture output")
    }

    pub fn write(&self, path: &str, content: &str) {
        fs::write(self.path(path), content).expect("write fixture file");
    }

    pub fn commit(&self, subject: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", subject]);
        self.resolve("HEAD")
    }

    pub fn resolve(&self, revision: &str) -> String {
        self.git(&["rev-parse", "--verify", revision])
            .trim_end()
            .to_owned()
    }

    pub fn tree(&self, commit: &str) -> String {
        self.resolve(&format!("{commit}^{{tree}}"))
    }

    pub fn assert_parents(&self, commit: &str, expected: &[&str]) {
        let parent_line = self.git(&["show", "-s", "--format=%P", commit]);
        let parents: Vec<_> = parent_line.split_whitespace().collect();
        assert_eq!(parents, expected, "parents of {commit}");
    }

    pub fn entry(&self, revision: &str, path: &str) -> Option<Entry> {
        let entry = self.git(&["ls-tree", revision, "--", path]);
        if entry.is_empty() {
            return None;
        }
        let (fields, name) = entry.trim_end().split_once('\t').expect("tree entry");
        assert_eq!(name, path);
        let fields: Vec<_> = fields.split_whitespace().collect();
        assert_eq!(fields.len(), 3, "tree metadata for {revision}:{path}");
        Some(Entry {
            mode: fields[0].to_owned(),
            kind: fields[1].to_owned(),
            oid: fields[2].to_owned(),
        })
    }

    pub fn assert_blob(&self, revision: &str, path: &str, expected: &str) {
        assert_eq!(
            self.git(&["cat-file", "blob", &format!("{revision}:{path}")]),
            expected,
            "content of {revision}:{path}"
        );
    }

    pub async fn facts(&self, before: &str, after: &str, branches: &[&str]) -> GitFacts {
        let branches = branches
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>();
        let facts = git_facts::collect_with(
            self.git.as_os_str(),
            &self.root,
            Some(before),
            &branches,
            DEADLINE,
        )
        .await;
        assert!(facts.available, "worker did not read Git at {after}");
        assert!(!facts.dirty, "fixture should be clean at {after}");
        assert!(!facts.truncated, "incomplete Git facts at {after}");
        assert_eq!(facts.head_before, before);
        assert_eq!(facts.head_after, after);
        facts
    }
}

pub(super) fn assert_changes(facts: &GitFacts, commits: &[&str], paths: &[(&str, &str)]) {
    let mut actual_commits: Vec<_> = facts
        .commits
        .iter()
        .map(|commit| commit.sha.as_str())
        .collect();
    let mut expected_commits = commits.to_vec();
    actual_commits.sort_unstable();
    expected_commits.sort_unstable();
    assert_eq!(
        actual_commits, expected_commits,
        "commits ending at {}",
        facts.head_after
    );

    let mut actual_paths: Vec<_> = facts
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.status.as_str()))
        .collect();
    actual_paths.sort_unstable();
    assert_eq!(
        actual_paths, paths,
        "paths reported at {}",
        facts.head_after
    );
}

pub(super) fn assert_probes(facts: &GitFacts, expected: &[(&str, &str, u32, bool)]) {
    let probes: Vec<_> = facts
        .merges
        .iter()
        .map(|probe| {
            (
                probe.branch.as_str(),
                probe.tip.as_str(),
                probe.unmerged,
                probe.missing,
            )
        })
        .collect();
    assert_eq!(probes, expected, "branch probes at {}", facts.head_after);
}
