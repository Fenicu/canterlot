//! Чтение глобальных инструкций владельца для экрана «Как у владельца».
//! Запрос называет только вид, для памяти — идентификатор проекта из обзора
//! и имя файла, никогда путь. Пути строятся из фиксированного списка,
//! проверяются канонизацией и не выходят за разрешённые каталоги.
//! Глобальный файл и файл памяти ссылкой не бывают: ссылка вместо настоящего
//! файла не читается и видна с причиной `symlink`. Путь открывается ровно один
//! раз с `O_NOFOLLOW` и `O_NONBLOCK`, все проверки — только по дескриптору
//! (`fstat`: обычный файл, одна жёсткая ссылка, владелец-процесс), читается
//! только из него: подмена между проверкой и чтением невозможна.
//!
//! Подтверждённые пути CLI:
//! - Claude Code: пользовательский `~/.claude/CLAUDE.md` (или `CLAUDE_CONFIG_DIR`,
//!   если задан абсолютным путём) и `~/CLAUDE.md` выше рабочего каталога
//!   (документация Claude Code «How Claude remembers your project»: таблица
//!   областей и раздел «How CLAUDE.md files load» — файлы текущего каталога
//!   и всех каталогов выше него, пользовательский уровень `~/.claude/CLAUDE.md`).
//!   Память — `~/.claude/projects/<project>/memory/` с индексом `MEMORY.md`
//!   (раздел «Storage location» той же страницы).
//! - Codex: `$CODEX_HOME/AGENTS.md` (по умолчанию `~/.codex/AGENTS.md`),
//!   при наличии `AGENTS.override.md` он читается вместо него (документация
//!   Codex «Custom instructions with AGENTS.md»: глобальная область, порядок
//!   `AGENTS.override.md`, затем `AGENTS.md`).
//! - OpenCode: `~/.config/opencode/AGENTS.md` (документация OpenCode V2
//!   «Instructions»: блок Scope с примером глобального файла).

use super::nofollow;
use canterlot_proto::worker::v1::{
    OwnerFileMeta, OwnerInstructionsFile, OwnerInstructionsOverview, OwnerMemoryFile,
    OwnerMemoryProject, ProjectFile,
};
use sha2::{Digest as _, Sha256};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Урезанный файл: не больше 256 КиБ содержимого.
pub const MAX_OWNER_FILE_BYTES: usize = 256 * 1024;
pub const TRUNCATED_MARKER: &str = "\n…[truncated]";

/// Отпечаток содержимого для сравнения при записи; `absent` — файла нет.
/// В обзоре и чтении отпечаток считается по показанному куску (не больше лимита),
/// поэтому слишком большой файл помечается `truncated` и не редактируется в PWA.
pub const DIGEST_ABSENT: &str = "absent";

// Коды отказа записи. Наружу их отдаёт API; тексты в API свои.
pub const CODE_CHANGED_ON_DISK: &str = "changed_on_disk";
pub const CODE_TOO_LARGE: &str = "too_large";
pub const CODE_NOT_UTF8: &str = "invalid_encoding";
pub const CODE_SYMLINK: &str = "symlink";
pub const CODE_NOT_REGULAR: &str = "not_regular";
pub const CODE_OUTSIDE_ROOT: &str = "outside_root";
pub const CODE_PARENT_MISSING: &str = "parent_missing";
pub const CODE_CREATE_NOT_ALLOWED: &str = "create_not_allowed";
pub const CODE_IO: &str = "io";
pub const CODE_INVALID: &str = "invalid";

/// Имена проектных файлов инструкций; у проекта их три в каждом каталоге цепочки.
const PROJECT_NAMES: &[&str] = &["CLAUDE.md", "AGENTS.md", "AGENTS.override.md"];
/// Сколько каталогов выше рабочего просматривается: защита от бесконечной цепочки
/// при повреждённом пути. Репозиторий рядом, поэтому лимита хватает с запасом.
const MAX_PROJECT_DEPTH: usize = 64;

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// SHA-256 содержимого в нижнем hex.
pub fn content_digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
/// Сколько проектов памяти и файлов в проекте отдаёт обзор.
pub const MAX_MEMORY_PROJECTS: usize = 200;
pub const MAX_MEMORY_FILES: usize = 50;
/// Сколько записей каталога просматривается: ограничиваются просмотренные,
/// а не только принятые, иначе каталог мусора сканировался бы без конца.
const MAX_SCANNED_ENTRIES: usize = 1000;

/// Виды запроса: обзор и шесть глобальных файлов плюс два вида памяти.
pub const KIND_OVERVIEW: &str = "overview";
pub const KIND_CLAUDE_USER: &str = "claude_user";
pub const KIND_CLAUDE_HOME: &str = "claude_home";
pub const KIND_CODEX_GLOBAL: &str = "codex_global";
pub const KIND_CODEX_OVERRIDE: &str = "codex_override";
pub const KIND_OPENCODE_GLOBAL: &str = "opencode_global";
pub const KIND_MEMORY_INDEX: &str = "memory_index";
pub const KIND_MEMORY_FILE: &str = "memory_file";

/// Причина отказа в показе при `present = false`: файл оказался ссылкой.
pub const REASON_SYMLINK: &str = "symlink";

/// Имена файлов, которые никогда не отдаются, даже при совпадении каталога.
const DENIED_NAMES: &[&str] = &[".credentials.json", "credentials.json", "auth.json", ".env"];

/// Корни, из которых строятся разрешённые пути.
#[derive(Clone, Debug)]
pub struct OwnerRoots {
    pub home: PathBuf,
    pub claude_config_dir: PathBuf,
    pub codex_home: PathBuf,
    pub opencode_config_dir: PathBuf,
    /// Воркер без таблицы `[claude_code]` Claude Code игнорирует: его файлы не показываются
    /// в обзоре и не читаются.
    pub claude_enabled: bool,
}

impl OwnerRoots {
    /// Тестовый шов: все корни заданы явно.
    pub fn new(
        home: PathBuf,
        claude_config_dir: PathBuf,
        codex_home: PathBuf,
        opencode_config_dir: PathBuf,
    ) -> Self {
        Self {
            home,
            claude_config_dir,
            codex_home,
            opencode_config_dir,
            claude_enabled: true,
        }
    }

    /// Выключает все пути Claude Code.
    pub fn without_claude(mut self) -> Self {
        self.claude_enabled = false;
        self
    }

    fn is_claude_kind(kind: &str) -> bool {
        matches!(
            kind,
            KIND_CLAUDE_USER | KIND_CLAUDE_HOME | KIND_MEMORY_INDEX | KIND_MEMORY_FILE
        )
    }

    pub fn from_env(
        home: &Path,
        env: &[(OsString, OsString)],
        codex_owner_home: Option<&Path>,
        opencode_owner_config: Option<&Path>,
    ) -> Self {
        let get = |key: &str| {
            env.iter()
                .rev()
                .find(|(name, _)| name.to_string_lossy() == key)
                .map(|(_, value)| PathBuf::from(value))
        };
        let claude_config_dir = get("CLAUDE_CONFIG_DIR")
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".claude"));
        let codex_home = codex_owner_home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| get("CODEX_HOME").unwrap_or_else(|| home.join(".codex")));
        let opencode_config_dir =
            opencode_owner_config
                .map(Path::to_path_buf)
                .unwrap_or_else(|| {
                    get("XDG_CONFIG_HOME")
                        .map(|dir| Path::new(&dir).join("opencode"))
                        .unwrap_or_else(|| home.join(".config/opencode"))
                });
        Self {
            home: home.to_path_buf(),
            claude_config_dir,
            codex_home,
            opencode_config_dir,
            claude_enabled: true,
        }
    }
}

pub(crate) fn denied_name(name: &str) -> bool {
    DENIED_NAMES.contains(&name)
        || name.ends_with(".sqlite")
        || name.ends_with(".sqlite-wal")
        || name.ends_with(".sqlite-shm")
        || name.ends_with(".sqlite-journal")
        || name.ends_with(".lock")
}

fn valid_project(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-' || b == b'=')
        && id != "."
        && id != ".."
}

fn valid_memory_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
        && name.ends_with(".md")
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        && !denied_name(name)
}

pub(crate) fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn canonical_base(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Канонический путь остаётся внутри разрешённого каталога.
pub(crate) fn inside(canonical: &Path, base: &Path) -> bool {
    canonical == base || canonical.starts_with(base)
}

/// Исход чтения: текст, отсутствие или отказ из-за ссылки.
pub(crate) enum ReadOutcome {
    Text {
        text: String,
        size: u64,
        mtime: u64,
        truncated: bool,
        digest: String,
    },
    Absent,
    Symlink,
}

/// Все проверки файла — только по дескриптору: обычный файл, единственная
/// жёсткая ссылка и владелец-процесс. Жёсткая ссылка на чужой файл
/// неотличима по пути, поэтому счётчик ссылок проверяется здесь.
fn verified_meta(file: &std::fs::File) -> Option<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.nlink() == 1 && meta.uid() == rustix::process::getuid().as_raw())
        .then_some(meta)
}

/// Открыть ожидаемый путь и проверить дескриптор. Единственная проверка
/// по пути — родительский каталог до открытия; дальше только дескриптор.
fn open_checked(
    expected: &Path,
    base: &Path,
) -> Result<(std::fs::File, std::fs::Metadata), ReadOutcome> {
    let (Some(parent), Some(name)) = (expected.parent(), expected.file_name()) else {
        return Err(ReadOutcome::Absent);
    };
    let Some(name) = name.to_str() else {
        return Err(ReadOutcome::Absent);
    };
    if denied_name(name) {
        return Err(ReadOutcome::Absent);
    }
    let Ok(parent_canon) = std::fs::canonicalize(parent) else {
        return Err(ReadOutcome::Absent);
    };
    if !inside(&parent_canon, base) {
        return Err(ReadOutcome::Absent);
    }
    // Открывается проверенный раскрытый родитель, финал от его дескриптора:
    // родитель, подменённый ссылкой после проверки, за базу не выведет.
    let Ok(parent_fd) = nofollow::open_dir(&parent_canon) else {
        return Err(ReadOutcome::Absent);
    };
    let file = match nofollow::open_file(&parent_fd, name) {
        Ok(file) => file,
        Err(error) if nofollow::is_link_error(error) => return Err(ReadOutcome::Symlink),
        Err(_) => return Err(ReadOutcome::Absent),
    };
    match verified_meta(&file) {
        Some(handle) => Ok((file, handle)),
        None => Err(ReadOutcome::Absent),
    }
}

/// Прочитать обычный текстовый файл с лимитом и проверками. Ссылка —
/// отдельный исход с причиной, а не молчаливое отсутствие: настоящий
/// глобальный файл или файл памяти ссылкой никогда не бывает.
pub(crate) fn read_text(expected: &Path, base: &Path) -> ReadOutcome {
    use std::io::Read as _;
    let (file, handle) = match open_checked(expected, base) {
        Ok(opened) => opened,
        Err(outcome) => return outcome,
    };
    let size = handle.len();
    let mtime = mtime_ms(&handle);
    // Читать не больше лимита с запасом в байт: признак усечения виден
    // без загрузки огромного файла в память целиком.
    let mut capped = Vec::new();
    if file
        .take(MAX_OWNER_FILE_BYTES as u64 + 1)
        .read_to_end(&mut capped)
        .is_err()
    {
        return ReadOutcome::Absent;
    }
    if capped.contains(&0) {
        return ReadOutcome::Absent;
    }
    let truncated = capped.len() > MAX_OWNER_FILE_BYTES;
    let served = capped.len().min(MAX_OWNER_FILE_BYTES);
    let digest = content_digest(&capped[..served]);
    capped.truncate(MAX_OWNER_FILE_BYTES);
    let text = match std::str::from_utf8(&capped) {
        Ok(text) => text.to_owned(),
        // Недописанная последовательность ровно на срезе усечения: обрезать
        // по границе и показать начало. Любая другая порча — не текст, отказ.
        Err(error) if truncated && error.error_len().is_none() => {
            match std::str::from_utf8(&capped[..error.valid_up_to()]) {
                Ok(head) => head.to_owned(),
                Err(_) => return ReadOutcome::Absent,
            }
        }
        Err(_) => return ReadOutcome::Absent,
    };
    let mut text = text;
    if truncated {
        text.push_str(TRUNCATED_MARKER);
    }
    ReadOutcome::Text {
        text,
        size,
        mtime,
        truncated,
        digest,
    }
}

/// Текущее состояние файла назначения: только обычный файл с одной жёсткой ссылкой
/// и владельцем-процессом. Ссылка и всё остальное — отказ с кодом.
pub(crate) struct Located {
    parent_fd: std::os::fd::OwnedFd,
    name: String,
    existing: Option<std::fs::File>,
    meta: Option<std::fs::Metadata>,
}

pub(crate) fn locate(
    expected: &Path,
    base: &Path,
    strict_parent: bool,
) -> Result<Located, &'static str> {
    let Some(parent) = expected.parent() else {
        return Err(CODE_OUTSIDE_ROOT);
    };
    let Some(name) = expected.file_name().and_then(|name| name.to_str()) else {
        return Err(CODE_OUTSIDE_ROOT);
    };
    if denied_name(name) {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let Ok(parent_canon) = std::fs::canonicalize(parent) else {
        return Err(CODE_PARENT_MISSING);
    };
    // Проектный кандидат обязан лежать ровно в ожидаемом каталоге: ссылка
    // в цепочке увела бы его в чужое место.
    if strict_parent && parent_canon != parent {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let Ok(base_canon) = std::fs::canonicalize(base) else {
        return Err(CODE_OUTSIDE_ROOT);
    };
    if !inside(&parent_canon, &base_canon) {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let parent_fd = nofollow::open_dir(&parent_canon).map_err(|_| CODE_OUTSIDE_ROOT)?;
    match nofollow::open_file(&parent_fd, name) {
        Ok(file) => {
            let Some(meta) = verified_meta(&file) else {
                return Err(CODE_NOT_REGULAR);
            };
            Ok(Located {
                parent_fd,
                name: name.to_owned(),
                existing: Some(file),
                meta: Some(meta),
            })
        }
        Err(error) if nofollow::is_link_error(error) => Err(CODE_SYMLINK),
        Err(error) if error == rustix::io::Errno::NOENT => Ok(Located {
            parent_fd,
            name: name.to_owned(),
            existing: None,
            meta: None,
        }),
        Err(_) => Err(CODE_NOT_REGULAR),
    }
}

/// Отпечаток прочитанного файла: те же байты, что отдаёт чтение (не больше лимита).
fn existing_digest(file: &mut std::fs::File) -> Result<String, &'static str> {
    use std::io::Read as _;
    let mut capped = Vec::new();
    file.take(MAX_OWNER_FILE_BYTES as u64 + 1)
        .read_to_end(&mut capped)
        .map_err(|_| CODE_IO)?;
    let served = capped.len().min(MAX_OWNER_FILE_BYTES);
    Ok(content_digest(&capped[..served]))
}

pub(crate) fn new_file_mode(meta: Option<&std::fs::Metadata>) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    meta.map(|meta| meta.permissions().mode() & 0o7777)
        .unwrap_or(0o644)
}

fn atomic_replace(
    parent_fd: &std::os::fd::OwnedFd,
    name: &str,
    mode: u32,
    bytes: &[u8],
) -> Result<(), &'static str> {
    atomic_replace_with(parent_fd, name, mode, bytes, false)
}

fn atomic_replace_with(
    parent_fd: &std::os::fd::OwnedFd,
    name: &str,
    mode: u32,
    bytes: &[u8],
    fail_before_rename: bool,
) -> Result<(), &'static str> {
    use std::io::Write as _;
    // Временный файл в том же каталоге: rename атомарен, а неудача убирает его.
    let temporary = format!(".canterlot-{}.tmp", uuid::Uuid::now_v7());
    let result = (|| {
        let mut file = nofollow::create_file(parent_fd, &temporary, mode).map_err(|_| CODE_IO)?;
        file.write_all(bytes).map_err(|_| CODE_IO)?;
        file.sync_all().map_err(|_| CODE_IO)?;
        drop(file);
        if fail_before_rename {
            return Err(CODE_IO);
        }
        nofollow::rename_at(parent_fd, &temporary, name).map_err(|_| CODE_IO)?;
        nofollow::sync_dir(parent_fd).map_err(|_| CODE_IO)?;
        Ok(())
    })();
    if result.is_err() {
        nofollow::unlink_at(parent_fd, &temporary);
    }
    result
}

/// Результат записи: успех с новым отпечатком либо отказ с кодом.
pub struct WriteOutcome {
    pub path: String,
    pub ok: bool,
    pub digest: String,
    pub size: u64,
    pub mtime_ms: u64,
    pub code: &'static str,
    pub current_digest: String,
}

impl WriteOutcome {
    fn refused(path: String, code: &'static str, current_digest: String) -> Self {
        Self {
            path,
            ok: false,
            digest: String::new(),
            size: 0,
            mtime_ms: 0,
            code,
            current_digest,
        }
    }
}

/// Общая запись после проверки цели: конфликт по отпечатку, атомарная замена,
/// сохранение режима, отказ на создание там, где нельзя.
pub(crate) fn write_at(
    expected: &Path,
    base: &Path,
    strict_parent: bool,
    base_digest: &str,
    bytes: &[u8],
    allow_create: bool,
) -> WriteOutcome {
    let display = expected.to_string_lossy().into_owned();
    let mut located = match locate(expected, base, strict_parent) {
        Ok(located) => located,
        Err(code) => return WriteOutcome::refused(display, code, DIGEST_ABSENT.into()),
    };
    let current = match located.existing.as_mut() {
        Some(file) => match existing_digest(file) {
            Ok(digest) => digest,
            Err(code) => return WriteOutcome::refused(display, code, DIGEST_ABSENT.into()),
        },
        None => DIGEST_ABSENT.to_owned(),
    };
    if current != base_digest {
        return WriteOutcome::refused(display, CODE_CHANGED_ON_DISK, current);
    }
    if located.existing.is_none() && !allow_create {
        return WriteOutcome::refused(display, CODE_CREATE_NOT_ALLOWED, current);
    }
    let mode = new_file_mode(located.meta.as_ref());
    if let Err(code) = atomic_replace(&located.parent_fd, &located.name, mode, bytes) {
        return WriteOutcome::refused(display, code, current);
    }
    let (size, mtime_ms) = match nofollow::open_file(&located.parent_fd, &located.name)
        .ok()
        .and_then(|file| verified_meta(&file))
    {
        Some(meta) => (meta.len(), mtime_ms(&meta)),
        None => (bytes.len() as u64, 0),
    };
    WriteOutcome {
        path: display,
        ok: true,
        digest: content_digest(bytes),
        size,
        mtime_ms,
        code: "",
        current_digest: String::new(),
    }
}

/// Запись глобального файла: вид из фиксированного списка, путь строит воркер.
pub fn write_global_bytes(
    kind: &str,
    content: &[u8],
    base_digest: &str,
    roots: &OwnerRoots,
) -> WriteOutcome {
    let path = expected_path(kind, roots)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !roots.claude_enabled && OwnerRoots::is_claude_kind(kind) {
        return WriteOutcome::refused(path, CODE_INVALID, DIGEST_ABSENT.into());
    }
    let Some(expected) = expected_path(kind, roots) else {
        return WriteOutcome::refused(path, CODE_INVALID, DIGEST_ABSENT.into());
    };
    if matches!(kind, KIND_MEMORY_INDEX | KIND_MEMORY_FILE) {
        return WriteOutcome::refused(path, CODE_INVALID, DIGEST_ABSENT.into());
    }
    if content.len() > MAX_OWNER_FILE_BYTES {
        return WriteOutcome::refused(path, CODE_TOO_LARGE, DIGEST_ABSENT.into());
    }
    let text = match std::str::from_utf8(content) {
        Ok(text) if !content.contains(&0) => text,
        _ => return WriteOutcome::refused(path, CODE_NOT_UTF8, DIGEST_ABSENT.into()),
    };
    let base = global_base(kind, roots).unwrap_or_else(|| expected.clone());
    write_at(&expected, &base, false, base_digest, text.as_bytes(), true)
}

pub fn write_global(
    kind: &str,
    content: &str,
    base_digest: &str,
    roots: &OwnerRoots,
) -> WriteOutcome {
    write_global_bytes(kind, content.as_bytes(), base_digest, roots)
}

/// Ожидаемый путь глобального файла без чтения.
fn expected_path(kind: &str, roots: &OwnerRoots) -> Option<PathBuf> {
    match kind {
        KIND_CLAUDE_USER => Some(roots.claude_config_dir.join("CLAUDE.md")),
        KIND_CLAUDE_HOME => Some(roots.home.join("CLAUDE.md")),
        KIND_CODEX_GLOBAL => Some(roots.codex_home.join("AGENTS.md")),
        KIND_CODEX_OVERRIDE => Some(roots.codex_home.join("AGENTS.override.md")),
        KIND_OPENCODE_GLOBAL => Some(roots.opencode_config_dir.join("AGENTS.md")),
        _ => None,
    }
}

/// База, внутри которой должен остаться канонический путь глобального файла.
fn global_base(kind: &str, roots: &OwnerRoots) -> Option<PathBuf> {
    match kind {
        KIND_CLAUDE_USER => Some(roots.claude_config_dir.clone()),
        KIND_CLAUDE_HOME => Some(roots.home.clone()),
        KIND_CODEX_GLOBAL | KIND_CODEX_OVERRIDE => Some(roots.codex_home.clone()),
        KIND_OPENCODE_GLOBAL => Some(roots.opencode_config_dir.clone()),
        _ => None,
    }
}

fn memory_dir(roots: &OwnerRoots, project: &str) -> Option<PathBuf> {
    if !valid_project(project) {
        return None;
    }
    Some(
        roots
            .claude_config_dir
            .join("projects")
            .join(project)
            .join("memory"),
    )
}

fn meta_for(kind: &str, roots: &OwnerRoots) -> OwnerFileMeta {
    let Some(expected) = expected_path(kind, roots) else {
        return OwnerFileMeta {
            kind: kind.into(),
            ..Default::default()
        };
    };
    let display = expected.to_string_lossy().into_owned();
    let absent = |reason: &str| OwnerFileMeta {
        kind: kind.into(),
        path: display.clone(),
        reason: reason.into(),
        ..Default::default()
    };
    // Ссылка вместо настоящего файла не показывается, но видна в обзоре
    // с причиной: молчаливое отсутствие скрыло бы подмену.
    let base = global_base(kind, roots).unwrap_or_else(|| expected.clone());
    let base_canon = canonical_base(&base);
    match open_checked(&expected, &base_canon) {
        Ok((_, handle)) => OwnerFileMeta {
            kind: kind.into(),
            path: display,
            present: true,
            size: handle.len(),
            mtime_ms: mtime_ms(&handle),
            ..Default::default()
        },
        Err(ReadOutcome::Symlink) => absent(REASON_SYMLINK),
        Err(_) => absent(""),
    }
}

/// Обзор: метаданные пяти глобальных файлов и список проектов памяти.
pub fn overview(roots: &OwnerRoots) -> OwnerInstructionsOverview {
    let files = [
        KIND_CLAUDE_USER,
        KIND_CLAUDE_HOME,
        KIND_CODEX_GLOBAL,
        KIND_CODEX_OVERRIDE,
        KIND_OPENCODE_GLOBAL,
    ]
    .into_iter()
    .filter(|kind| roots.claude_enabled || !OwnerRoots::is_claude_kind(kind))
    .map(|kind| meta_for(kind, roots))
    .collect();
    OwnerInstructionsOverview {
        request_id: String::new(),
        files,
        projects: if roots.claude_enabled {
            memory_projects(roots)
        } else {
            Vec::new()
        },
    }
}

fn memory_projects(roots: &OwnerRoots) -> Vec<OwnerMemoryProject> {
    let base = roots.claude_config_dir.join("projects");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let base_canon = canonical_base(&base);
    let mut out = Vec::new();
    for entry in entries.flatten().take(MAX_SCANNED_ENTRIES) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_project(&name) {
            continue;
        }
        let memory = base.join(&name).join("memory");
        let Ok(canon) = std::fs::canonicalize(&memory) else {
            continue;
        };
        if !inside(&canon, &base_canon) || !canon.is_dir() {
            continue;
        }
        let (files, has_index) = memory_stats(&canon);
        // Проект без памяти в обзор не попадает.
        if files == 0 && !has_index {
            continue;
        }
        out.push(OwnerMemoryProject {
            id: name,
            files,
            has_index,
        });
        if out.len() >= MAX_MEMORY_PROJECTS {
            break;
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn memory_stats(dir: &Path) -> (u64, bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, false);
    };
    let mut files = 0u64;
    let mut has_index = false;
    for entry in entries.flatten().take(MAX_SCANNED_ENTRIES) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_memory_name(&name) {
            continue;
        }
        // Настоящий файл памяти ссылкой не бывает и чужим не бывает:
        // проверка та же, что при чтении, по дескриптору.
        if open_checked(&entry.path(), dir).is_err() {
            continue;
        }
        if name == "MEMORY.md" {
            has_index = true;
        }
        files += 1;
    }
    (files.min(MAX_MEMORY_FILES as u64), has_index)
}

fn memory_listing(dir: &Path) -> Vec<OwnerMemoryFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten().take(MAX_SCANNED_ENTRIES) {
        if out.len() >= MAX_MEMORY_FILES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !valid_memory_name(&name) {
            continue;
        }
        let Ok((_, handle)) = open_checked(&entry.path(), dir) else {
            continue;
        };
        out.push(OwnerMemoryFile {
            name,
            size: handle.len(),
            mtime_ms: mtime_ms(&handle),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.truncate(MAX_MEMORY_FILES);
    out
}

/// Один файл по виду запроса. Неизвестный вид и выход за каталог — отсутствие,
/// а не содержимое чужого пути. Ссылка вместо настоящего файла — отсутствие
/// с причиной `symlink`.
pub fn read_one(
    kind: &str,
    project: &str,
    name: &str,
    roots: &OwnerRoots,
    request_id: &str,
) -> OwnerInstructionsFile {
    fn absent(request_id: &str, kind: &str, path: String, reason: &str) -> OwnerInstructionsFile {
        OwnerInstructionsFile {
            request_id: request_id.into(),
            kind: kind.into(),
            path,
            reason: reason.into(),
            digest: DIGEST_ABSENT.into(),
            ..Default::default()
        }
    }
    fn refusal(reason: &ReadOutcome) -> &str {
        match reason {
            ReadOutcome::Symlink => REASON_SYMLINK,
            _ => "",
        }
    }
    // Claude Code выключен таблицей: его пути не читаются и не называются.
    if !roots.claude_enabled && OwnerRoots::is_claude_kind(kind) {
        return OwnerInstructionsFile {
            request_id: request_id.into(),
            kind: kind.into(),
            ..Default::default()
        };
    }
    if let Some(expected) = expected_path(kind, roots) {
        // Лишние project/name у глобального файла запрос портят.
        if !project.is_empty() || !name.is_empty() {
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                path: expected.to_string_lossy().into_owned(),
                ..Default::default()
            };
        }
        let base = global_base(kind, roots).unwrap_or_else(|| expected.clone());
        let base_canon = canonical_base(&base);
        let display = expected.to_string_lossy().into_owned();
        match read_text(&expected, &base_canon) {
            ReadOutcome::Text {
                text: content,
                size,
                mtime,
                truncated,
                digest,
            } => {
                // Время берётся из системных часов машины; хаб его не пересчитывает.
                return OwnerInstructionsFile {
                    request_id: request_id.into(),
                    kind: kind.into(),
                    path: display,
                    present: true,
                    size,
                    mtime_ms: mtime,
                    truncated,
                    digest,
                    content,
                    ..Default::default()
                };
            }
            outcome => return absent(request_id, kind, display, refusal(&outcome)),
        }
    }
    if kind == KIND_MEMORY_INDEX || kind == KIND_MEMORY_FILE {
        let Some(dir) = memory_dir(roots, project) else {
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                ..Default::default()
            };
        };
        if name.contains('\0') {
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                ..Default::default()
            };
        }
        let projects_base = canonical_base(&roots.claude_config_dir.join("projects"));
        let Ok(dir_canon) = std::fs::canonicalize(&dir) else {
            let leaf = if kind == KIND_MEMORY_INDEX {
                "MEMORY.md"
            } else {
                name
            };
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                path: dir.join(leaf).to_string_lossy().into_owned(),
                ..Default::default()
            };
        };
        if !inside(&dir_canon, &projects_base) {
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                ..Default::default()
            };
        }
        if kind == KIND_MEMORY_INDEX {
            let expected = dir.join("MEMORY.md");
            let display = expected.to_string_lossy().into_owned();
            let listing = memory_listing(&dir_canon);
            match read_text(&expected, &dir_canon) {
                ReadOutcome::Text {
                    text: content,
                    size,
                    mtime,
                    truncated,
                    digest,
                } => {
                    return OwnerInstructionsFile {
                        request_id: request_id.into(),
                        kind: kind.into(),
                        path: display,
                        present: true,
                        size,
                        mtime_ms: mtime,
                        truncated,
                        digest,
                        content,
                        files: listing,
                        ..Default::default()
                    };
                }
                outcome => {
                    return OwnerInstructionsFile {
                        request_id: request_id.into(),
                        kind: kind.into(),
                        path: display,
                        files: listing,
                        reason: refusal(&outcome).into(),
                        ..Default::default()
                    };
                }
            }
        }
        if !valid_memory_name(name) {
            return OwnerInstructionsFile {
                request_id: request_id.into(),
                kind: kind.into(),
                ..Default::default()
            };
        }
        let expected = dir.join(name);
        let display = expected.to_string_lossy().into_owned();
        match read_text(&expected, &dir_canon) {
            ReadOutcome::Text {
                text: content,
                size,
                mtime,
                truncated,
                digest,
            } => {
                return OwnerInstructionsFile {
                    request_id: request_id.into(),
                    kind: kind.into(),
                    path: display,
                    present: true,
                    size,
                    mtime_ms: mtime,
                    truncated,
                    digest,
                    content,
                    ..Default::default()
                };
            }
            outcome => return absent(request_id, kind, display, refusal(&outcome)),
        }
    }
    OwnerInstructionsFile {
        request_id: request_id.into(),
        kind: kind.into(),
        ..Default::default()
    }
}

/// Кандидат проектного файла: путь собран воркером из рабочего каталога, не из запроса.
struct Candidate {
    file_id: String,
    path: String,
    expected: PathBuf,
    dir: PathBuf,
    present: bool,
    can_create: bool,
    size: u64,
    mtime_ms: u64,
    digest: String,
    reason: String,
}

fn project_file(candidate: &Candidate) -> ProjectFile {
    ProjectFile {
        file_id: candidate.file_id.clone(),
        path: candidate.path.clone(),
        present: candidate.present,
        can_create: candidate.can_create,
        size: candidate.size,
        mtime_ms: candidate.mtime_ms,
        digest: candidate.digest.clone(),
        reason: candidate.reason.clone(),
    }
}

/// Абсолютный путь без разрешения ссылок: цепочка строится по тому пути, который
/// назвала сессия, а ссылку в ней ловит проверка канонического родителя.
fn normalized_absolute(raw: &str) -> Option<PathBuf> {
    if raw.contains('\0') {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {
                out.clear();
                out.push("/");
            }
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Корень репозитория — ближайший каталог с `.git` (файл или каталог).
fn repository_root(workdir: &Path) -> PathBuf {
    let mut current = workdir;
    loop {
        if current.join(".git").exists() {
            return current.to_path_buf();
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return workdir.to_path_buf(),
        }
    }
}

fn read_state(expected: &Path, dir: &Path) -> Result<Option<(u64, u64, String)>, &'static str> {
    match read_text(expected, dir) {
        ReadOutcome::Text {
            size,
            mtime,
            digest,
            ..
        } => Ok(Some((size, mtime, digest))),
        ReadOutcome::Absent => Ok(None),
        ReadOutcome::Symlink => Err(CODE_SYMLINK),
    }
}

fn build_candidates(raw: &str) -> Result<(String, Vec<Candidate>), &'static str> {
    let workdir = normalized_absolute(raw).ok_or(CODE_OUTSIDE_ROOT)?;
    let root = repository_root(&workdir);
    let mut dirs = Vec::new();
    let mut current = workdir.clone();
    loop {
        dirs.push(current.clone());
        if current == root {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
        if dirs.len() >= MAX_PROJECT_DEPTH {
            return Err(CODE_OUTSIDE_ROOT);
        }
    }
    let root_display = root.to_string_lossy().into_owned();
    let mut files = Vec::new();
    for dir in dirs {
        // Ссылка в цепочке увела бы кандидата из ожидаемого каталога.
        let dir_is_real = std::fs::canonicalize(&dir)
            .map(|canon| canon == dir)
            .unwrap_or(false);
        for name in PROJECT_NAMES {
            let expected = dir.join(name);
            let Some(relative) = expected
                .strip_prefix(&root)
                .ok()
                .and_then(|path| path.to_str())
            else {
                continue;
            };
            let file_id = content_digest(expected.to_string_lossy().as_bytes());
            let create_here = dir == workdir || dir == root;
            let (present, size, mtime_ms, digest, reason) = if !dir_is_real {
                (
                    false,
                    0,
                    0,
                    DIGEST_ABSENT.to_owned(),
                    CODE_OUTSIDE_ROOT.to_owned(),
                )
            } else {
                match read_state(&expected, &dir) {
                    Ok(Some((size, mtime, digest))) => (true, size, mtime, digest, String::new()),
                    Ok(None) => (false, 0, 0, DIGEST_ABSENT.to_owned(), String::new()),
                    Err(CODE_SYMLINK) => (
                        false,
                        0,
                        0,
                        DIGEST_ABSENT.to_owned(),
                        REASON_SYMLINK.to_owned(),
                    ),
                    Err(code) => (false, 0, 0, DIGEST_ABSENT.to_owned(), code.to_owned()),
                }
            };
            files.push(Candidate {
                file_id,
                path: relative.to_owned(),
                expected,
                dir: dir.clone(),
                present,
                can_create: !present && create_here && dir_is_real,
                size,
                mtime_ms,
                digest,
                reason,
            });
        }
    }
    Ok((root_display, files))
}

/// Список проектных файлов: в рабочем каталоге и выше до корня репозитория.
pub fn project_listing(raw_workdir: &str) -> (String, Vec<ProjectFile>, &'static str) {
    match build_candidates(raw_workdir) {
        Ok((root, files)) => (root, files.iter().map(project_file).collect::<Vec<_>>(), ""),
        Err(code) => (String::new(), Vec::new(), code),
    }
}

pub struct ProjectRead {
    pub file: Option<ProjectFile>,
    pub content: String,
    pub truncated: bool,
    pub code: &'static str,
}

/// Чтение одного проектного файла по идентификатору из списка.
pub fn project_read(raw_workdir: &str, file_id: &str) -> ProjectRead {
    let (_, files) = match build_candidates(raw_workdir) {
        Ok(value) => value,
        Err(code) => {
            return ProjectRead {
                file: None,
                content: String::new(),
                truncated: false,
                code,
            };
        }
    };
    let Some(candidate) = files.iter().find(|file| file.file_id == file_id) else {
        return ProjectRead {
            file: None,
            content: String::new(),
            truncated: false,
            code: CODE_OUTSIDE_ROOT,
        };
    };
    if candidate.reason == CODE_OUTSIDE_ROOT {
        return ProjectRead {
            file: Some(project_file(candidate)),
            content: String::new(),
            truncated: false,
            code: CODE_OUTSIDE_ROOT,
        };
    }
    match read_text(&candidate.expected, &candidate.dir) {
        ReadOutcome::Text {
            text,
            size,
            mtime,
            truncated,
            digest,
        } => ProjectRead {
            file: Some(ProjectFile {
                present: true,
                size,
                mtime_ms: mtime,
                digest,
                reason: String::new(),
                ..project_file(candidate)
            }),
            content: text,
            truncated,
            code: "",
        },
        ReadOutcome::Symlink => ProjectRead {
            file: Some(ProjectFile {
                present: false,
                digest: DIGEST_ABSENT.into(),
                reason: REASON_SYMLINK.into(),
                ..project_file(candidate)
            }),
            content: String::new(),
            truncated: false,
            code: CODE_SYMLINK,
        },
        ReadOutcome::Absent => ProjectRead {
            file: Some(project_file(candidate)),
            content: String::new(),
            truncated: false,
            code: if candidate.reason.is_empty() {
                ""
            } else {
                CODE_OUTSIDE_ROOT
            },
        },
    }
}

pub struct ProjectWrite {
    pub file: Option<ProjectFile>,
    pub code: &'static str,
    pub current_digest: String,
}

/// Запись проектного файла: создавать можно только в рабочем каталоге и корне.
pub fn project_write_bytes(
    raw_workdir: &str,
    file_id: &str,
    content: &[u8],
    base_digest: &str,
) -> ProjectWrite {
    let (_, files) = match build_candidates(raw_workdir) {
        Ok(value) => value,
        Err(code) => {
            return ProjectWrite {
                file: None,
                code,
                current_digest: DIGEST_ABSENT.into(),
            };
        }
    };
    let Some(candidate) = files.iter().find(|file| file.file_id == file_id) else {
        return ProjectWrite {
            file: None,
            code: CODE_OUTSIDE_ROOT,
            current_digest: DIGEST_ABSENT.into(),
        };
    };
    if candidate.reason == CODE_OUTSIDE_ROOT {
        return ProjectWrite {
            file: None,
            code: CODE_OUTSIDE_ROOT,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    if content.len() > MAX_OWNER_FILE_BYTES {
        return ProjectWrite {
            file: None,
            code: CODE_TOO_LARGE,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    let text = match std::str::from_utf8(content) {
        Ok(text) if !content.contains(&0) => text,
        _ => {
            return ProjectWrite {
                file: None,
                code: CODE_NOT_UTF8,
                current_digest: DIGEST_ABSENT.into(),
            };
        }
    };
    let outcome = write_at(
        &candidate.expected,
        &candidate.dir,
        true,
        base_digest,
        text.as_bytes(),
        candidate.can_create,
    );
    if !outcome.ok {
        return ProjectWrite {
            file: None,
            code: outcome.code,
            current_digest: outcome.current_digest,
        };
    }
    ProjectWrite {
        file: Some(ProjectFile {
            present: true,
            size: outcome.size,
            mtime_ms: outcome.mtime_ms,
            digest: outcome.digest.clone(),
            reason: String::new(),
            ..project_file(candidate)
        }),
        code: "",
        current_digest: String::new(),
    }
}

pub fn project_write(
    raw_workdir: &str,
    file_id: &str,
    content: &str,
    base_digest: &str,
) -> ProjectWrite {
    project_write_bytes(raw_workdir, file_id, content.as_bytes(), base_digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::project_instructions;
    use std::os::unix::fs::symlink;

    fn roots(dir: &Path) -> OwnerRoots {
        let home = dir.join("home");
        OwnerRoots::new(
            home.clone(),
            home.join(".claude"),
            home.join(".codex"),
            home.join(".config/opencode"),
        )
    }

    fn setup(dir: &Path) -> OwnerRoots {
        let r = roots(dir);
        std::fs::create_dir_all(r.claude_config_dir.join("projects/proj1/memory")).unwrap();
        std::fs::create_dir_all(&r.codex_home).unwrap();
        std::fs::create_dir_all(&r.opencode_config_dir).unwrap();
        std::fs::write(r.claude_config_dir.join("CLAUDE.md"), "# user").unwrap();
        std::fs::write(r.home.join("CLAUDE.md"), "# home").unwrap();
        std::fs::write(r.codex_home.join("AGENTS.md"), "# codex").unwrap();
        std::fs::write(r.opencode_config_dir.join("AGENTS.md"), "# opencode").unwrap();
        std::fs::write(
            r.claude_config_dir.join("projects/proj1/memory/MEMORY.md"),
            "- topic in a.md",
        )
        .unwrap();
        std::fs::write(
            r.claude_config_dir.join("projects/proj1/memory/a.md"),
            "# a",
        )
        .unwrap();
        // Приманки: читать их через виды нельзя.
        std::fs::write(r.claude_config_dir.join(".credentials.json"), "secret").unwrap();
        std::fs::write(r.codex_home.join("auth.json"), "secret").unwrap();
        std::fs::write(r.home.join(".env"), "secret").unwrap();
        r
    }

    #[test]
    fn global_files_read_from_the_allowlist() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        for (kind, marker) in [
            (KIND_CLAUDE_USER, "# user"),
            (KIND_CLAUDE_HOME, "# home"),
            (KIND_CODEX_GLOBAL, "# codex"),
            (KIND_OPENCODE_GLOBAL, "# opencode"),
        ] {
            let file = read_one(kind, "", "", &r, "req");
            assert!(file.present, "{kind}");
            assert!(file.content.contains(marker), "{kind}");
            assert!(!file.truncated);
        }
        let missing = read_one(KIND_CODEX_OVERRIDE, "", "", &r, "req");
        assert!(!missing.present);
        let view = overview(&r);
        assert_eq!(view.files.len(), 5);
        assert_eq!(view.projects.len(), 1);
        assert_eq!(view.projects[0].id, "proj1");
    }

    #[test]
    fn memory_index_and_file_use_ids_from_the_overview() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let index = read_one(KIND_MEMORY_INDEX, "proj1", "", &r, "req");
        assert!(index.present);
        assert!(index.content.contains("topic"));
        assert!(index.files.iter().any(|f| f.name == "MEMORY.md"));
        assert!(index.files.iter().any(|f| f.name == "a.md"));
        let file = read_one(KIND_MEMORY_FILE, "proj1", "a.md", &r, "req");
        assert!(file.present);
        assert_eq!(file.content, "# a");
    }

    #[test]
    fn credentials_env_and_outside_paths_are_not_readable() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Неизвестный вид: пустой ответ, а не чужой файл.
        for (kind, project, name) in [
            ("credentials", "", ""),
            ("codex_auth", "", ""),
            ("env", "", ""),
            ("memory_file", "../..", "a.md"),
            ("memory_file", "proj1", "../../.env"),
            ("memory_file", "proj1", ".env"),
            ("memory_file", "proj1", "auth.json"),
            ("memory_file", "proj1", "../proj1/memory/a.md"),
            ("claude_user", "proj1", "a.md"),
            ("", "", ""),
        ] {
            let file = read_one(kind, project, name, &r, "req");
            assert!(!file.present, "{kind}/{project}/{name}");
            assert!(file.content.is_empty(), "{kind}/{project}/{name}");
        }
        // Прямое чтение приманок через виды невозможно: их имён в списке нет.
        let view = overview(&r);
        assert!(
            view.files
                .iter()
                .all(|f| !f.path.ends_with(".credentials.json") && !f.path.ends_with("auth.json"))
        );
    }

    #[test]
    fn symlink_in_memory_that_leaves_the_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let memory = r.claude_config_dir.join("projects/proj1/memory");
        symlink(
            r.claude_config_dir.join(".credentials.json"),
            memory.join("evil.md"),
        )
        .unwrap();
        symlink("/etc/hostname", memory.join("outer.md")).unwrap();
        let evil = read_one(KIND_MEMORY_FILE, "proj1", "evil.md", &r, "req");
        assert!(!evil.present);
        assert!(evil.content.is_empty());
        let outer = read_one(KIND_MEMORY_FILE, "proj1", "outer.md", &r, "req");
        assert!(!outer.present);
        let index = read_one(KIND_MEMORY_INDEX, "proj1", "", &r, "req");
        assert!(
            index
                .files
                .iter()
                .all(|f| f.name != "evil.md" && f.name != "outer.md"),
            "ссылки наружу не попадают даже в список"
        );
        let view = overview(&r);
        let proj = view.projects.iter().find(|p| p.id == "proj1").unwrap();
        assert_eq!(proj.files, 2);
    }

    #[test]
    fn large_file_is_truncated_with_a_marker() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let big = "x".repeat(MAX_OWNER_FILE_BYTES + 100);
        std::fs::write(r.codex_home.join("AGENTS.md"), &big).unwrap();
        let file = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(file.present);
        assert!(file.truncated);
        assert!(file.content.ends_with(TRUNCATED_MARKER));
        assert_eq!(file.size as usize, big.len());
    }

    #[test]
    fn global_symlink_to_another_home_file_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Приманка без NUL-байта: имя не из запретного списка, внутри дома.
        std::fs::create_dir_all(r.home.join(".ssh")).unwrap();
        std::fs::write(r.home.join(".ssh/id_ed25519"), "secret-key-material").unwrap();
        std::fs::remove_file(r.home.join("CLAUDE.md")).unwrap();
        symlink(r.home.join(".ssh/id_ed25519"), r.home.join("CLAUDE.md")).unwrap();
        let file = read_one(KIND_CLAUDE_HOME, "", "", &r, "req");
        assert!(!file.present);
        assert!(file.content.is_empty());
        assert_eq!(file.reason, "symlink");
        let view = overview(&r);
        let meta = view
            .files
            .iter()
            .find(|f| f.kind == KIND_CLAUDE_HOME)
            .unwrap();
        assert!(!meta.present);
        assert_eq!(meta.reason, "symlink");
    }

    #[test]
    fn global_symlink_inside_config_dir_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        std::fs::write(r.claude_config_dir.join("other.md"), "чужой текст").unwrap();
        std::fs::remove_file(r.claude_config_dir.join("CLAUDE.md")).unwrap();
        symlink(
            r.claude_config_dir.join("other.md"),
            r.claude_config_dir.join("CLAUDE.md"),
        )
        .unwrap();
        let file = read_one(KIND_CLAUDE_USER, "", "", &r, "req");
        assert!(!file.present);
        assert!(file.content.is_empty());
        assert_eq!(file.reason, "symlink");
    }

    #[test]
    fn symlinked_memory_file_is_neither_listed_nor_read() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let memory = r.claude_config_dir.join("projects/proj1/memory");
        // Цель внутри каталога памяти: всё равно ссылка, настоящие файлы такими не бывают.
        symlink(memory.join("a.md"), memory.join("linked.md")).unwrap();
        let linked = read_one(KIND_MEMORY_FILE, "proj1", "linked.md", &r, "req");
        assert!(!linked.present);
        assert!(linked.content.is_empty());
        let index = read_one(KIND_MEMORY_INDEX, "proj1", "", &r, "req");
        assert!(
            index.files.iter().all(|f| f.name != "linked.md"),
            "ссылка не попадает даже в список"
        );
        let view = overview(&r);
        let proj = view.projects.iter().find(|p| p.id == "proj1").unwrap();
        assert_eq!(proj.files, 2);
    }

    #[test]
    fn hard_link_to_credentials_is_refused_in_memory_and_at_global_spots() {
        use std::fs::hard_link;
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Приманка с обычным именем: канонизация её не выдаст, имя разрешено.
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join("creds"), "secret-token").unwrap();
        let memory = r.claude_config_dir.join("projects/proj1/memory");
        hard_link(vault.join("creds"), memory.join("notes.md")).unwrap();
        let linked = read_one(KIND_MEMORY_FILE, "proj1", "notes.md", &r, "req");
        assert!(!linked.present, "жёсткая ссылка в памяти не читается");
        assert!(linked.content.is_empty());
        let index = read_one(KIND_MEMORY_INDEX, "proj1", "", &r, "req");
        assert!(
            index.files.iter().all(|f| f.name != "notes.md"),
            "жёсткая ссылка не попадает даже в список"
        );
        let view = overview(&r);
        let proj = view.projects.iter().find(|p| p.id == "proj1").unwrap();
        assert_eq!(proj.files, 2);
        // Та же приманка на месте глобального файла.
        std::fs::remove_file(r.codex_home.join("AGENTS.md")).unwrap();
        hard_link(vault.join("creds"), r.codex_home.join("AGENTS.md")).unwrap();
        let global = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(
            !global.present,
            "жёсткая ссылка на месте AGENTS.md не читается"
        );
        assert!(global.content.is_empty());
    }

    #[test]
    fn fifo_at_global_spot_does_not_hang_and_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        std::fs::remove_file(r.codex_home.join("AGENTS.md")).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            r.codex_home.join("AGENTS.md"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        let file = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(!file.present);
        assert!(file.content.is_empty());
    }

    #[test]
    fn invalid_utf8_is_refused_fast() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Недействительный байт первым: наивная посимвольная подрезка
        // клонировала бы буфер сотни тысяч раз.
        let mut bad = vec![0xff];
        bad.extend(std::iter::repeat_n(b'x', MAX_OWNER_FILE_BYTES - 1));
        std::fs::write(r.codex_home.join("AGENTS.md"), &bad).unwrap();
        let start = std::time::Instant::now();
        let file = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "отказ быстрее посимвольной подрезки"
        );
        assert!(!file.present);
        assert!(file.content.is_empty());
    }

    #[test]
    fn multibyte_char_split_by_truncation_stays_valid() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Двухбайтовая «é» ровно на границе среза: первый байт последний в лимите.
        let mut big = vec![b'x'; MAX_OWNER_FILE_BYTES - 1];
        big.extend([0xc3, 0xa9]);
        big.extend(std::iter::repeat_n(b'y', 100));
        std::fs::write(r.codex_home.join("AGENTS.md"), &big).unwrap();
        let file = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(file.present);
        assert!(file.truncated);
        assert!(file.content.ends_with(TRUNCATED_MARKER));
        let body = file.content.strip_suffix(TRUNCATED_MARKER).unwrap();
        assert_eq!(body.len(), MAX_OWNER_FILE_BYTES - 1);
        assert!(std::str::from_utf8(body.as_bytes()).is_ok());
    }

    #[test]
    fn huge_file_is_read_bounded_and_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let big = "z".repeat(4 * 1024 * 1024);
        std::fs::write(r.codex_home.join("AGENTS.md"), &big).unwrap();
        let file = read_one(KIND_CODEX_GLOBAL, "", "", &r, "req");
        assert!(file.present);
        assert!(file.truncated);
        assert_eq!(file.size as usize, big.len());
        assert!(file.content.ends_with(TRUNCATED_MARKER));
        let body = file.content.strip_suffix(TRUNCATED_MARKER).unwrap();
        assert_eq!(body.len(), MAX_OWNER_FILE_BYTES);
    }

    #[test]
    fn directory_full_of_junk_is_scanned_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let memory = r.claude_config_dir.join("projects/proj1/memory");
        // Мусора меньше лимита просмотра: настоящие файлы находятся при любом порядке.
        for n in 0..900 {
            std::fs::write(memory.join(format!("junk{n}.txt")), "мусор").unwrap();
        }
        let view = overview(&r);
        let proj = view.projects.iter().find(|p| p.id == "proj1").unwrap();
        assert_eq!(proj.files, 2);
        // Мусора больше лимита: просмотр заканчивается, а не сканирует без конца.
        for n in 900..2400 {
            std::fs::write(memory.join(format!("junk{n}.txt")), "мусор").unwrap();
        }
        let start = std::time::Instant::now();
        let view = overview(&r);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "обзор не зависит от числа мусора"
        );
        if let Some(proj) = view.projects.iter().find(|p| p.id == "proj1") {
            assert!(proj.files <= MAX_MEMORY_FILES as u64);
        }
    }

    #[test]
    fn directory_full_of_junk_projects_is_scanned_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        // Мусорных проектов меньше лимита просмотра: настоящий находится при любом порядке.
        let projects = r.claude_config_dir.join("projects");
        for n in 0..300 {
            std::fs::create_dir_all(projects.join(format!("junk-proj-{n}"))).unwrap();
        }
        let start = std::time::Instant::now();
        let view = overview(&r);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(10),
            "обзор не зависит от числа мусора"
        );
        assert!(view.projects.iter().any(|p| p.id == "proj1"));
        assert!(view.projects.len() <= MAX_MEMORY_PROJECTS);
    }

    #[test]
    fn write_conflict_by_digest_refuses_and_reports_current() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let outcome = write_global(KIND_CODEX_GLOBAL, "# new", "deadbeef", &r);
        assert!(!outcome.ok);
        assert_eq!(outcome.code, CODE_CHANGED_ON_DISK);
        assert_eq!(outcome.current_digest, content_digest(b"# codex"));
        assert_eq!(
            std::fs::read_to_string(r.codex_home.join("AGENTS.md")).unwrap(),
            "# codex"
        );
    }

    #[test]
    fn absent_global_file_is_created_when_expected_absent() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let outcome = write_global(KIND_CODEX_OVERRIDE, "# new\n", DIGEST_ABSENT, &r);
        assert!(outcome.ok, "{}", outcome.code);
        assert_eq!(outcome.digest, content_digest(b"# new\n"));
        assert_eq!(
            std::fs::read_to_string(r.codex_home.join("AGENTS.override.md")).unwrap(),
            "# new\n"
        );
    }

    #[test]
    fn global_symlink_target_is_refused_for_write() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        std::fs::remove_file(r.codex_home.join("AGENTS.md")).unwrap();
        symlink(r.home.join(".env"), r.codex_home.join("AGENTS.md")).unwrap();
        let outcome = write_global(KIND_CODEX_GLOBAL, "x", DIGEST_ABSENT, &r);
        assert_eq!(outcome.code, CODE_SYMLINK);
        assert_eq!(
            std::fs::read_to_string(r.home.join(".env")).unwrap(),
            "secret"
        );
    }

    #[test]
    fn global_hard_linked_target_is_refused_for_write() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join("creds"), "secret-token").unwrap();
        std::fs::remove_file(r.codex_home.join("AGENTS.md")).unwrap();
        std::fs::hard_link(vault.join("creds"), r.codex_home.join("AGENTS.md")).unwrap();
        let outcome = write_global(KIND_CODEX_GLOBAL, "x", DIGEST_ABSENT, &r);
        assert_eq!(outcome.code, CODE_NOT_REGULAR);
        assert_eq!(
            std::fs::read_to_string(vault.join("creds")).unwrap(),
            "secret-token"
        );
    }

    #[test]
    fn temporary_file_is_removed_when_replace_fails() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let parent = std::fs::canonicalize(&r.codex_home).unwrap();
        let fd = nofollow::open_dir(&parent).unwrap();
        assert_eq!(
            atomic_replace_with(&fd, "AGENTS.md", 0o644, b"x", true),
            Err(CODE_IO)
        );
        let leftovers: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".canterlot-")
            })
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_eq!(
            std::fs::read_to_string(parent.join("AGENTS.md")).unwrap(),
            "# codex"
        );
    }

    #[test]
    fn content_over_the_limit_and_invalid_utf8_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let too_large = "x".repeat(MAX_OWNER_FILE_BYTES + 1);
        let outcome = write_global(KIND_CODEX_GLOBAL, &too_large, DIGEST_ABSENT, &r);
        assert_eq!(outcome.code, CODE_TOO_LARGE);
        let outcome = write_global_bytes(KIND_CODEX_GLOBAL, &[0xff], DIGEST_ABSENT, &r);
        assert_eq!(outcome.code, CODE_NOT_UTF8);
    }

    #[test]
    fn write_preserves_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let r = setup(dir.path());
        let path = r.codex_home.join("AGENTS.md");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let digest = content_digest(b"# codex");
        let outcome = write_global(KIND_CODEX_GLOBAL, "# changed", &digest, &r);
        assert!(outcome.ok, "{}", outcome.code);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    fn project(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let workdir = root.join("a/b");
        std::fs::create_dir_all(&workdir).unwrap();
        (root, workdir)
    }

    #[test]
    fn project_listing_walks_up_to_the_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        let (root, workdir) = project(dir.path());
        std::fs::write(root.join("AGENTS.md"), "root").unwrap();
        std::fs::write(root.join("a/CLAUDE.md"), "middle").unwrap();
        std::fs::write(workdir.join("AGENTS.override.md"), "deep").unwrap();
        let (base, files) = project_instructions::list(workdir.to_str().unwrap()).unwrap();
        assert_eq!(base, root.to_string_lossy());
        let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
        assert!(paths.contains(&"AGENTS.md"), "{paths:?}");
        assert!(paths.contains(&"a/CLAUDE.md"), "{paths:?}");
        assert!(paths.contains(&"a/b/AGENTS.override.md"), "{paths:?}");
        // Выше корня не поднимаемся: файл в родителе репозитория не виден.
        let outside = root.parent().unwrap().join("CLAUDE.md");
        assert!(!paths.iter().any(|path| path.contains("..")));
        assert!(
            !files
                .iter()
                .any(|file| file.path == outside.to_string_lossy())
        );
    }

    #[test]
    fn project_without_repository_lists_only_the_workdir() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("w");
        std::fs::create_dir_all(&workdir).unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "parent").unwrap();
        let (base, files) = project_instructions::list(workdir.to_str().unwrap()).unwrap();
        assert_eq!(base, workdir.to_string_lossy());
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|file| !file.path.contains('/')));
    }

    #[test]
    fn project_symlinked_directory_in_the_chain_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (root, _) = project(dir.path());
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("CLAUDE.md"), "real").unwrap();
        symlink(&real, root.join("link")).unwrap();
        let workdir = root.join("link");
        let (_, files) = project_instructions::list(workdir.to_str().unwrap()).unwrap();
        assert!(
            files.iter().any(|file| file.reason == CODE_OUTSIDE_ROOT),
            "{files:?}"
        );
        let id = files
            .iter()
            .find(|file| file.path == "link/CLAUDE.md")
            .unwrap()
            .file_id
            .clone();
        let read = project_instructions::read(workdir.to_str().unwrap(), &id);
        assert_eq!(read.code, CODE_OUTSIDE_ROOT);
    }

    #[test]
    fn project_creates_only_in_the_workdir_or_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let (root, workdir) = project(dir.path());
        std::fs::create_dir_all(root.join("a")).unwrap();
        let (_, files) = project_instructions::list(workdir.to_str().unwrap()).unwrap();
        let deep = files
            .iter()
            .find(|file| file.path == "a/AGENTS.md")
            .unwrap();
        assert!(!deep.can_create);
        let refused = project_instructions::write(
            workdir.to_str().unwrap(),
            &deep.file_id,
            DIGEST_ABSENT,
            "x",
        );
        assert_eq!(refused.code, CODE_CREATE_NOT_ALLOWED);
        let local = files
            .iter()
            .find(|file| file.path == "a/b/AGENTS.md")
            .unwrap();
        assert!(local.can_create);
        let created = project_instructions::write(
            workdir.to_str().unwrap(),
            &local.file_id,
            DIGEST_ABSENT,
            "new",
        );
        assert!(created.code.is_empty(), "{}", created.code);
        assert_eq!(
            std::fs::read_to_string(workdir.join("AGENTS.md")).unwrap(),
            "new"
        );
    }

    #[test]
    fn project_id_cannot_address_anything_else() {
        let dir = tempfile::tempdir().unwrap();
        let (_, workdir) = project(dir.path());
        let bogus = content_digest(b"/etc/passwd");
        let read = project_instructions::read(workdir.to_str().unwrap(), &bogus);
        assert_eq!(read.code, CODE_OUTSIDE_ROOT);
        assert!(read.content.is_empty());
        let write =
            project_instructions::write(workdir.to_str().unwrap(), &bogus, DIGEST_ABSENT, "x");
        assert_eq!(write.code, CODE_OUTSIDE_ROOT);
    }
}
