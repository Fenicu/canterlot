//! Нативный каталог подготовленных локальных профилей Go: локальная личность
//! профиля, безопасная проверка корней, наблюдение метаданных входа и снимок
//! для отдельного поля `MachineReport.go_native_catalog`.
//!
//! Ключи опроса, пути и содержимое входа здесь не читаются. Наружу уходят
//! только публичные имена, харнесс, непрозрачная личность с явной ревизией,
//! ссылка на учётную запись источника и доказанный каталог моделей.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use canterlot_proto::go_native_catalog::{
    MAX_ENTRIES, SCHEMA_VERSION, valid_entry, valid_native_catalog,
};
use canterlot_proto::worker::v1::{
    GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry,
};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{config::WorkerConfig, machine::go_discovery::CatalogEvidence};

/// Файл устойчивых локальных личностей подготовленных профилей в данных воркера.
pub const STORE_FILE: &str = "go-native-profiles.json";
/// Каталог замков отдельных подготовленных профилей.
pub const LEASES_DIR: &str = "go-native-leases";
/// Каталог отдельных рабочих и временных каталогов проб.
pub const WORK_DIR: &str = "go-native-work";
/// Служебный каталог одноразовых агентских каталогов Pi внутри выбранного корня.
pub const PI_PROBE_DIR: &str = ".canterlot-go-probes";
/// Как часто проверяются метаданные входа и моделей без чтения содержимого.
pub const METADATA_WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// Верхняя граница числа непосредственных записей корня в наблюдении метаданных.
const MAX_WATCH_CHILDREN: usize = 128;
const STORE_VERSION: u32 = 1;

/// Один подготовленный профиль после сверки с локальным устойчивым состоянием.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeProfile {
    pub profile_name: String,
    pub harness: String,
    pub root: PathBuf,
    pub revision: String,
    pub usage_source: String,
    pub native_profile_id: String,
    pub root_dev: Option<u64>,
    pub root_ino: Option<u64>,
    pub usable: bool,
}

impl fmt::Debug for NativeProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Путь корня остаётся локальным и не попадает в диагностику.
        f.debug_struct("NativeProfile")
            .field("profile_name", &self.profile_name)
            .field("harness", &self.harness)
            .field("native_profile_id", &self.native_profile_id)
            .field("usable", &self.usable)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RootBinding {
    dev: u64,
    ino: u64,
}

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Проверка реального изолированного корня: каталог, не ссылка, владелец —
/// текущий пользователь, без доступа группы и остальных, без символьного
/// алиаса в пути. Возвращает устойчивую локальную примету замены корня.
fn inspect_root(root: &Path) -> Option<RootBinding> {
    let meta = fs::symlink_metadata(root).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != current_uid() {
        return None;
    }
    if meta.mode() & 0o077 != 0 {
        return None;
    }
    let canonical = fs::canonicalize(root).ok()?;
    if canonical != root {
        return None;
    }
    Some(RootBinding {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn safe_nested_path(root: &Path, relative: &str, expect_dir: bool) -> bool {
    let mut current = root.to_path_buf();
    let components: Vec<_> = Path::new(relative).components().collect();
    if components.is_empty() {
        return false;
    }
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        };
        if meta.file_type().is_symlink() || meta.uid() != current_uid() {
            return false;
        }
        let want_dir = index + 1 < components.len() || expect_dir;
        if want_dir {
            if !meta.is_dir() {
                return false;
            }
        } else if !meta.is_file() {
            return false;
        }
        if fs::canonicalize(&current).ok().as_deref() != Some(current.as_path()) {
            return false;
        }
    }
    true
}

/// Политика вложенных путей, которые получают XDG-корни и вход харнесса:
/// существующие компоненты обязаны принадлежать воркеру, не быть ссылками и
/// не выходить из выбранного корня. Отсутствующие пути не создаются.
pub fn validate_nested_paths(harness: &str, root: &Path) -> bool {
    let dirs: &[&str] = match harness {
        "opencode" => &[
            ".config",
            ".local",
            ".local/share",
            ".local/state",
            ".local/share/opencode",
            ".cache",
        ],
        "pi" => &[".pi", ".pi/agent", PI_PROBE_DIR],
        _ => return false,
    };
    let files: &[&str] = match harness {
        "opencode" => &[
            ".config/opencode/opencode.json",
            ".config/opencode/opencode.jsonc",
            ".local/share/opencode/auth.json",
            ".local/share/opencode/opencode.db",
            ".local/share/opencode/opencode.db-wal",
            ".local/share/opencode/opencode.db-shm",
        ],
        "pi" => &[
            ".pi/agent/auth.json",
            ".pi/agent/models.json",
            ".pi/agent/settings.json",
            ".pi/agent/trust.json",
        ],
        _ => return false,
    };
    dirs.iter().all(|path| safe_nested_path(root, path, true))
        && files.iter().all(|path| safe_nested_path(root, path, false))
}

/// Проверка одного профиля без контекста соседей: владелец, права, отсутствие
/// ссылок, совпадение сохранённой личности корня и политика вложенных путей.
pub fn profile_root_valid(profile: &NativeProfile) -> bool {
    if !profile.usable {
        return false;
    }
    let (Some(dev), Some(ino)) = (profile.root_dev, profile.root_ino) else {
        return false;
    };
    matches!(
        inspect_root(&profile.root),
        Some(binding) if binding.dev == dev && binding.ino == ino
    ) && validate_nested_paths(&profile.harness, &profile.root)
}

/// Имена профилей, чьи корни сейчас действительно изолированы и не совпадают
/// и не вложены друг в друга, включая совпадение dev/ino (bind alias).
pub fn validate_profiles(profiles: &[NativeProfile]) -> BTreeSet<String> {
    let mut valid = Vec::new();
    for profile in profiles {
        if !profile_root_valid(profile) {
            continue;
        }
        let Some(binding) = inspect_root(&profile.root) else {
            continue;
        };
        valid.push((profile.profile_name.clone(), profile.root.clone(), binding));
    }
    let mut conflicts = BTreeSet::new();
    for (index, (name, root, binding)) in valid.iter().enumerate() {
        for (other_name, other_root, other_binding) in valid.iter().skip(index + 1) {
            if root == other_root
                || root.starts_with(other_root)
                || other_root.starts_with(root)
                || (binding.dev == other_binding.dev && binding.ino == other_binding.ino)
            {
                conflicts.insert(name.clone());
                conflicts.insert(other_name.clone());
            }
        }
    }
    valid
        .into_iter()
        .map(|(name, _, _)| name)
        .filter(|name| !conflicts.contains(name))
        .collect()
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
    profile_name: String,
    harness: String,
    native_profile_id: String,
    root: PathBuf,
    #[serde(default)]
    root_dev: Option<u64>,
    #[serde(default)]
    root_ino: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredStore {
    version: u32,
    profiles: BTreeMap<String, StoredProfile>,
}

fn stored_profile_valid(record: &StoredProfile) -> bool {
    canterlot_proto::limits::valid_account(&record.profile_name)
        && matches!(record.harness.as_str(), "pi" | "opencode")
        && canterlot_proto::go_declarations::canonical_uuid(&record.native_profile_id)
        && record.root.is_absolute()
}

fn load_store(data_dir: &Path) -> (StoredStore, bool) {
    let path = data_dir.join(STORE_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (StoredStore::default(), false);
        }
        Err(_) => return (StoredStore::default(), true),
    };
    match serde_json::from_slice::<StoredStore>(&bytes) {
        Ok(mut store) if store.version == STORE_VERSION => {
            let before = store.profiles.len();
            store
                .profiles
                .retain(|_, record| stored_profile_valid(record));
            let damaged = before != store.profiles.len();
            (store, damaged)
        }
        _ => (StoredStore::default(), true),
    }
}

fn store_profiles(data_dir: &Path, store: &StoredStore) -> io::Result<()> {
    let path = data_dir.join(STORE_FILE);
    let bytes = serde_json::to_vec(store).map_err(io::Error::other)?;
    crate::jobs::state::write_atomic(&path, &bytes)
}

/// Сверить секции `[go_profiles.*]` с устойчивыми личностями профилей.
///
/// Личность привязана к имени секции, харнессу и реальному корню (путь и
/// локальные `dev`/`ino`). Смена корня или харнесса, как и подмена каталога
/// корня, даёт новую случайную личность; ревизия и вход на неё не влияют.
/// Повреждённый или недоступный для записи файл личностей не даёт выдавать
/// временные идентификаторы: снимок остаётся пустым и все профили недоступны.
pub fn reconcile_profiles(config: &WorkerConfig) -> Vec<NativeProfile> {
    reconcile_profiles_guarded(config, &|| true)
}

/// То же, но с проверкой живости соединения перед тяжёлой работой и перед
/// записью устойчивых личностей. Устаревшее завершение после отключения или
/// смены эпохи не должно перезаписывать файл личностей и возвращать снимок.
pub fn reconcile_profiles_guarded(
    config: &WorkerConfig,
    live: &(dyn Fn() -> bool + Sync),
) -> Vec<NativeProfile> {
    if !live() {
        return Vec::new();
    }
    let data_dir = &config.data_dir;
    let (mut stored, mut changed) = load_store(data_dir);
    let mut next = BTreeMap::new();
    let mut profiles = Vec::new();
    for (name, cfg) in &config.go_profiles {
        let Some(harness) = cfg.harness() else {
            continue;
        };
        let Some(root) = cfg.root_path() else {
            continue;
        };
        let binding = inspect_root(root);
        let existing = stored
            .profiles
            .get(name)
            .filter(|record| stored_profile_valid(record));
        let same_binding = existing.is_some_and(|record| {
            record.harness == harness
                && record.root == root
                && match (record.root_dev, record.root_ino, binding) {
                    (Some(dev), Some(ino), Some(found)) => dev == found.dev && ino == found.ino,
                    (Some(_), Some(_), None) => true,
                    (None, None, _) => true,
                    _ => false,
                }
        });
        let existing_binding = if same_binding {
            existing.map(|record| (record.root_dev, record.root_ino))
        } else {
            None
        };
        let native_profile_id = if same_binding {
            existing
                .map(|record| record.native_profile_id.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string())
        } else {
            Uuid::new_v4().to_string()
        };
        let (root_dev, root_ino) = match binding {
            Some(found) => (Some(found.dev), Some(found.ino)),
            None => match existing_binding {
                Some((Some(dev), Some(ino))) => (Some(dev), Some(ino)),
                _ => (None, None),
            },
        };
        let record = StoredProfile {
            profile_name: name.clone(),
            harness: harness.to_owned(),
            native_profile_id: native_profile_id.clone(),
            root: root.to_path_buf(),
            root_dev,
            root_ino,
        };
        let record_changed = match stored.profiles.get(name) {
            Some(old) => {
                old.profile_name != record.profile_name
                    || old.harness != record.harness
                    || old.native_profile_id != record.native_profile_id
                    || old.root != record.root
                    || old.root_dev != record.root_dev
                    || old.root_ino != record.root_ino
            }
            None => true,
        };
        changed |= record_changed;
        next.insert(name.clone(), record);
        profiles.push(NativeProfile {
            profile_name: name.clone(),
            harness: harness.to_owned(),
            root: root.to_path_buf(),
            revision: cfg.revision.clone(),
            usage_source: cfg.usage_source.clone(),
            native_profile_id,
            root_dev,
            root_ino,
            usable: binding.is_some(),
        });
    }
    if stored.profiles.len() != next.len() {
        changed = true;
    }
    stored.version = STORE_VERSION;
    stored.profiles = next;

    // Права, ссылки, вложенные пути и конфликты личностей корней делают
    // недоступными только затронутые профили; здоровый сосед продолжает работать.
    let valid = validate_profiles(&profiles);
    for profile in &mut profiles {
        if !valid.contains(&profile.profile_name) {
            profile.usable = false;
        }
    }

    if changed {
        if !live() {
            return Vec::new();
        }
        if store_profiles(data_dir, &stored).is_err() {
            tracing::warn!(
                kind = "go_native_profiles_store_failed",
                "cannot persist local native profile identities; withholding native catalog"
            );
            return Vec::new();
        }
    }
    if !live() {
        return Vec::new();
    }
    profiles.sort_by(|a, b| a.profile_name.cmp(&b.profile_name));
    profiles
}

/// Начальный полный снимок: каждая запись явно не готова, пока проба не
/// подтвердит собственный каталог. Превышение границы не урезает данные.
pub fn initial_catalog(profiles: &[NativeProfile]) -> Option<GoNativeCatalog> {
    if profiles.len() > MAX_ENTRIES {
        return None;
    }
    let entries = profiles
        .iter()
        .map(|profile| GoNativeCatalogEntry {
            profile_name: profile.profile_name.clone(),
            harness: profile.harness.clone(),
            native_profile_id: profile.native_profile_id.clone(),
            native_revision: profile.revision.clone(),
            usage_source: profile.usage_source.clone(),
            catalog_state: GoCatalogState::Uncertain as i32,
            models: Vec::new(),
        })
        .collect();
    let catalog = GoNativeCatalog {
        schema_version: SCHEMA_VERSION,
        entries,
    };
    valid_native_catalog(&catalog).then_some(catalog)
}

fn state_models(evidence: &CatalogEvidence) -> (GoCatalogState, Vec<GoLaunchModel>) {
    match evidence {
        CatalogEvidence::Ready(models) => (GoCatalogState::Ready, models.clone()),
        CatalogEvidence::Missing => (GoCatalogState::Missing, Vec::new()),
        CatalogEvidence::Stale => (GoCatalogState::Stale, Vec::new()),
        CatalogEvidence::Uncertain => (GoCatalogState::Uncertain, Vec::new()),
        CatalogEvidence::Unsupported => (GoCatalogState::Unsupported, Vec::new()),
    }
}

/// Обновить запись снимка доказательством пробы. Испорченные строки не
/// публикуются: профиль остаётся неготовым без моделей. Возвращает признак
/// изменения снимка.
pub fn set_entry_evidence(
    catalog: &mut GoNativeCatalog,
    profile_name: &str,
    evidence: &CatalogEvidence,
) -> bool {
    let Some(index) = catalog
        .entries
        .iter()
        .position(|entry| entry.profile_name == profile_name)
    else {
        return false;
    };
    let (state, models) = state_models(evidence);
    let mut candidate = catalog.entries[index].clone();
    candidate.catalog_state = state as i32;
    candidate.models = models;
    if !valid_entry(&candidate) {
        candidate.catalog_state = GoCatalogState::Uncertain as i32;
        candidate.models.clear();
    }
    if catalog.entries[index] == candidate {
        return false;
    }
    catalog.entries[index] = candidate;
    true
}

/// Немедленно отозвать готовность записи при заметной смене метаданных входа.
pub fn invalidate_entry(catalog: &mut GoNativeCatalog, profile_name: &str) -> bool {
    set_entry_evidence(catalog, profile_name, &CatalogEvidence::Stale)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EvidenceStat {
    path: PathBuf,
    kind: u8,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    mode: u32,
}

/// Заметная локальная примета входа и моделей: только метаданные файлов и
/// каталогов, без чтения содержимого и без выхода за пределы корня.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LoginEvidence {
    entries: Vec<EvidenceStat>,
}

fn push_stat(entries: &mut Vec<EvidenceStat>, path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let kind = if meta.file_type().is_symlink() {
        3
    } else if meta.is_dir() {
        2
    } else if meta.is_file() {
        1
    } else {
        0
    };
    let directory = kind == 2;
    entries.push(EvidenceStat {
        path: path.to_path_buf(),
        kind,
        dev: meta.dev(),
        ino: meta.ino(),
        size: if directory { 0 } else { meta.size() },
        mtime: if directory { 0 } else { meta.mtime() },
        mtime_nsec: if directory { 0 } else { meta.mtime_nsec() },
        mode: meta.mode(),
    });
}

/// Снимок метаданных выбранного корня: сам корень, ограниченный список его
/// непосредственных записей и известные файлы входа и моделей харнесса.
/// Содержимое не читается; символьные ссылки не раскрываются.
pub fn login_evidence(harness: &str, root: &Path) -> LoginEvidence {
    let mut entries = Vec::new();
    push_stat(&mut entries, root);
    if let Ok(read) = fs::read_dir(root) {
        let mut names: Vec<_> = read
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        names.retain(|name| name != PI_PROBE_DIR);
        names.sort();
        names.truncate(MAX_WATCH_CHILDREN);
        for name in names {
            push_stat(&mut entries, &root.join(name));
        }
    }
    let known: &[&str] = match harness {
        "opencode" => &[
            ".config",
            ".config/opencode",
            ".local",
            ".local/share",
            ".local/share/opencode",
            ".local/state",
            ".cache",
            ".local/share/opencode/auth.json",
            ".local/share/opencode/opencode.db",
            ".local/share/opencode/opencode.db-wal",
            ".local/share/opencode/opencode.db-shm",
            ".config/opencode/auth.json",
            ".config/opencode/opencode.json",
            ".config/opencode/opencode.jsonc",
        ],
        "pi" => &[
            ".pi",
            ".pi/agent",
            ".pi/agent/auth.json",
            ".pi/agent/models.json",
            ".pi/agent/settings.json",
            ".pi/agent/trust.json",
        ],
        _ => &[],
    };
    for relative in known {
        push_stat(&mut entries, &root.join(relative));
    }
    LoginEvidence { entries }
}

fn is_probe_volatile_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "opencode.db" | "opencode.db-wal" | "opencode.db-shm"))
}

impl LoginEvidence {
    fn without_probe_volatile(mut self) -> Self {
        self.entries
            .retain(|entry| !is_probe_volatile_path(&entry.path));
        self
    }
}

/// Метаданные без файлов SQLite, которые обычная проба OpenCode может менять
/// сама: сравнение до и после пробы не должно давать ложную инвалидацию.
pub fn stable_login_evidence(harness: &str, root: &Path) -> LoginEvidence {
    login_evidence(harness, root).without_probe_volatile()
}

/// Отдельный неблокирующий замок одного подготовленного профиля.
pub struct NativeProfileLease {
    _file: fs::File,
}

fn leases_dir(data_dir: &Path) -> Option<PathBuf> {
    let dir = data_dir.join(LEASES_DIR);
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != current_uid()
                || meta.mode() & 0o077 != 0
            {
                return None;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
            let meta = fs::symlink_metadata(&dir).ok()?;
            if meta.file_type().is_symlink()
                || !meta.is_dir()
                || meta.uid() != current_uid()
                || meta.mode() & 0o077 != 0
            {
                return None;
            }
        }
        Err(_) => return None,
    }
    Some(dir)
}

/// Взять неблокирующий исключительный замок профиля; занятый замок — `None`.
pub fn acquire_profile_lease(
    data_dir: &Path,
    native_profile_id: &str,
) -> Option<NativeProfileLease> {
    if !canterlot_proto::go_declarations::canonical_uuid(native_profile_id) {
        return None;
    }
    let dir = leases_dir(data_dir)?;
    let path = dir.join(format!("{native_profile_id}.lock"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
        return None;
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Some(NativeProfileLease { _file: file }),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NativeGoProfileConfig, WorkerConfig};
    use std::{os::unix::fs::PermissionsExt as _, time::SystemTime};
    use uuid::Uuid;

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn config_with(
        root: &Path,
        data_dir: &Path,
        sections: &[(&str, &str, &str, &str)],
    ) -> WorkerConfig {
        let mut config: WorkerConfig = toml::from_str(&format!(
            r#"
hub_url = "https://hub.example.invalid"
ca_cert = "/srv/ca.pem"
token_file = "/srv/token"
machine_id = "00000000-0000-0000-0000-000000000001"
installation_id = "00000000-0000-0000-0000-000000000002"
restore_generation = "00000000-0000-0000-0000-000000000003"
data_dir = "{}"
"#,
            data_dir.display()
        ))
        .unwrap();
        for (name, harness, root_name, source) in sections {
            let root_path = root.join(root_name);
            private_dir(&root_path);
            let mut profile = NativeGoProfileConfig {
                opencode_home: None,
                pi_home: None,
                revision: Uuid::new_v4().to_string(),
                usage_source: (*source).to_owned(),
            };
            match *harness {
                "opencode" => profile.opencode_home = Some(root_path),
                "pi" => profile.pi_home = Some(root_path),
                _ => unreachable!(),
            }
            config.go_profiles.insert((*name).to_owned(), profile);
        }
        config
    }

    #[test]
    fn identity_is_stable_and_changes_on_root_or_harness_replacement() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let roots = base.path().join("roots");
        private_dir(&roots);
        let config = config_with(
            &roots,
            &data,
            &[
                ("main", "opencode", "main", "go-main"),
                ("pi-native", "pi", "pi", "go-pi"),
            ],
        );
        let first = reconcile_profiles(&config);
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|profile| profile.usable));
        let ids: BTreeMap<_, _> = first
            .iter()
            .map(|profile| {
                (
                    profile.profile_name.as_str(),
                    profile.native_profile_id.clone(),
                )
            })
            .collect();
        let second = reconcile_profiles(&config);
        assert_eq!(
            second
                .iter()
                .map(|profile| (
                    profile.profile_name.as_str(),
                    profile.native_profile_id.clone()
                ))
                .collect::<BTreeMap<_, _>>(),
            ids,
            "restart with the same config must keep identities"
        );

        // Смена ревизии не меняет публичную личность и не подменяет корень.
        let mut revised = config.clone();
        revised.go_profiles.get_mut("main").unwrap().revision = Uuid::new_v4().to_string();
        let after_revision = reconcile_profiles(&revised);
        assert_eq!(
            after_revision
                .iter()
                .find(|profile| profile.profile_name == "main")
                .unwrap()
                .native_profile_id,
            ids["main"]
        );

        // Смена харнесса для того же имени — замена профиля.
        let mut swapped = config.clone();
        let root = roots.join("main");
        let cfg = swapped.go_profiles.get_mut("main").unwrap();
        cfg.opencode_home = None;
        cfg.pi_home = Some(root);
        let after_harness = reconcile_profiles(&swapped);
        let new_id = &after_harness
            .iter()
            .find(|profile| profile.profile_name == "main")
            .unwrap()
            .native_profile_id;
        assert_ne!(new_id, &ids["main"]);

        // Подмена каталога с тем же путём (новый inode) тоже даёт новую личность.
        drop(after_harness);
        let main_root = roots.join("main");
        fs::remove_dir(&main_root).unwrap();
        private_dir(&main_root);
        let after_inode = reconcile_profiles(&config);
        assert_ne!(
            after_inode
                .iter()
                .find(|profile| profile.profile_name == "main")
                .unwrap()
                .native_profile_id,
            ids["main"]
        );
    }

    #[test]
    fn unusable_and_aliased_roots_stay_unavailable_without_harming_sibling() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let roots = base.path().join("roots");
        private_dir(&roots);
        let config = config_with(
            &roots,
            &data,
            &[
                ("main", "opencode", "main", "go-main"),
                ("pi-native", "pi", "pi", "go-pi"),
            ],
        );
        let healthy = reconcile_profiles(&config);
        assert!(healthy.iter().all(|profile| profile.usable));

        // Соседний профиль ссылается на тот же реальный корень: оба недоступны.
        let mut alias = config.clone();
        alias.go_profiles.get_mut("pi-native").unwrap().pi_home = Some(roots.join("main"));
        let aliased = reconcile_profiles(&alias);
        assert!(aliased.iter().all(|profile| !profile.usable));

        // Слишком открытый корень недоступен только сам, здоровый сосед готов.
        let mut permissive = config.clone();
        let path = roots.join("main");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let checked = reconcile_profiles(&permissive);
        assert!(
            !checked
                .iter()
                .find(|profile| profile.profile_name == "main")
                .unwrap()
                .usable
        );
        assert!(
            checked
                .iter()
                .find(|profile| profile.profile_name == "pi-native")
                .unwrap()
                .usable
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();

        // Отсутствующий корень не создаётся и не подменяется соседом.
        fs::remove_dir(roots.join("pi")).unwrap();
        permissive
            .go_profiles
            .get_mut("pi-native")
            .unwrap()
            .usage_source = "go-pi".into();
        let missing = reconcile_profiles(&permissive);
        assert!(
            !missing
                .iter()
                .find(|profile| profile.profile_name == "pi-native")
                .unwrap()
                .usable
        );
        assert!(!roots.join("pi").exists());
    }

    #[test]
    fn directory_validation_rejects_duplicates_permissions_nested_links_and_replacement() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let roots = base.path().join("roots");
        private_dir(&roots);
        let config = config_with(
            &roots,
            &data,
            &[
                ("main", "opencode", "main", "go-main"),
                ("pi-native", "pi", "pi", "go-pi"),
            ],
        );
        let profiles = reconcile_profiles(&config);
        assert_eq!(validate_profiles(&profiles).len(), 2);

        let mut duplicate = profiles[0].clone();
        duplicate.profile_name = "copy".into();
        assert!(
            validate_profiles(&[profiles[0].clone(), duplicate]).is_empty(),
            "duplicate root identity must invalidate both profiles"
        );

        let main_root = roots.join("main");
        fs::set_permissions(&main_root, fs::Permissions::from_mode(0o755)).unwrap();
        let checked = validate_profiles(&profiles);
        assert!(!checked.contains("main"));
        assert!(checked.contains("pi-native"));
        fs::set_permissions(&main_root, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(validate_profiles(&profiles).len(), 2);

        let outside = base.path().join("outside");
        private_dir(&outside);
        let nested = main_root.join(".local/share/opencode");
        private_dir(&nested);
        let link = nested.join("auth.json");
        std::os::unix::fs::symlink(outside.join("auth.json"), &link).unwrap();
        assert!(!validate_nested_paths("opencode", &main_root));
        assert!(!validate_profiles(&profiles).contains("main"));
        assert!(validate_profiles(&profiles).contains("pi-native"));
        fs::remove_file(&link).unwrap();
        assert!(validate_nested_paths("opencode", &main_root));

        let pi_root = roots.join("pi");
        private_dir(&pi_root.join(".pi/agent"));
        let pi_auth = pi_root.join(".pi/agent/auth.json");
        std::os::unix::fs::symlink(outside.join("auth.json"), &pi_auth).unwrap();
        assert!(!validate_nested_paths("pi", &pi_root));
        assert!(!validate_profiles(&profiles).contains("pi-native"));
        fs::remove_file(&pi_auth).unwrap();

        let displaced = roots.join("main-displaced");
        fs::rename(&main_root, &displaced).unwrap();
        private_dir(&main_root);
        let replaced = validate_profiles(&profiles);
        assert!(!replaced.contains("main"));
        assert!(replaced.contains("pi-native"));
    }

    #[test]
    fn nested_pi_path_rejects_multiply_linked_login_metadata() {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join(".pi/agent");
        fs::create_dir_all(&agent).unwrap();
        let login = agent.join("auth.json");
        fs::File::create(&login).unwrap();
        assert_eq!(fs::symlink_metadata(&login).unwrap().nlink(), 1);
        assert!(
            validate_nested_paths("pi", root.path()),
            "single-link control"
        );

        // Оба имени указывают на пустой файл стенда. Проверяем только метаданные.
        fs::hard_link(&login, agent.join("fixture-alias")).unwrap();
        assert_eq!(fs::symlink_metadata(&login).unwrap().nlink(), 2);
        assert!(
            !validate_nested_paths("pi", root.path()),
            "Pi accepted multiply linked login metadata"
        );
    }

    #[test]
    fn metadata_evidence_detects_changes_without_reading_contents() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let root = base.path().join("root");
        let agent = root.join(".pi/agent");
        private_dir(&agent);
        let auth = agent.join("auth.json");
        fs::write(&auth, b"{\"opencode-go\":{\"key\":\"synthetic\"}}").unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o000)).unwrap();
        let before = login_evidence("pi", &root);
        let unchanged = login_evidence("pi", &root);
        assert_eq!(before, unchanged);

        // Метаданные читаются и у файла без прав на чтение, содержимое не нужно.
        let mut permissions = fs::metadata(&auth).unwrap().permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(&auth, permissions).unwrap();
        let changed = login_evidence("pi", &root);
        assert_ne!(before, changed);

        let before = changed;
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let file = OpenOptions::new().write(true).open(&auth).unwrap();
        file.set_modified(time).unwrap();
        let after = login_evidence("pi", &root);
        assert_ne!(before, after);
    }

    #[test]
    fn snapshot_rejects_malformed_updates_and_supports_explicit_empty() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let roots = base.path().join("roots");
        private_dir(&roots);
        let config = config_with(&roots, &data, &[("main", "opencode", "main", "go-main")]);
        let profiles = reconcile_profiles(&config);
        let mut catalog = initial_catalog(&profiles).unwrap();
        assert!(valid_native_catalog(&catalog));
        assert_eq!(
            catalog.entries[0].catalog_state,
            GoCatalogState::Uncertain as i32
        );
        assert!(catalog.entries[0].models.is_empty());

        let ready = CatalogEvidence::Ready(vec![GoLaunchModel {
            model: "opencode-go/model".into(),
            efforts: vec!["low".into(), "high".into()],
            default_effort: "low".into(),
        }]);
        assert!(set_entry_evidence(&mut catalog, "main", &ready));
        assert_eq!(catalog.entries[0].models.len(), 1);
        assert!(valid_native_catalog(&catalog));

        let bad = CatalogEvidence::Ready(vec![GoLaunchModel {
            model: "opencode-go/model".into(),
            efforts: vec!["low".into(), "low".into()],
            default_effort: "low".into(),
        }]);
        assert!(set_entry_evidence(&mut catalog, "main", &bad));
        assert_eq!(
            catalog.entries[0].catalog_state,
            GoCatalogState::Uncertain as i32
        );
        assert!(catalog.entries[0].models.is_empty());

        assert!(invalidate_entry(&mut catalog, "main"));
        assert_eq!(
            catalog.entries[0].catalog_state,
            GoCatalogState::Stale as i32
        );
        let empty = canterlot_proto::go_native_catalog::empty_native_catalog();
        assert!(valid_native_catalog(&empty));
        assert!(empty.entries.is_empty());
    }

    #[test]
    fn stale_reconcile_guard_skips_persisted_identity_write_and_result() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let roots = base.path().join("roots");
        private_dir(&roots);
        let config = config_with(&roots, &data, &[("main", "opencode", "main", "go-main")]);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_thread = std::sync::Arc::clone(&calls);
        let handle = std::thread::spawn(move || {
            let entered_tx = std::sync::Mutex::new(Some(entered_tx));
            let release_rx = std::sync::Mutex::new(Some(release_rx));
            let live = move || {
                let call = calls_for_thread.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if call == 1 {
                    if let Some(tx) = entered_tx.lock().unwrap().take() {
                        tx.send(()).unwrap();
                    }
                    if let Some(rx) = release_rx.lock().unwrap().take() {
                        rx.recv().unwrap();
                    }
                    false
                } else {
                    true
                }
            };
            reconcile_profiles_guarded(&config, &live)
        });
        entered_rx.recv().unwrap();
        release_tx.send(()).unwrap();
        let profiles = handle.join().unwrap();
        assert!(profiles.is_empty());
        assert!(
            !data.join(STORE_FILE).exists(),
            "stale completion must not persist identities"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn lease_is_per_profile_and_nonblocking() {
        let base = tempfile::tempdir().unwrap();
        private_dir(base.path());
        let data = base.path().join("data");
        private_dir(&data);
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let held = acquire_profile_lease(&data, &first).expect("first lease");
        assert!(acquire_profile_lease(&data, &first).is_none());
        let other = acquire_profile_lease(&data, &second).expect("other profile lease");
        drop(held);
        let again = acquire_profile_lease(&data, &first).expect("released lease");
        drop(other);
        drop(again);
        let mode = fs::metadata(data.join(LEASES_DIR))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }
}
