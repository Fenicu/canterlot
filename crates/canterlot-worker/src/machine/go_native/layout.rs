//! Один выбор фактических ресурсов для наблюдателя, запуска и сопровождения.

use super::*;
use crate::{
    adapter::opencode::{
        instructions,
        process::{self, DataLayout},
    },
    config::valid_go_root,
};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Layout {
    #[default]
    Home,
    Worker {
        config: PathBuf,
        owner: PathBuf,
    },
    PiAgent,
}

pub(crate) type Resolved = BTreeMap<String, (PathBuf, Layout)>;

pub(crate) fn resolved_profiles(config: &WorkerConfig) -> Resolved {
    let worker = config.go_profiles.values().any(|p| p.opencode_worker_data);
    let home = worker
        .then(|| std::env::var_os("HOME").map(PathBuf::from))
        .flatten();
    config
        .go_profiles
        .iter()
        .filter_map(|(name, profile)| {
            let harness = profile.harness()?;
            let (root, layout) = if profile.opencode_worker_data {
                let cfg = config.opencode.as_ref()?;
                let data = DataLayout::for_worker(cfg, &config.data_dir);
                let parent: Vec<_> = std::env::vars_os().collect();
                let config = instructions::owner_dir(None, &parent)?;
                let owner = instructions::owner_dir(cfg.owner_config.as_deref(), &parent)?;
                if !valid_go_root(&config) || !valid_go_root(&owner) {
                    return None;
                }
                (data.root().to_owned(), Layout::Worker { config, owner })
            } else {
                let root = profile.root_path()?.to_owned();
                let layout = if harness == "pi" && home.as_ref() == Some(&root) {
                    Layout::PiAgent
                } else {
                    Layout::Home
                };
                (root, layout)
            };
            valid_go_root(&root).then_some((name.clone(), (root, layout)))
        })
        .collect()
}

fn resources(profiles: &Resolved) -> Vec<(String, PathBuf)> {
    let mut paths = Vec::new();
    for (name, (root, layout)) in profiles {
        let mut add = |path| paths.push((name.clone(), path));
        match layout {
            Layout::Home => add(root.clone()),
            Layout::PiAgent => {
                add(root.join(".pi"));
                add(root.join(PI_PROBE_DIR));
            }
            Layout::Worker { config, owner } => {
                add(root.clone());
                add(config.clone());
                if owner != config {
                    add(owner.clone());
                }
            }
        }
    }
    paths
}

pub(crate) fn layout_conflicts(profiles: &Resolved) -> BTreeSet<String> {
    let mut conflicts = lexical_root_conflicts(&resources(profiles));
    // Совпадение HOME допустимо только для пары с данными воркера.
    let homes = profiles
        .iter()
        .filter(|(_, (_, layout))| !layout.worker())
        .map(|(name, (root, _))| (name.clone(), root.clone()))
        .collect::<Vec<_>>();
    conflicts.extend(lexical_root_conflicts(&homes));
    conflicts
}

pub(crate) fn layout_anchor(profiles: &Resolved) -> Option<PathBuf> {
    common_root_anchor(
        &resources(profiles)
            .into_iter()
            .map(|(_, path)| path)
            .collect::<Vec<_>>(),
    )
}

impl Layout {
    pub(crate) fn worker(&self) -> bool {
        matches!(self, Self::Worker { .. })
    }

    pub(crate) fn check_worker(&self, config: &WorkerConfig, root: &Path) -> bool {
        if !self.worker() {
            return true;
        }
        config.opencode.as_ref().is_some_and(|cfg| {
            let layout = DataLayout::for_worker(cfg, &config.data_dir);
            layout.root() == root
                && process::check_root(&layout, cfg, &std::env::vars_os().collect::<Vec<_>>())
                    .is_ok()
        })
    }

    pub(crate) fn policy(
        &self,
        harness: &str,
        root: &Path,
        anchor: &Path,
        expected: Option<(u64, u64)>,
    ) -> RootPolicy {
        match self {
            Self::Home => check_root_policy(harness, root, anchor, expected),
            Self::Worker { config, owner } => {
                let mut policy = check_root_policy("worker", root, anchor, expected);
                policy.valid = policy.valid
                    && check_root_policy("worker-config", config, anchor, None).valid
                    && (config == owner
                        || check_root_policy("worker-config", owner, anchor, None).valid)
                    && matches!(
                        observe_primary_database("worker", root),
                        Ok(Some(PrimaryDatabaseIdentity::Present { .. }))
                    );
                policy
            }
            Self::PiAgent => {
                let mut policy =
                    check_root_policy("pi-agent", &root.join(".pi/agent"), anchor, expected);
                policy.valid = policy.valid && validate_nested_paths("pi", root);
                policy
            }
        }
    }

    pub(crate) fn database(
        &self,
        harness: &str,
        root: &Path,
    ) -> Result<Option<PrimaryDatabaseIdentity>, PrimaryDatabaseError> {
        observe_primary_database(if self.worker() { "worker" } else { harness }, root)
    }

    pub(crate) fn evidence(
        &self,
        harness: &str,
        root: &Path,
        database: Option<PrimaryDatabaseIdentity>,
    ) -> (LoginEvidence, LoginEvidence) {
        let mut raw = match self {
            Self::Home => return evidence_with_database(harness, root, database),
            Self::PiAgent => login_evidence_with_database("pi", root, database),
            Self::Worker { config, owner } => {
                let mut raw = login_evidence_with_database("worker", root, database);
                raw.entries
                    .extend(login_evidence("worker-config", config).entries);
                if config != owner {
                    raw.entries
                        .extend(login_evidence("worker-config", owner).entries);
                }
                raw
            }
        };
        // Число подкаталогов общего HOME и рабочих каталогов OpenCode
        // меняется при создании проектов и кешей. Сохраняем inode и права,
        // а у файлов входа по-прежнему проверяем число жёстких ссылок.
        for entry in &mut raw.entries {
            if entry.kind == 2 && (self.worker() || entry.path == root) {
                entry.nlink = 0;
            }
        }
        (
            raw.clone().without_probe_volatile(),
            raw.without_volatile_size_time(),
        )
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LayoutPin {
    layout: Layout,
    pub(super) revision: String,
    evidence: LoginEvidence,
}

impl LayoutPin {
    pub(crate) fn observe(
        layout: &Layout,
        revision: &str,
        harness: &str,
        root: &Path,
    ) -> Option<Self> {
        if *layout == Layout::Home {
            return None;
        }
        let database = layout.database(harness, root).ok()?;
        let (_, evidence) = layout.evidence(harness, root, database);
        Some(Self {
            layout: layout.clone(),
            revision: revision.to_owned(),
            evidence,
        })
    }
}

impl NativeProfile {
    pub(crate) fn checked(&self, anchor: &Path) -> bool {
        self.usable
            && self.root_identity.is_some()
            && self
                .layout
                .policy(&self.harness, &self.root, anchor, self.root_identity)
                .valid
            && self.pin
                == LayoutPin::observe(&self.layout, &self.revision, &self.harness, &self.root)
    }
}
