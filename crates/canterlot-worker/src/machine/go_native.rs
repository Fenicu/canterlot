//! Нативный каталог подготовленных локальных профилей Go: локальная личность
//! профиля, безопасная проверка корней, наблюдение метаданных входа и снимок
//! для отдельного поля `MachineReport.go_native_catalog`.
//!
//! Ключи опроса, пути и содержимое входа здесь не читаются. Наружу уходят
//! только публичные имена, харнесс, непрозрачная личность с явной ревизией,
//! ссылка на учётную запись источника и доказанный каталог моделей.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    os::fd::OwnedFd,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use canterlot_proto::go_native_catalog::{
    MAX_ENTRIES, SCHEMA_VERSION, valid_entry, valid_native_catalog,
};
use canterlot_proto::worker::v1::{
    GoCatalogState, GoLaunchModel, GoNativeCatalog, GoNativeCatalogEntry,
};
use rustix::{
    fs::{
        AtFlags, FileType, FlockOperation, Mode, OFlags, StatxFlags, flock, fstat, open, openat,
        statx,
    },
    io::Errno,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{config::WorkerConfig, machine::go_discovery::CatalogEvidence};

mod layout;
pub(crate) use layout::{Layout, LayoutPin, layout_anchor, layout_conflicts, resolved_profiles};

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
    pub root_identity: Option<(u64, u64)>,
    pub usable: bool,
    pub(crate) layout: Layout,
    pub(crate) pin: Option<LayoutPin>,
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

/// Типизированная примета основного файла SQLite OpenCode: наличие и
/// устойчивая пара dev/inode; размер, время и WAL/SHM сюда не входят.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryDatabaseIdentity {
    Absent,
    Present { dev: u64, ino: u64 },
}

/// Итог проверки настроенного корня и его фиксированных путей.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RootPolicy {
    pub binding: Option<(u64, u64)>,
    pub valid: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NodeKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NodeMeta {
    kind: NodeKind,
    uid: u32,
    mode: u32,
    dev: u64,
    ino: u64,
    nlink: u64,
    mnt_id: Option<u64>,
}

trait PolicyFs {
    type Dir;

    fn root(&self) -> Result<(Self::Dir, NodeMeta), ()>;
    fn open_dir(&self, parent: &Self::Dir, name: &str)
    -> Result<Option<(Self::Dir, NodeMeta)>, ()>;
    fn lookup(&self, parent: &Self::Dir, name: &str) -> Result<Option<NodeMeta>, ()>;
}

struct RealPolicyFs;

fn current_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn meta_of_fd(fd: &OwnedFd) -> Result<NodeMeta, ()> {
    let stat = fstat(fd).map_err(|_| ())?;
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => NodeKind::Directory,
        FileType::RegularFile => NodeKind::File,
        FileType::Symlink => NodeKind::Symlink,
        _ => NodeKind::Other,
    };
    let mnt_id = statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        .ok()
        .and_then(|value| {
            (value.stx_mask & StatxFlags::MNT_ID.bits() != 0).then_some(value.stx_mnt_id)
        });
    Ok(NodeMeta {
        kind,
        uid: stat.st_uid,
        mode: stat.st_mode & 0o7777,
        dev: stat.st_dev,
        ino: stat.st_ino,
        nlink: stat.st_nlink,
        mnt_id,
    })
}

fn valid_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

impl PolicyFs for RealPolicyFs {
    type Dir = OwnedFd;

    fn root(&self) -> Result<(Self::Dir, NodeMeta), ()> {
        let fd = open(
            "/",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| ())?;
        let meta = meta_of_fd(&fd)?;
        Ok((fd, meta))
    }

    fn open_dir(
        &self,
        parent: &Self::Dir,
        name: &str,
    ) -> Result<Option<(Self::Dir, NodeMeta)>, ()> {
        if !valid_component(name) {
            return Err(());
        }
        match openat(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let meta = meta_of_fd(&fd)?;
                Ok(Some((fd, meta)))
            }
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(()),
        }
    }

    fn lookup(&self, parent: &Self::Dir, name: &str) -> Result<Option<NodeMeta>, ()> {
        if !valid_component(name) {
            return Err(());
        }
        match openat(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(meta_of_fd(&fd)?)),
            Err(Errno::NOENT) => Ok(None),
            Err(_) => Err(()),
        }
    }
}

fn normal_components(path: &Path) -> Option<Vec<String>> {
    if !path.is_absolute() {
        return None;
    }
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    let mut names = Vec::new();
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        let name = name.to_str()?;
        if !valid_component(name) {
            return None;
        }
        names.push(name.to_owned());
    }
    Some(names)
}

fn harness_paths(harness: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    match harness {
        "worker" => Some((
            &["data", "data/opencode", "state", "cache", "tmp"],
            &[
                "credentials.changed",
                "data/opencode/auth.json",
                "data/opencode/opencode.db",
                "data/opencode/opencode.db-wal",
                "data/opencode/opencode.db-shm",
            ],
        )),
        "worker-config" => Some((
            &[],
            &[
                "auth.json",
                "opencode.json",
                "opencode.jsonc",
                "config.json",
            ],
        )),
        "pi-agent" => Some((
            &[],
            &["auth.json", "models.json", "settings.json", "trust.json"],
        )),
        "opencode" => Some((
            &[
                ".config",
                ".config/opencode",
                ".local",
                ".local/share",
                ".local/state",
                ".local/share/opencode",
                ".cache",
            ],
            &[
                ".config/opencode/auth.json",
                ".config/opencode/opencode.json",
                ".config/opencode/opencode.jsonc",
                ".local/share/opencode/auth.json",
                ".local/share/opencode/opencode.db",
                ".local/share/opencode/opencode.db-wal",
                ".local/share/opencode/opencode.db-shm",
            ],
        )),
        "pi" => Some((
            &[".pi", ".pi/agent", PI_PROBE_DIR],
            &[
                ".pi/agent/auth.json",
                ".pi/agent/models.json",
                ".pi/agent/settings.json",
                ".pi/agent/trust.json",
            ],
        )),
        _ => None,
    }
}

fn check_dir_path<F: PolicyFs>(
    fs: &F,
    parent: &F::Dir,
    components: &[&str],
    uid: u32,
    anchor_mnt: u64,
) -> Result<bool, ()> {
    let Some((name, rest)) = components.split_first() else {
        return Ok(true);
    };
    let Some((child, meta)) = fs.open_dir(parent, name)? else {
        // Отсутствующий необязательный путь допустим.
        return Ok(true);
    };
    if meta.kind != NodeKind::Directory || meta.uid != uid || meta.mnt_id != Some(anchor_mnt) {
        return Ok(false);
    }
    if rest.is_empty() {
        Ok(true)
    } else {
        check_dir_path(fs, &child, rest, uid, anchor_mnt)
    }
}

fn check_file_path<F: PolicyFs>(
    fs: &F,
    parent: &F::Dir,
    components: &[&str],
    uid: u32,
    anchor_mnt: u64,
) -> Result<bool, ()> {
    let Some((name, rest)) = components.split_first() else {
        return Ok(true);
    };
    if rest.is_empty() {
        let Some(meta) = fs.lookup(parent, name)? else {
            return Ok(true);
        };
        return Ok(meta.kind == NodeKind::File
            && meta.uid == uid
            && meta.nlink == 1
            && meta.mnt_id == Some(anchor_mnt));
    }
    let Some((child, meta)) = fs.open_dir(parent, name)? else {
        return Ok(true);
    };
    if meta.kind != NodeKind::Directory || meta.uid != uid || meta.mnt_id != Some(anchor_mnt) {
        return Ok(false);
    }
    check_file_path(fs, &child, rest, uid, anchor_mnt)
}

fn check_policy_with<F: PolicyFs>(
    fs: &F,
    harness: &str,
    root: &Path,
    anchor: &Path,
    expected: Option<(u64, u64)>,
    require_root_private: bool,
) -> RootPolicy {
    let invalid = RootPolicy {
        binding: None,
        valid: false,
    };
    let Some((root_dirs, fixed_files)) = harness_paths(harness) else {
        return invalid;
    };
    let Some(anchor_parts) = normal_components(anchor) else {
        return invalid;
    };
    if normal_components(root).is_none() {
        return invalid;
    }
    let Ok((mut current, mut meta)) = fs.root() else {
        return invalid;
    };
    if meta.kind != NodeKind::Directory || meta.mnt_id.is_none() {
        return invalid;
    }
    for name in &anchor_parts {
        let Ok(Some((child, child_meta))) = fs.open_dir(&current, name) else {
            return invalid;
        };
        if child_meta.kind != NodeKind::Directory {
            return invalid;
        }
        meta = child_meta;
        current = child;
    }
    let Some(anchor_mnt) = meta.mnt_id else {
        return invalid;
    };
    let Ok(relative) = root.strip_prefix(anchor) else {
        return invalid;
    };
    let mut relative_parts = Vec::new();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return invalid;
        };
        let Some(name) = name.to_str() else {
            return invalid;
        };
        if !valid_component(name) {
            return invalid;
        }
        relative_parts.push(name.to_owned());
    }
    if relative_parts.is_empty() {
        return invalid;
    }
    let uid = current_uid();
    for name in &relative_parts {
        let Ok(Some((child, child_meta))) = fs.open_dir(&current, name) else {
            return invalid;
        };
        if child_meta.kind != NodeKind::Directory
            || child_meta.uid != uid
            || child_meta.mnt_id != Some(anchor_mnt)
        {
            return invalid;
        }
        meta = child_meta;
        current = child;
    }
    if meta.kind != NodeKind::Directory
        || meta.uid != uid
        || (require_root_private && meta.mode & 0o077 != 0)
    {
        return invalid;
    }
    // Проверка ожидаемой устойчивой приметы корня: подмена каталога по тому
    // же пути даёт другую пару dev/inode и делает текущую пробу недоступной.
    let binding = (meta.dev, meta.ino);
    let matches_expected = expected.is_none_or(|expected| expected == binding);
    let mut valid = matches_expected;
    for relative in root_dirs {
        if !valid {
            break;
        }
        let parts: Vec<&str> = relative.split('/').collect();
        match check_dir_path(fs, &current, &parts, uid, anchor_mnt) {
            Ok(ok) => valid &= ok,
            Err(()) => valid = false,
        }
    }
    for relative in fixed_files {
        if !valid {
            break;
        }
        let parts: Vec<&str> = relative.split('/').collect();
        match check_file_path(fs, &current, &parts, uid, anchor_mnt) {
            Ok(ok) => valid &= ok,
            Err(()) => valid = false,
        }
    }
    RootPolicy {
        binding: Some(binding),
        valid,
    }
}

/// Проверка настроенного корня: приватный каталог текущего пользователя без
/// ссылок, пересечений точек монтирования вниз от общего предка и опасных
/// фиксированных файлов входа/моделей.
pub fn check_root_policy(
    harness: &str,
    root: &Path,
    anchor: &Path,
    expected: Option<(u64, u64)>,
) -> RootPolicy {
    check_policy_with(&RealPolicyFs, harness, root, anchor, expected, true)
}

/// Политика вложенных путей, которые получают XDG-корни и вход харнесса:
/// существующие компоненты обязаны принадлежать воркеру, не быть ссылками,
/// не выходить из выбранного корня и иметь одну точку монтирования с корнем.
pub fn validate_nested_paths(harness: &str, root: &Path) -> bool {
    let Some(parent) = root.parent() else {
        return false;
    };
    check_policy_with(&RealPolicyFs, harness, root, parent, None, false).valid
}

/// Проверка одного профиля без контекста соседей: владелец, права, отсутствие
/// ссылок, совпадение сохранённой личности корня и политика вложенных путей.
pub fn profile_root_valid(profile: &NativeProfile) -> bool {
    let profiles = BTreeMap::from([(
        profile.profile_name.clone(),
        (profile.root.clone(), profile.layout.clone()),
    )]);
    layout_anchor(&profiles).is_some_and(|anchor| profile.checked(&anchor))
}

fn lexical_pairs_conflict(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

/// Лексические дубли и предки среди настроенных корней. Проверяется до
/// любого обращения к файловой системе.
pub fn lexical_root_conflicts(roots: &[(String, PathBuf)]) -> BTreeSet<String> {
    let mut conflicts = BTreeSet::new();
    for (index, (name, root)) in roots.iter().enumerate() {
        for (other_name, other_root) in roots.iter().skip(index + 1) {
            if lexical_pairs_conflict(root, other_root) {
                conflicts.insert(name.clone());
                conflicts.insert(other_name.clone());
            }
        }
    }
    conflicts
}

/// Общий лексический предок корней: для одного корня — его родитель,
/// иначе самый глубокий общий нормальный префикс. Симлинки не раскрываются.
pub fn common_root_anchor(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut paths: Vec<Vec<String>> = roots
        .iter()
        .map(|root| normal_components(root))
        .collect::<Option<_>>()?;
    if paths.is_empty() {
        return None;
    }
    if paths.len() == 1 {
        let path = &paths[0];
        let mut parent: Vec<String> = path.clone();
        parent.pop()?;
        let mut anchor = PathBuf::from("/");
        for part in parent {
            anchor.push(part);
        }
        return Some(anchor);
    }
    let first = paths.remove(0);
    let mut common = first;
    for parts in paths {
        let mut shared = Vec::new();
        for (left, right) in common.iter().zip(parts.iter()) {
            if left != right {
                break;
            }
            shared.push(left.clone());
        }
        if shared.is_empty() {
            return Some(PathBuf::from("/"));
        }
        common = shared;
    }
    let mut anchor = PathBuf::from("/");
    for part in common {
        anchor.push(part);
    }
    Some(anchor)
}

/// Имена профилей, чьи корни сейчас действительно изолированы и не совпадают
/// и не вложены друг в друга, включая совпадение dev/ino (bind alias).
pub fn validate_profiles(profiles: &[NativeProfile]) -> BTreeSet<String> {
    let resolved = profiles
        .iter()
        .map(|p| (p.profile_name.clone(), (p.root.clone(), p.layout.clone())))
        .collect();
    let lexical = layout_conflicts(&resolved);
    let Some(anchor) = layout_anchor(&resolved) else {
        return BTreeSet::new();
    };
    let mut valid: Vec<(String, (u64, u64))> = Vec::new();
    for profile in profiles {
        if lexical.contains(&profile.profile_name) || !profile.usable {
            continue;
        }
        let Some((dev, ino)) = profile.root_identity else {
            continue;
        };
        if profile.checked(&anchor) {
            valid.push((profile.profile_name.clone(), (dev, ino)));
        }
    }
    let mut conflicts = BTreeSet::new();
    for (index, (name, binding)) in valid.iter().enumerate() {
        for (other_name, other_binding) in valid.iter().skip(index + 1) {
            if binding == other_binding {
                conflicts.insert(name.clone());
                conflicts.insert(other_name.clone());
            }
        }
    }
    valid
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !conflicts.contains(name))
        .collect()
}

#[derive(Clone)]
struct StoredProfile {
    connection: Option<String>,
    pin: Option<LayoutPin>,
    profile_name: String,
    harness: String,
    native_profile_id: String,
    root: PathBuf,
    root_identity: Option<(u64, u64)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfileWire {
    #[serde(default)]
    connection: Option<String>,
    #[serde(default)]
    pin: Option<LayoutPin>,
    profile_name: String,
    harness: String,
    native_profile_id: String,
    root: PathBuf,
    #[serde(default)]
    root_dev: Option<u64>,
    #[serde(default)]
    root_ino: Option<u64>,
}

impl Serialize for StoredProfile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct as _;
        let mut state = serializer.serialize_struct(
            "StoredProfile",
            6 + usize::from(self.pin.is_some()) + usize::from(self.connection.is_some()),
        )?;
        if let Some(connection) = &self.connection {
            state.serialize_field("connection", connection)?;
        }
        if let Some(pin) = &self.pin {
            state.serialize_field("pin", pin)?;
        }
        state.serialize_field("profile_name", &self.profile_name)?;
        state.serialize_field("harness", &self.harness)?;
        state.serialize_field("native_profile_id", &self.native_profile_id)?;
        state.serialize_field("root", &self.root)?;
        let (root_dev, root_ino) = match self.root_identity {
            Some((dev, ino)) => (Some(dev), Some(ino)),
            None => (None, None),
        };
        state.serialize_field("root_dev", &root_dev)?;
        state.serialize_field("root_ino", &root_ino)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for StoredProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = StoredProfileWire::deserialize(deserializer)?;
        // Пара dev/ino либо присутствует целиком, либо официально неизвестна
        // целиком; половинка — повреждённый ввод, а не повод восстановить поле.
        let root_identity = match (wire.root_dev, wire.root_ino) {
            (Some(dev), Some(ino)) => Some((dev, ino)),
            (None, None) => None,
            _ => {
                return Err(<D::Error as serde::de::Error>::custom(
                    "partial root identity",
                ));
            }
        };
        Ok(Self {
            connection: wire.connection,
            pin: wire.pin,
            profile_name: wire.profile_name,
            harness: wire.harness,
            native_profile_id: wire.native_profile_id,
            root: wire.root,
            root_identity,
        })
    }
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

/// Загрузить хранилище личностей без частичного восстановления: отсутствие
/// файла — штатное первое создание, а любой нечитаемый, неизвестный или
/// частично неверный файл должен оставаться нетронутым и закрывать каталог.
fn load_store(data_dir: &Path) -> Result<Option<StoredStore>, IdentityStoreError> {
    let path = data_dir.join(STORE_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(IdentityStoreError),
    };
    let store = serde_json::from_slice::<StoredStore>(&bytes).map_err(|_| IdentityStoreError)?;
    if store.version != STORE_VERSION {
        return Err(IdentityStoreError);
    }
    if store
        .profiles
        .iter()
        .any(|(name, record)| record.profile_name != *name || !stored_profile_valid(record))
    {
        return Err(IdentityStoreError);
    }
    Ok(Some(store))
}

/// Прочитанная устойчивая личность профиля без путей в диагностике: только
/// существующая запись хранилища, без создания, исправления и ротации.
pub(crate) struct PersistedNativeIdentity {
    pub(crate) pin: Option<LayoutPin>,
    pub(crate) profile_name: String,
    pub(crate) harness: String,
    pub(crate) root: PathBuf,
    pub(crate) root_identity: (u64, u64),
    pub(crate) native_profile_id: String,
}

/// Только чтение существующей личности подготовленного профиля. Отсутствие
/// файла, записи или приметы корня и любое повреждение дают ошибку: файл
/// личностей при этом не создаётся, не исправляется и не ротируется.
pub(crate) fn read_persisted_native_identity(
    data_dir: &Path,
    profile_name: &str,
) -> Result<PersistedNativeIdentity, IdentityStoreError> {
    if !canterlot_proto::limits::valid_account(profile_name) {
        return Err(IdentityStoreError);
    }
    let stored = load_store(data_dir)?.ok_or(IdentityStoreError)?;
    let record = stored
        .profiles
        .get(profile_name)
        .ok_or(IdentityStoreError)?;
    let root_identity = record.root_identity.ok_or(IdentityStoreError)?;
    Ok(PersistedNativeIdentity {
        pin: record.pin.clone(),
        profile_name: record.profile_name.clone(),
        harness: record.harness.clone(),
        root: record.root.clone(),
        root_identity,
        native_profile_id: record.native_profile_id.clone(),
    })
}

fn store_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
    let target = data_dir.join(STORE_FILE);
    let staged = data_dir.join(format!(".{STORE_FILE}.tmp"));
    (staged, target)
}

/// Подготовить и синхронизировать временный файл хранилища, не заменяя
/// текущий файл. Атомарная замена выполняется отдельно под fence эпохи.
fn stage_profiles(data_dir: &Path, store: &StoredStore) -> io::Result<(PathBuf, PathBuf)> {
    let (staged, target) = store_paths(data_dir);
    let bytes = serde_json::to_vec(store).map_err(io::Error::other)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok((staged, target))
}

fn sync_store_parent(target: &Path) {
    if let Some(parent) = target.parent() {
        // Синхронизация каталога не фатальна и не удерживается под fence.
        let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
    }
}

/// Атомарный fence замены файла личностей: проверка живости эпохи и rename
/// выполняются под одним замком, чтобы отставка эпохи не пропустила старую
/// замену. Подготовка и sync временного файла под этот замок не входят.
pub trait IdentityCommitFence: Sync {
    /// `Ok(true)` — rename уже начат/выполнен; `Ok(false)` — эпоха отозвана
    /// до начала необратимой замены.
    fn commit_staged(&self, staged: &Path, target: &Path) -> io::Result<bool>;
}

struct LiveCommitFence<'a>(&'a (dyn Fn() -> bool + Sync));

impl IdentityCommitFence for LiveCommitFence<'_> {
    fn commit_staged(&self, staged: &Path, target: &Path) -> io::Result<bool> {
        if !(self.0)() {
            return Ok(false);
        }
        fs::rename(staged, target)?;
        Ok(true)
    }
}

#[cfg(test)]
pub type IdentityStageHook =
    std::sync::Arc<dyn Fn(&Path, &(dyn Fn() -> bool + Sync)) + Send + Sync>;

fn merge_record(
    existing: Option<&StoredProfile>,
    input: &ProfileIdentityInput<'_>,
) -> (StoredProfile, bool) {
    let existing = existing.filter(|record| stored_profile_valid(record));
    let ProfileIdentityInput {
        profile_name,
        harness,
        root,
        binding,
        ..
    } = *input;
    let pin = binding.and_then(|_| LayoutPin::observe(input.layout, input.revision, harness, root));
    let valid = *input.layout == Layout::Home || pin.is_some();
    // Отказ проверки или подмена под прежней ревизией не затирают последнюю привязку.
    if let Some(old) = existing
        && let Some(previous) = &old.pin
        && (!valid
            || (previous.revision == input.revision
                && (old.pin != pin || old.root != root || old.root_identity != binding)))
    {
        return (old.clone(), false);
    }
    let same_binding = existing.is_some_and(|record| {
        record.pin == pin
            && record.harness == harness
            && record.root == root
            && match (record.root_identity, binding) {
                (Some(known), Some(found)) => known == found,
                (Some(_), None) => true,
                (None, _) => true,
            }
    });
    let native_profile_id = if same_binding {
        existing
            .map(|record| record.native_profile_id.clone())
            .unwrap_or_else(|| Uuid::new_v4().to_string())
    } else {
        Uuid::new_v4().to_string()
    };
    let root_identity = match binding {
        Some(found) => Some(found),
        None if same_binding => existing.and_then(|record| record.root_identity),
        None => None,
    };
    (
        StoredProfile {
            connection: existing
                .filter(|_| same_binding)
                .and_then(|record| record.connection.clone()),
            pin,
            profile_name: profile_name.to_owned(),
            harness: harness.to_owned(),
            native_profile_id,
            root: root.to_path_buf(),
            root_identity,
        },
        valid,
    )
}

fn record_changed(old: Option<&StoredProfile>, new: &StoredProfile) -> bool {
    match old {
        Some(old) => {
            old.profile_name != new.profile_name
                || old.harness != new.harness
                || old.native_profile_id != new.native_profile_id
                || old.connection != new.connection
                || old.pin != new.pin
                || old.root != new.root
                || old.root_identity != new.root_identity
        }
        None => true,
    }
}

/// Сохраняем только существующую примету публичных полей подключения,
/// не содержимое входа. Примета первичной базы уже входит в LayoutPin.
/// Первую запись делает только принятая проба под замком хранилища и эпохи.
pub(crate) fn worker_connection_matches(
    data_dir: &Path,
    profile: &NativeProfile,
    observed: &str,
    fence: Option<&dyn IdentityCommitFence>,
) -> bool {
    if !profile.layout.worker() {
        return true;
    }
    if observed.len() != 64 || !observed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let Ok(Some(mut store)) = load_store(data_dir) else {
        return false;
    };
    let Some(record) = store.profiles.get_mut(&profile.profile_name) else {
        return false;
    };
    if record.native_profile_id != profile.native_profile_id
        || record.pin != profile.pin
        || record.pin.is_none()
    {
        return false;
    }
    if let Some(known) = &record.connection {
        return known == observed;
    }
    let Some(fence) = fence else {
        return false;
    };
    record.connection = Some(observed.to_owned());
    let Ok((staged, target)) = stage_profiles(data_dir, &store) else {
        return false;
    };
    if matches!(fence.commit_staged(&staged, &target), Ok(true)) {
        sync_store_parent(&target);
        true
    } else {
        let _ = fs::remove_file(staged);
        false
    }
}

/// Наблюдённая привязка одного профиля для слияния в локальное хранилище.
pub struct ProfileIdentityInput<'a> {
    pub(crate) layout: &'a Layout,
    pub data_dir: &'a Path,
    pub profile_name: &'a str,
    pub harness: &'a str,
    pub root: &'a Path,
    pub revision: &'a str,
    pub usage_source: &'a str,
    pub binding: Option<(u64, u64)>,
    #[cfg(test)]
    pub stage_hook: Option<IdentityStageHook>,
}

/// Хранилище личностей недоступно для записи.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityStoreError;

/// Слить одну наблюдённую привязку профиля в сериализованное локальное
/// хранилище, сохранив записи соседних профилей. Вызывающий держит внешний
/// сериализующий замок хранилища; запись не выполняется для устаревшего
/// соединения.
pub fn merge_profile_identity(
    input: &ProfileIdentityInput<'_>,
    fence: &dyn IdentityCommitFence,
    live: &(dyn Fn() -> bool + Sync),
) -> Result<Option<NativeProfile>, IdentityStoreError> {
    if !live() {
        return Ok(None);
    }
    let mut stored = load_store(input.data_dir)
        .map_err(|_| IdentityStoreError)?
        .unwrap_or_default();
    let (record, usable) = merge_record(stored.profiles.get(input.profile_name), input);
    let changed = record_changed(stored.profiles.get(input.profile_name), &record);
    stored.version = STORE_VERSION;
    stored
        .profiles
        .insert(input.profile_name.to_owned(), record.clone());
    if changed {
        if !live() {
            return Ok(None);
        }
        let (staged, target) =
            stage_profiles(input.data_dir, &stored).map_err(|_| IdentityStoreError)?;
        #[cfg(test)]
        if let Some(hook) = input.stage_hook.as_ref() {
            hook(&staged, live);
        }
        if !live() {
            let _ = fs::remove_file(&staged);
            return Ok(None);
        }
        match fence.commit_staged(&staged, &target) {
            Ok(true) => {
                sync_store_parent(&target);
                if !live() {
                    return Ok(None);
                }
            }
            Ok(false) => {
                let _ = fs::remove_file(&staged);
                return Ok(None);
            }
            Err(_) => {
                let _ = fs::remove_file(&staged);
                return Err(IdentityStoreError);
            }
        }
    }
    Ok(Some(NativeProfile {
        profile_name: record.profile_name,
        harness: record.harness,
        root: record.root,
        revision: input.revision.to_owned(),
        usage_source: input.usage_source.to_owned(),
        native_profile_id: record.native_profile_id,
        root_identity: record.root_identity,
        layout: input.layout.clone(),
        pin: record.pin,
        usable: usable && input.binding.is_some(),
    }))
}

/// Сверить секции `[go_profiles.*]` с устойчивыми личностями профилей.
///
/// Личность привязана к имени секции, харнессу и реальному корню (путь и
/// локальные `dev`/`ino`). Смена корня или харнесса, как и подмена каталога
/// корня, даёт новую случайную личность. Для привязки данных воркера и
/// отдельного агента Pi дополнительно закреплены ревизия и метаданные входа.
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
    let mut stored = match load_store(data_dir) {
        Ok(Some(store)) => store,
        Ok(None) => StoredStore::default(),
        Err(_) => {
            tracing::warn!(
                kind = "go_native_profiles_store_failed",
                "cannot read local native profile identities; withholding native catalog"
            );
            return Vec::new();
        }
    };
    let resolved = resolved_profiles(config);
    let lexical = layout_conflicts(&resolved);
    let anchor = layout_anchor(&resolved);
    let mut next = BTreeMap::new();
    let mut profiles = Vec::new();
    for (name, cfg) in &config.go_profiles {
        let Some(harness) = cfg.harness() else {
            continue;
        };
        let Some((root, layout)) = resolved.get(name) else {
            continue;
        };
        let (binding, policy_valid) = if lexical.contains(name) {
            (None, false)
        } else {
            match &anchor {
                Some(anchor) => {
                    let policy = layout.policy(harness, root, anchor, None);
                    (
                        policy.binding,
                        policy.valid && layout.check_worker(config, root),
                    )
                }
                None => (None, false),
            }
        };
        let existing = stored
            .profiles
            .get(name)
            .filter(|record| stored_profile_valid(record));
        let (record, usable) = merge_record(
            existing,
            &ProfileIdentityInput {
                data_dir,
                profile_name: name,
                harness,
                root,
                layout,
                revision: &cfg.revision,
                usage_source: &cfg.usage_source,
                binding: if policy_valid || *layout == Layout::Home {
                    binding
                } else {
                    None
                },
                #[cfg(test)]
                stage_hook: None,
            },
        );
        next.insert(name.clone(), record.clone());
        profiles.push(NativeProfile {
            profile_name: name.clone(),
            harness: harness.to_owned(),
            root: root.to_path_buf(),
            revision: cfg.revision.clone(),
            usage_source: cfg.usage_source.clone(),
            native_profile_id: record.native_profile_id,
            root_identity: record.root_identity,
            layout: layout.clone(),
            pin: record.pin,
            usable: usable && policy_valid && !lexical.contains(name),
        });
    }
    let mut changed = stored.profiles.len() != next.len();
    for (name, record) in &next {
        changed |= record_changed(stored.profiles.get(name), record);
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
        let staged = match stage_profiles(data_dir, &stored) {
            Ok(paths) => paths,
            Err(_) => {
                tracing::warn!(
                    kind = "go_native_profiles_store_failed",
                    "cannot persist local native profile identities; withholding native catalog"
                );
                return Vec::new();
            }
        };
        let fence = LiveCommitFence(live);
        match fence.commit_staged(&staged.0, &staged.1) {
            Ok(true) => sync_store_parent(&staged.1),
            Ok(false) => {
                let _ = fs::remove_file(&staged.0);
                return Vec::new();
            }
            Err(_) => {
                let _ = fs::remove_file(&staged.0);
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
        pending_profiles: Vec::new(),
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EvidenceStat {
    path: PathBuf,
    kind: u8,
    dev: u64,
    ino: u64,
    nlink: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    mode: u32,
}

/// Заметная локальная примета входа и моделей: только метаданные фиксированных
/// файлов и корня, без чтения содержимого и без обхода чужих каталогов.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LoginEvidence {
    entries: Vec<EvidenceStat>,
}

#[cfg(test)]
mod evidence_reads {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static READS: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn reset() {
        READS.store(0, Ordering::SeqCst);
    }

    pub(super) fn count() -> usize {
        READS.load(Ordering::SeqCst)
    }

    pub(super) fn note() {
        READS.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
pub fn reset_evidence_reads() {
    evidence_reads::reset();
}

#[cfg(test)]
pub fn evidence_reads() -> usize {
    evidence_reads::count()
}

fn note_evidence_read() {
    #[cfg(test)]
    evidence_reads::note();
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
        nlink: meta.nlink(),
        size: if directory { 0 } else { meta.size() },
        mtime: if directory { 0 } else { meta.mtime() },
        mtime_nsec: if directory { 0 } else { meta.mtime_nsec() },
        mode: meta.mode(),
    });
}

fn known_evidence_paths(harness: &str) -> &'static [&'static str] {
    match harness {
        "worker" => &[
            "data",
            "data/opencode",
            "credentials.changed",
            "data/opencode/auth.json",
            "data/opencode/opencode.db",
        ],
        "worker-config" => &[
            "auth.json",
            "opencode.json",
            "opencode.jsonc",
            "config.json",
        ],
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
    }
}

/// Ошибка наблюдения основного файла SQLite OpenCode: каталог или файл
/// недоступен либо подменён ссылкой/другим типом.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrimaryDatabaseError;

/// Наблюдение основного файла SQLite OpenCode без чтения содержимого:
/// только наличие, тип и dev/inode. Обычные записи и WAL/SHM не влияют.
pub fn observe_primary_database(
    harness: &str,
    root: &Path,
) -> Result<Option<PrimaryDatabaseIdentity>, PrimaryDatabaseError> {
    if !matches!(harness, "opencode" | "worker") {
        return Ok(None);
    }
    let path = database_path(harness, root);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(PrimaryDatabaseError);
            }
            Ok(Some(PrimaryDatabaseIdentity::Present {
                dev: meta.dev(),
                ino: meta.ino(),
            }))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(Some(PrimaryDatabaseIdentity::Absent))
        }
        Err(_) => Err(PrimaryDatabaseError),
    }
}

/// Снимок метаданных выбранного корня: сам корень и известные фиксированные
/// файлы входа и моделей харнесса. Содержимое не читается; ссылки не
/// раскрываются, а каталог корня не перечисляется.
pub fn login_evidence(harness: &str, root: &Path) -> LoginEvidence {
    note_evidence_read();
    let mut entries = Vec::new();
    push_stat(&mut entries, root);
    for relative in known_evidence_paths(harness) {
        push_stat(&mut entries, &root.join(relative));
    }
    LoginEvidence { entries }
}

fn is_database_related_path(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| matches!(name, "opencode.db" | "opencode.db-wal" | "opencode.db-shm"))
}

fn database_path(harness: &str, root: &Path) -> PathBuf {
    if harness == "worker" {
        root.join("data/opencode/opencode.db")
    } else {
        root.join(".local/share/opencode/opencode.db")
    }
}

fn push_database_identity(
    harness: &str,
    entries: &mut Vec<EvidenceStat>,
    root: &Path,
    identity: PrimaryDatabaseIdentity,
) {
    if let PrimaryDatabaseIdentity::Present { dev, ino } = identity {
        entries.push(EvidenceStat {
            path: database_path(harness, root),
            kind: 1,
            dev,
            ino,
            nlink: 0,
            size: 0,
            mtime: 0,
            mtime_nsec: 0,
            mode: 0,
        });
    }
}

/// Один снимок метаданных с подстановкой типизированной приметы основного
/// файла SQLite: фиксированные пути читаются один раз, без отдельного
/// повторного наблюдения базы для стабильности и фона.
pub fn login_evidence_with_database(
    harness: &str,
    root: &Path,
    database: Option<PrimaryDatabaseIdentity>,
) -> LoginEvidence {
    note_evidence_read();
    let mut entries = Vec::new();
    push_stat(&mut entries, root);
    let typed_database = matches!(harness, "opencode" | "worker")
        .then(|| database.unwrap_or(PrimaryDatabaseIdentity::Absent));
    for relative in known_evidence_paths(harness) {
        let path = root.join(relative);
        if typed_database.is_some() && is_database_related_path(&path) {
            continue;
        }
        push_stat(&mut entries, &path);
    }
    if let Some(identity) = typed_database {
        push_database_identity(harness, &mut entries, root, identity);
    }
    LoginEvidence { entries }
}

impl LoginEvidence {
    fn without_probe_volatile(mut self) -> Self {
        self.entries
            .retain(|entry| !is_database_related_path(&entry.path));
        self
    }

    fn without_volatile_size_time(mut self) -> Self {
        self.entries.retain(|entry| !is_sidecar_path(&entry.path));
        for entry in &mut self.entries {
            if is_primary_database_path(&entry.path) {
                entry.size = 0;
                entry.mtime = 0;
                entry.mtime_nsec = 0;
            }
        }
        self
    }
}

fn is_sidecar_path(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| matches!(name, "opencode.db-wal" | "opencode.db-shm"))
}

fn is_primary_database_path(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name == "opencode.db")
}

/// Метаданные без файлов SQLite, которые обычная проба OpenCode может менять
/// сама: сравнение до и после пробы не должно давать ложную инвалидацию.
pub fn stable_login_evidence(harness: &str, root: &Path) -> LoginEvidence {
    login_evidence(harness, root).without_probe_volatile()
}

/// Один пост-снимок: стабильная часть и фоновая примета выводятся из одного
/// чтения фиксированных путей с переданной типизированной приметой базы.
pub fn evidence_with_database(
    harness: &str,
    root: &Path,
    database: Option<PrimaryDatabaseIdentity>,
) -> (LoginEvidence, LoginEvidence) {
    let raw = login_evidence_with_database(harness, root, database);
    let stable = raw.clone().without_probe_volatile();
    let idle = raw.without_volatile_size_time();
    (stable, idle)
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

/// Открыть замок одного профиля в приватном каталоге аренды: без ссылки,
/// только обычный приватный файл владельца с единственной ссылкой.
fn open_profile_lock_file(data_dir: &Path, native_profile_id: &str) -> Option<(PathBuf, fs::File)> {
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
    if !meta.is_file()
        || meta.uid() != current_uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return None;
    }
    Some((path, file))
}

/// Имя пути всё ещё указывает на тот же открытый файл после взятия замка.
/// Замок живёт на открытом inode; подмена пути другим файлом до сверки
/// отклоняется. Удаление и пересоздание файла другим процессом с теми же
/// правами остаётся вне области защиты и запрещено для владельца каталога.
fn profile_lock_path_current(path: &Path, file: &fs::File) -> bool {
    let Ok(opened) = file.metadata() else {
        return false;
    };
    let Ok(named) = fs::symlink_metadata(path) else {
        return false;
    };
    named.file_type().is_file()
        && named.dev() == opened.dev()
        && named.ino() == opened.ino()
        && named.nlink() == 1
}

/// Взять неблокирующий исключительный замок профиля для каталога; занятый
/// замок — `None`. Исполнение удерживает разделяемый замок того же файла,
/// поэтому исключительный замок каталога конфликтует со всеми исполнениями.
pub fn acquire_profile_lease(
    data_dir: &Path,
    native_profile_id: &str,
) -> Option<NativeProfileLease> {
    let (path, file) = open_profile_lock_file(data_dir, native_profile_id)?;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) if profile_lock_path_current(&path, &file) => {
            Some(NativeProfileLease { _file: file })
        }
        _ => None,
    }
}

/// Причина отказа разделяемого замка исполнения подготовленного профиля.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExecutionProfileLeaseError {
    Busy,
    Unavailable,
}

/// Разделяемый неблокирующий замок исполнения того же файла профиля. Несколько
/// исполнений одного профиля сосуществуют, исключительный замок каталога их
/// исключает, а соседние профили независимы. Замок освобождается при удалении.
pub(crate) type NativeProfileExecutionLease = NativeProfileLease;

/// Проба данных воркера только читает каталог, не создавая сессию.
/// Совместимость с конкретной ревизией дополнительно проверяется у базы.
pub(crate) fn acquire_catalog_lease(
    data_dir: &Path,
    profile: &NativeProfile,
) -> Option<NativeProfileLease> {
    if profile.layout.worker() {
        acquire_profile_execution_lease(data_dir, &profile.native_profile_id).ok()
    } else {
        acquire_profile_lease(data_dir, &profile.native_profile_id)
    }
}

/// Взять разделяемый неблокирующий замок исполнения профиля. Ожидания нет:
/// занятый каталогом или повреждённый замок дают немедленный безопасный отказ.
/// Замок привязан к открытому inode, а путь после взятия сверяется по dev/ino.
pub(crate) fn acquire_profile_execution_lease(
    data_dir: &Path,
    native_profile_id: &str,
) -> Result<NativeProfileExecutionLease, ExecutionProfileLeaseError> {
    let (path, file) = open_profile_lock_file(data_dir, native_profile_id)
        .ok_or(ExecutionProfileLeaseError::Unavailable)?;
    match flock(&file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {}
        Err(Errno::WOULDBLOCK) => return Err(ExecutionProfileLeaseError::Busy),
        Err(_) => return Err(ExecutionProfileLeaseError::Unavailable),
    }
    if !profile_lock_path_current(&path, &file) {
        return Err(ExecutionProfileLeaseError::Unavailable);
    }
    Ok(NativeProfileExecutionLease { _file: file })
}

#[cfg(test)]
#[path = "go_native_policy_test.rs"]
mod policy_tests;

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
                opencode_worker_data: false,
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
