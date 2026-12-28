use super::*;
use std::{os::unix::fs::PermissionsExt as _, sync::Mutex};

#[derive(Clone)]
struct FakeDir {
    path: String,
}

struct FakeFs {
    nodes: BTreeMap<String, NodeMeta>,
    calls: Mutex<Vec<String>>,
}

impl FakeFs {
    fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "/".into(),
            NodeMeta {
                kind: NodeKind::Directory,
                uid: current_uid(),
                mode: 0o755,
                dev: 1,
                ino: 1,
                nlink: 2,
                mnt_id: Some(10),
            },
        );
        Self {
            nodes,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn dir(&mut self, path: &str, mode: u32, mnt_id: Option<u64>, ino: u64) {
        self.nodes.insert(
            path.into(),
            NodeMeta {
                kind: NodeKind::Directory,
                uid: current_uid(),
                mode,
                dev: 1,
                ino,
                nlink: 2,
                mnt_id,
            },
        );
    }

    fn file(&mut self, path: &str, nlink: u64, mnt_id: Option<u64>, ino: u64) {
        self.nodes.insert(
            path.into(),
            NodeMeta {
                kind: NodeKind::File,
                uid: current_uid(),
                mode: 0o600,
                dev: 1,
                ino,
                nlink,
                mnt_id,
            },
        );
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl PolicyFs for FakeFs {
    type Dir = FakeDir;

    fn root(&self) -> Result<(Self::Dir, NodeMeta), ()> {
        self.calls.lock().unwrap().push("/".into());
        let meta = *self.nodes.get("/").ok_or(())?;
        Ok((FakeDir { path: "/".into() }, meta))
    }

    fn open_dir(
        &self,
        parent: &Self::Dir,
        name: &str,
    ) -> Result<Option<(Self::Dir, NodeMeta)>, ()> {
        let path = if parent.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.path)
        };
        self.calls.lock().unwrap().push(path.clone());
        Ok(self
            .nodes
            .get(&path)
            .copied()
            .map(|meta| (FakeDir { path }, meta)))
    }

    fn lookup(&self, parent: &Self::Dir, name: &str) -> Result<Option<NodeMeta>, ()> {
        let path = if parent.path == "/" {
            format!("/{name}")
        } else {
            format!("{}/{name}", parent.path)
        };
        self.calls.lock().unwrap().push(path.clone());
        Ok(self.nodes.get(&path).copied())
    }
}

fn valid_pi_tree() -> FakeFs {
    let mut fs = FakeFs::new();
    fs.dir("/anchor", 0o755, Some(10), 2);
    fs.dir("/anchor/root", 0o700, Some(10), 3);
    fs.dir("/anchor/root/.pi", 0o755, Some(10), 4);
    fs.dir("/anchor/root/.pi/agent", 0o755, Some(10), 5);
    fs.file("/anchor/root/.pi/agent/auth.json", 1, Some(10), 6);
    fs
}

fn check(fs: &FakeFs, private_root: bool) -> RootPolicy {
    check_policy_with(
        fs,
        "pi",
        Path::new("/anchor/root"),
        Path::new("/anchor"),
        None,
        private_root,
    )
}

#[test]
fn synthetic_mount_and_metadata_boundaries_reject_unverified_or_crossed_paths() {
    let fs = valid_pi_tree();
    assert!(check(&fs, true).valid);
    assert_eq!(check(&fs, true).binding, Some((1, 3)));

    let mut crossed_root = valid_pi_tree();
    crossed_root.dir("/anchor/root", 0o700, Some(20), 3);
    assert!(!check(&crossed_root, true).valid);

    let mut crossed_nested = valid_pi_tree();
    crossed_nested.dir("/anchor/root/.pi/agent", 0o755, Some(20), 5);
    let policy = check(&crossed_nested, true);
    assert!(!policy.valid);
    assert_eq!(policy.binding, Some((1, 3)));

    let mut crossed_file = valid_pi_tree();
    crossed_file.file("/anchor/root/.pi/agent/auth.json", 1, Some(20), 6);
    assert!(!check(&crossed_file, true).valid);

    let mut missing_root_mnt = valid_pi_tree();
    missing_root_mnt.dir("/anchor/root", 0o700, None, 3);
    assert!(!check(&missing_root_mnt, true).valid);

    let mut missing_file_mnt = valid_pi_tree();
    missing_file_mnt.file("/anchor/root/.pi/agent/auth.json", 1, None, 6);
    assert!(!check(&missing_file_mnt, true).valid);

    let mut hardlinked = valid_pi_tree();
    hardlinked.file("/anchor/root/.pi/agent/auth.json", 2, Some(10), 6);
    assert!(!check(&hardlinked, true).valid);

    let mut permissive = valid_pi_tree();
    permissive.dir("/anchor/root", 0o755, Some(10), 3);
    assert!(!check(&permissive, true).valid);
    assert!(
        check(&permissive, false).valid,
        "the nested-path helper keeps its historical root-mode split"
    );

    let mut replaced = valid_pi_tree();
    replaced.nodes.insert(
        "/anchor/root".into(),
        NodeMeta {
            kind: NodeKind::Symlink,
            uid: current_uid(),
            mode: 0o777,
            dev: 1,
            ino: 3,
            nlink: 1,
            mnt_id: Some(10),
        },
    );
    assert!(!check(&replaced, true).valid);
    assert!(
        replaced
            .calls()
            .iter()
            .all(|path| !path.contains(".pi") && !path.contains("auth")),
        "a replaced root is rejected before observing any nested path"
    );
}

#[test]
fn duplicate_and_ancestor_roots_are_rejected_lexically_before_observation() {
    let roots = vec![
        ("main".to_owned(), PathBuf::from("/srv/one")),
        ("nested".to_owned(), PathBuf::from("/srv/one/child")),
        ("copy".to_owned(), PathBuf::from("/srv/one")),
        ("sibling".to_owned(), PathBuf::from("/srv/two")),
    ];
    let conflicts = lexical_root_conflicts(&roots);
    assert!(conflicts.contains("main"));
    assert!(conflicts.contains("nested"));
    assert!(conflicts.contains("copy"));
    assert!(!conflicts.contains("sibling"));
}

#[test]
fn common_anchor_is_the_parent_for_one_root_and_the_shared_prefix_otherwise() {
    assert_eq!(
        common_root_anchor(&[PathBuf::from("/srv/go/main")]),
        Some(PathBuf::from("/srv/go"))
    );
    assert_eq!(
        common_root_anchor(&[
            PathBuf::from("/srv/go/main"),
            PathBuf::from("/srv/go/secondary"),
        ]),
        Some(PathBuf::from("/srv/go"))
    );
    assert_eq!(
        common_root_anchor(&[PathBuf::from("/srv/a"), PathBuf::from("/mnt/b")]),
        Some(PathBuf::from("/"))
    );
}
#[test]
fn observed_fixed_paths_are_all_policy_checked() {
    for harness in ["opencode", "pi"] {
        let (dirs, files) = harness_paths(harness).expect("known harness");
        let checked: BTreeSet<&str> = dirs.iter().chain(files.iter()).copied().collect();
        for observed in known_evidence_paths(harness) {
            assert!(
                checked.contains(observed),
                "{harness} observes fixed path {observed} without policy check"
            );
        }
    }
}

struct FixedFence(bool);

impl IdentityCommitFence for FixedFence {
    fn commit_staged(&self, staged: &Path, target: &Path) -> io::Result<bool> {
        if !self.0 {
            return Ok(false);
        }
        fs::rename(staged, target)?;
        Ok(true)
    }
}

#[test]
fn identity_merge_stages_then_fences_atomic_commit() {
    let base = tempfile::tempdir().unwrap();
    let data = base.path().join("data");
    fs::create_dir(&data).unwrap();
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
    let root = base.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
    let seen_ref = std::sync::Arc::clone(&seen);
    let data_for_hook = data.clone();
    let hook: IdentityStageHook = std::sync::Arc::new(move |staged, _live| {
        seen_ref.lock().unwrap().push((
            staged.exists(),
            data_for_hook.join(STORE_FILE).exists(),
            staged.to_path_buf(),
        ));
    });
    let input = ProfileIdentityInput {
        layout: &Layout::Home,
        data_dir: &data,
        profile_name: "main",
        harness: "opencode",
        root: &root,
        revision: "00000000-0000-0000-0000-000000000011",
        usage_source: "main",
        binding: Some((1, 2)),
        stage_hook: Some(hook.clone()),
    };
    let live = || true;
    assert_eq!(
        merge_profile_identity(&input, &FixedFence(false), &live),
        Ok(None)
    );
    assert!(!data.join(STORE_FILE).exists());
    let observations = seen.lock().unwrap().clone();
    assert_eq!(observations.len(), 1);
    assert!(
        observations[0].0,
        "staged file exists during held preparation"
    );
    assert!(!observations[0].1, "target is still absent before fence");
    assert!(
        !observations[0].2.exists(),
        "rejected staged write is removed"
    );
    let committed = merge_profile_identity(&input, &FixedFence(true), &live).unwrap();
    assert!(committed.is_some());
    assert!(data.join(STORE_FILE).is_file());
    assert_eq!(seen.lock().unwrap().len(), 2);
}
