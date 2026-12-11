use std::{net::IpAddr, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    cli::TlsMode,
    error::CtlError,
    layout::Layout,
    ops::{self, OpId},
};

pub const FORMAT: u32 = 1;

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Components {
    #[serde(default)]
    pub postgres: bool,
    #[serde(default)]
    pub hub: bool,
    #[serde(default)]
    pub web: bool,
    #[serde(default)]
    pub caddy: bool,
    #[serde(default)]
    pub worker: bool,
    #[serde(default)]
    pub host_agent: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CloudKeyReceipt {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub sha256: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    #[serde(default)]
    pub ctime: i64,
    #[serde(default)]
    pub ctime_nsec: i64,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default)]
    pub mtime_nsec: i64,
}

/// Подтверждение созданной установщиком строки подключения роли compose. Времена
/// изменения не хранятся: `chown` на шаге подготовки меняет ctime, не меняя ни inode,
/// ни содержимого. Идентичность дают устройство, inode, размер, владелец и хеш.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DbRoleReceipt {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub sha256: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl DbRoleReceipt {
    pub fn matches_metadata(&self, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        meta.file_type().is_file()
            && meta.dev() == self.device
            && meta.ino() == self.inode
            && meta.len() == self.size
            && meta.uid() == self.uid
            && meta.gid() == self.gid
            && (meta.mode() & 0o777) == self.mode
    }

    pub fn matches(&self, meta: &std::fs::Metadata, sha256: &str) -> bool {
        self.matches_metadata(meta) && self.sha256 == sha256
    }

    /// Та же запись после законной смены группы: устройство, inode, размер, хеш,
    /// владелец и права те же, меняется только gid.
    pub fn matches_identity_after_chown(&self, meta: &std::fs::Metadata, sha256: &str) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        meta.file_type().is_file()
            && meta.dev() == self.device
            && meta.ino() == self.inode
            && meta.len() == self.size
            && meta.uid() == self.uid
            && (meta.mode() & 0o777) == self.mode
            && self.sha256 == sha256
    }

    pub fn of(meta: &std::fs::Metadata, sha256: String) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            sha256,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o777,
        }
    }
}

/// Ход создания пароля роли compose. `Pending` хранит только хеш канонической строки
/// и позволяет пережить сбой между записью файла и подтверждением: принять файл можно,
/// лишь если его байты дают тот же хеш. Пароль и строка подключения в записи не хранятся.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DbRoleCredential {
    Pending { sha256: String },
    Ready { receipt: DbRoleReceipt },
}

impl CloudKeyReceipt {
    /// Совпадает ли текущий файл с записанным созданием по метаданным, без чтения
    /// содержимого. Идентичность включает inode и времена изменения: подмена другим
    /// файлом с теми же правами не считается прежней копией.
    pub fn matches_metadata(&self, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        meta.file_type().is_file()
            && meta.dev() == self.device
            && meta.ino() == self.inode
            && meta.len() == self.size
            && meta.uid() == self.uid
            && meta.gid() == self.gid
            && (meta.mode() & 0o777) == self.mode
            && meta.ctime() == self.ctime
            && meta.ctime_nsec() == self.ctime_nsec
            && meta.mtime() == self.mtime
            && meta.mtime_nsec() == self.mtime_nsec
    }

    /// То же с проверкой содержимого. Метаданные проверяются отдельно до чтения.
    pub fn matches(&self, meta: &std::fs::Metadata, sha256: &str) -> bool {
        self.matches_metadata(meta) && sha256 == self.sha256
    }

    /// Снимок текущего файла после проверки его содержимого.
    pub fn of(meta: &std::fs::Metadata, sha256: String) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            sha256,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o777,
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
}

/// Намерение опубликовать копию секрета: временный файл уже получил владельца, права и
/// проверенные байты, но имя ещё не видно. Запись операции хранит его до подтверждения,
/// чтобы сбой между переименованием и receipt не оставил чужой файл без доказательства.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StagedSecretIntent {
    pub path: PathBuf,
    pub temp: PathBuf,
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub sha256: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl StagedSecretIntent {
    pub fn of(path: PathBuf, temp: PathBuf, meta: &std::fs::Metadata, sha256: String) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            path,
            temp,
            device: meta.dev(),
            inode: meta.ino(),
            size: meta.len(),
            sha256,
            uid: meta.uid(),
            gid: meta.gid(),
            mode: meta.mode() & 0o777,
        }
    }

    /// Имя может быть опубликовано, а ctime/mtime — измениться; владелец и группа
    /// проверяются отдельно по ожидаемым uid/gid. Совпадение устройства, inode, размера
    /// и хеша доказывает тот же файл.
    pub fn matches(&self, meta: &std::fs::Metadata, sha256: &str) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        meta.is_file()
            && meta.dev() == self.device
            && meta.ino() == self.inode
            && meta.len() == self.size
            && sha256 == self.sha256
    }

    /// Временный файл мог быть недописан: для него достаточно совпадения inode,
    /// которое записано до первых байт секрета.
    pub fn matches_temp(&self, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        meta.is_file() && meta.dev() == self.device && meta.ino() == self.inode
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InstallState {
    pub format: u32,
    #[serde(default)]
    pub components: Components,
    #[serde(default)]
    pub tls: Option<TlsMode>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub grpc_endpoint: Option<String>,
    /// Адрес публикации gRPC на хосте; `None` — все адреса. Перенос ставит адрес,
    /// который слушал нативный хаб, чтобы порт не оказался шире прежнего.
    #[serde(default)]
    pub grpc_publish_ip: Option<IpAddr>,
    /// Адрес публикации порта Caddy в режиме `external`; `None` — все адреса.
    #[serde(default)]
    pub http_publish_ip: Option<IpAddr>,
    #[serde(default)]
    pub front_ip: Option<IpAddr>,
    /// Логин владельца для входа по паролю (`[http].owner_login`).
    #[serde(default)]
    pub owner_login: Option<String>,
    /// Имена и адреса в SAN сертификата gRPC хаба, кроме `localhost` и `127.0.0.1`.
    #[serde(default)]
    pub hub_names: Vec<String>,
    /// Учётная запись и домашний каталог воркера на этом хосте, если он ставился.
    #[serde(default)]
    pub worker_user: Option<String>,
    #[serde(default)]
    pub worker_home: Option<PathBuf>,
    /// Сокет нативной службы распознавания речи, если она есть на хосте.
    #[serde(default)]
    pub speech_socket: Option<PathBuf>,
    /// Группа сокета речи: контейнер получает её в `group_add`, когда она не равна его gid.
    #[serde(default)]
    pub speech_gid: Option<u32>,
    /// Каталог данных, унаследованный от нативной установки: монтируется в контейнер по
    /// тому же пути, чтобы хаб писал в те же файлы и после переноса.
    #[serde(default)]
    pub attachments_dir: Option<PathBuf>,
    #[serde(default)]
    pub geoip_dir: Option<PathBuf>,
    /// Старый путь ключа уведомлений (Gotify), смонтированный только на чтение. Новый
    /// перенос кладёт копию в каталог конфигурации хаба и это поле не заполняет.
    #[serde(default)]
    pub notify_token_file: Option<PathBuf>,
    /// Подтверждение созданной установщиком копии ключа Gotify: без него существующий
    /// файл не перезаписывается и не удаляется.
    #[serde(default)]
    pub notify_token_receipt: Option<CloudKeyReceipt>,
    /// Подтверждение созданной установщиком копии ключа справочных данных Artificial
    /// Analysis: без него существующий файл не перезаписывается и не удаляется.
    #[serde(default)]
    pub model_benchmarks_key_receipt: Option<CloudKeyReceipt>,
    /// Копия ключа справочных данных Artificial Analysis, принятая из нативной
    /// установки. Лежит в отдельном каталоге установщика и монтируется файлом только
    /// службе `hub`, на чтение.
    #[serde(default)]
    pub model_benchmarks_key_file: Option<PathBuf>,
    /// Каталог копии ключа справочных данных создан этой установкой: только его пустым
    /// может убрать очистка; чужой или неустановленный каталог не удаляется.
    #[serde(default)]
    pub model_benchmarks_key_dir_created: bool,
    /// Копия ключа облачных раннеров, принятая из нативной установки. Лежит в личном
    /// каталоге установщика и монтируется только хабу, на чтение. Сам по себе путь не
    /// доказывает создание: доказательство — `cloud_key_receipt`.
    #[serde(default)]
    pub cloud_key_file: Option<PathBuf>,
    /// Подтверждение фактически созданной копии ключа: устройство, inode, размер, хеш,
    /// владелец и права. Без него существующий файл не перезаписывается и не удаляется.
    #[serde(default)]
    pub cloud_key_receipt: Option<CloudKeyReceipt>,
    /// Каталог `cloud-key` создан этой установкой. Только тогда `--purge` может убрать
    /// его пустым; чужой или неустановленный каталог не удаляется.
    #[serde(default)]
    pub cloud_key_dir_created: bool,
    /// Подтверждение созданной установщиком строки подключения роли compose. Пустой
    /// пароль нативного источника не даёт доказательства: без этой записи готовый
    /// `hub/db.url` считается чужим и не перезаписывается.
    #[serde(default)]
    pub db_role_credential: Option<DbRoleCredential>,
    /// Каталог внешнего манифеста, записанный установкой: проверяется против раскладки.
    #[serde(default)]
    pub manifest_dir: Option<PathBuf>,
    pub hub_uid: u32,
    pub hub_gid: u32,
    #[serde(default)]
    pub created_paths: Vec<PathBuf>,
    #[serde(default)]
    pub adopted_paths: Vec<PathBuf>,
}

impl InstallState {
    pub fn load(layout: &Layout) -> Result<Option<Self>, CtlError> {
        let path = layout.install_toml();
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(toml::from_str(&text)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn save(&self, layout: &Layout) -> Result<(), CtlError> {
        // install.toml только для root: в нём пути, которые удаляет uninstall.
        let text = toml::to_string_pretty(self)?;
        crate::fsx::write_atomic_mode(&layout.install_toml(), text.as_bytes(), 0o600)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostClass {
    Fresh,
    Partial(OpId),
    Retained,
    NativeInstall,
}

pub fn classify_hub(layout: &Layout) -> Result<HostClass, CtlError> {
    // Прерванная операция важнее остальных признаков: её надо продолжить или объявить неоднозначной.
    if let Some(rec) = ops::unfinished(&layout.ops_dir())? {
        return Ok(HostClass::Partial(rec.id));
    }
    let native = layout.root.join("etc/canterlot/hub.toml").is_file()
        && layout
            .root
            .join("opt/canterlot/current/bin/canterlot-hub")
            .is_file();
    let managed = layout.install_toml().is_file();
    if native && !managed {
        return Ok(HostClass::NativeInstall);
    }
    if managed
        || layout.pg_data().exists()
        || layout.hub_data().exists()
        || layout.manifest_dir().exists()
    {
        return Ok(HostClass::Retained);
    }
    Ok(HostClass::Fresh)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerClass {
    Fresh,
    Installed,
    Partial(OpId),
}

pub fn classify_worker(layout: &Layout) -> Result<WorkerClass, CtlError> {
    if let Some(rec) = ops::unfinished(&layout.worker_ops_dir())? {
        return Ok(WorkerClass::Partial(rec.id));
    }
    let config = layout.worker_config_dir();
    if config.join("worker.toml").is_file()
        && config.join("token").is_file()
        && layout.worker_unit().is_file()
    {
        return Ok(WorkerClass::Installed);
    }
    Ok(WorkerClass::Fresh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::Version,
        ops::{self, OpKind},
    };

    fn layout(root: &std::path::Path) -> Layout {
        Layout::new(root.to_path_buf(), Some(root.join("home")))
    }

    #[test]
    fn classify_fresh() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(classify_hub(&layout(dir.path())).unwrap(), HostClass::Fresh);
        assert_eq!(
            classify_worker(&layout(dir.path())).unwrap(),
            WorkerClass::Fresh
        );
    }

    #[test]
    fn classify_retained_after_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        fs_create(&layout.pg_data());
        fs_create(&layout.manifest_dir());
        assert_eq!(classify_hub(&layout).unwrap(), HostClass::Retained);
    }

    #[test]
    fn classify_partial_from_op_record() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let rec = ops::begin(
            &layout.ops_dir(),
            ops::OpRecord::new(OpKind::Install, Some(Version::parse("1.2.3").unwrap())),
        )
        .unwrap();
        assert_eq!(classify_hub(&layout).unwrap(), HostClass::Partial(rec.id));
    }

    #[test]
    fn classify_native_install() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        fs_create(layout.root.join("etc/canterlot/hub.toml").parent().unwrap());
        std::fs::write(layout.root.join("etc/canterlot/hub.toml"), b"").unwrap();
        fs_create(&layout.root.join("opt/canterlot/current/bin"));
        std::fs::write(
            layout.root.join("opt/canterlot/current/bin/canterlot-hub"),
            b"",
        )
        .unwrap();
        assert_eq!(classify_hub(&layout).unwrap(), HostClass::NativeInstall);
    }

    #[test]
    fn a_state_written_before_the_cloud_key_field_still_loads() {
        let state: InstallState =
            toml::from_str("format = 1\nhub_uid = 980\nhub_gid = 980\n").unwrap();
        assert_eq!(state.cloud_key_file, None);
        assert_eq!(state.cloud_key_receipt, None);
        assert_eq!(state.notify_token_file, None);
        assert_eq!(state.notify_token_receipt, None);
        assert_eq!(state.model_benchmarks_key_receipt, None);
        assert_eq!(state.model_benchmarks_key_file, None);
        assert!(!state.model_benchmarks_key_dir_created);
        assert!(state.adopted_paths.is_empty());
    }

    #[test]
    fn classify_worker_installed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        fs_create(&layout.worker_config_dir());
        std::fs::write(layout.worker_config_dir().join("worker.toml"), b"").unwrap();
        std::fs::write(layout.worker_config_dir().join("token"), b"").unwrap();
        fs_create(layout.worker_unit().parent().unwrap());
        std::fs::write(layout.worker_unit(), b"").unwrap();
        assert_eq!(classify_worker(&layout).unwrap(), WorkerClass::Installed);
    }

    fn fs_create(path: &std::path::Path) {
        std::fs::create_dir_all(path).unwrap();
    }
}
