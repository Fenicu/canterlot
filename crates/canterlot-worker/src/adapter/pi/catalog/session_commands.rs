//! Проекция живого ответа Pi `get_commands` конкретной сессии в проектные
//! выборы для показа. Только просмотр: ручка выбора не является разрешением
//! выполнять команду и сама ничего не отправляет.
//!
//! Источником прав является именно живой ответ текущего процесса, а не
//! каталог машины из пробы во временном каталоге. Весь ответ сначала
//! проходит строгую структурную проверку, включая строки вне кандидатов
//! (пользовательские, встроенные, служебные): неполная или неоднозначная
//! запись даёт `Unavailable` целиком вместо частичной проекции.
//!
//! Предлагаются только проектные (`auto`/`project`/`top-level`) файлы строго
//! под доверенным физическим cwd: `.pi/skills/<одно безопасное имя>/SKILL.md`
//! для `skill:<имя>`, `.pi/prompts/<имя>.md` для шаблона и один файл
//! `.pi/extensions/<файл .js/.mjs/.ts>` для расширения. Файл проверяется от
//! дескриптора корня без перехода по ссылкам, одним звеном, без чтения
//! содержимого. Не предлагаются: встроенные и служебные команды, файл
//! canterlot-gate, нестабильные имена расширений вида `<имя>:<цифры>`,
//! `skill:`-имена расширений, голые алиасы навыков без префикса и любое
//! отображаемое имя, встречающееся в ответе повторно (с учётом регистров).
//! Встроенная строка `llama` (`builtin`/`temporary`) структурно допустима,
//! но проектным выбором не является. Пользовательские строки остаются
//! только для проверки столкновений.
//!
//! Проверка не обещает атомарность: правка того же inode между проекцией и
//! повторной проверкой, преобразование ввода расширениями Pi, перезагрузка
//! расширений и работа модели остаются вне этой проекции. Ручка выбора
//! привязана к токену живого процесса; повторная проверка сравнивает полную
//! кортеж-идентичность строки, тождество файла и отсутствие новых
//! сталкивающихся строк в свежем живом ответе.

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde_json::{Map, Value};
use std::{collections::HashMap, fmt, os::fd::OwnedFd, path::Path};

/// Вид команды в живой сессии Pi.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCommandKind {
    Extension,
    Prompt,
    Skill,
}

/// Непрозрачная ручка выбора: кортеж источника и токен процесса хранятся
/// только в памяти, в `Debug` наружу не выходят ни путь, ни токен.
#[derive(Clone, PartialEq, Eq)]
pub struct SelectionHandle {
    process_token: String,
    display_name: String,
    kind: SessionCommandKind,
    outer_source: String,
    path: String,
    inner_source: String,
    scope: String,
    origin: String,
    base_dir: Option<String>,
    file_identity: (u64, u64),
}

impl fmt::Debug for SelectionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SelectionHandle(..)")
    }
}

/// Один предлагаемый выбор: безопасное отображаемое имя, вид и ручка.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionCommandChoice {
    display_name: String,
    kind: SessionCommandKind,
    handle: SelectionHandle,
}

impl SessionCommandChoice {
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn kind(&self) -> SessionCommandKind {
        self.kind
    }

    pub fn handle(&self) -> &SelectionHandle {
        &self.handle
    }
}

impl fmt::Debug for SessionCommandChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCommandChoice")
            .field("display_name", &self.display_name)
            .field("kind", &self.kind)
            .field("handle", &self.handle)
            .finish()
    }
}

/// Итог проекции живого ответа: недоступно, достоверно пусто или выборы.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionCommandsProjection {
    Unavailable,
    Empty,
    Choices(Vec<SessionCommandChoice>),
}

/// Подтверждённый повторной проверкой выбор: только имя и вид, без
/// идентичности источника и без права на выполнение.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedSessionCommand {
    display_name: String,
    kind: SessionCommandKind,
}

impl ValidatedSessionCommand {
    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn kind(&self) -> SessionCommandKind {
        self.kind
    }
}

/// Причина отказа повторной проверки; тексты сообщений намеренно статичны.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionRevalidationError {
    Stale,
    Unavailable,
}

impl fmt::Display for SelectionRevalidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Stale => "selection is stale",
            Self::Unavailable => "live command reply is unavailable",
        })
    }
}

impl std::error::Error for SelectionRevalidationError {}

const MAX_COMMANDS: usize = 256;
const MAX_NAME_BYTES: usize = 64;
const MAX_DESCRIPTION_BYTES: usize = 512;
const MAX_PATH_BYTES: usize = 2048;
const MAX_TOKEN_BYTES: usize = 128;
const GATE_FILE: &str = "canterlot-pi-gate.mjs";

/// Одна строка ответа после полной структурной проверки. Описание далее
/// не хранится и наружу никогда не идёт.
struct Row {
    name: String,
    outer_source: String,
    path: String,
    inner_source: String,
    scope: String,
    origin: String,
    base_dir: Option<String>,
}

/// Кандидат после проверки формы и файла; кортеж идентичности приватный.
struct Candidate {
    display_name: String,
    kind: SessionCommandKind,
    outer_source: String,
    path: String,
    inner_source: String,
    scope: String,
    origin: String,
    base_dir: Option<String>,
    file_identity: (u64, u64),
}

/// Проекция живого ответа `get_commands` для доверенного физического cwd
/// и токена живого процесса. Отсутствие файлов кандидатов, их ссылки,
/// жёсткие ссылки, псевдонимы путей и любые несоответствия кортежа дают
/// `Unavailable` целиком; достоверно пустой ответ — `Empty`.
pub fn project_session_commands(
    cwd: &Path,
    reply: &Value,
    process_token: &str,
) -> SessionCommandsProjection {
    if !token_ok(process_token) {
        return SessionCommandsProjection::Unavailable;
    }
    match project_internal(cwd, reply) {
        None => SessionCommandsProjection::Unavailable,
        Some(candidates) if candidates.is_empty() => SessionCommandsProjection::Empty,
        Some(candidates) => SessionCommandsProjection::Choices(
            candidates
                .into_iter()
                .map(|candidate| {
                    let handle = SelectionHandle {
                        process_token: process_token.to_owned(),
                        display_name: candidate.display_name.clone(),
                        kind: candidate.kind,
                        outer_source: candidate.outer_source.clone(),
                        path: candidate.path.clone(),
                        inner_source: candidate.inner_source.clone(),
                        scope: candidate.scope.clone(),
                        origin: candidate.origin.clone(),
                        base_dir: candidate.base_dir.clone(),
                        file_identity: candidate.file_identity,
                    };
                    SessionCommandChoice {
                        display_name: candidate.display_name,
                        kind: candidate.kind,
                        handle,
                    }
                })
                .collect(),
        ),
    }
}

/// Повторная проверка ручки по свежему живому ответу того же процесса:
/// порядок посторонних строк несущественен, а смена кортежа источника,
/// суффиксное смещение, замена файла, новый токен процесса или новая
/// сталкивающаяся строка дают `Stale`.
pub fn revalidate_session_command(
    handle: &SelectionHandle,
    cwd: &Path,
    reply: &Value,
    process_token: &str,
) -> Result<ValidatedSessionCommand, SelectionRevalidationError> {
    if !token_ok(process_token) || handle.process_token != process_token {
        return Err(SelectionRevalidationError::Stale);
    }
    let candidates = project_internal(cwd, reply).ok_or(SelectionRevalidationError::Unavailable)?;
    let matches: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| {
            candidate.display_name == handle.display_name
                && candidate.kind == handle.kind
                && candidate.outer_source == handle.outer_source
                && candidate.path == handle.path
                && candidate.inner_source == handle.inner_source
                && candidate.scope == handle.scope
                && candidate.origin == handle.origin
                && candidate.base_dir == handle.base_dir
                && candidate.file_identity == handle.file_identity
        })
        .collect();
    if matches.len() != 1 {
        return Err(SelectionRevalidationError::Stale);
    }
    Ok(ValidatedSessionCommand {
        display_name: handle.display_name.clone(),
        kind: handle.kind,
    })
}

fn token_ok(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && token
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace())
}

fn project_internal(cwd: &Path, reply: &Value) -> Option<Vec<Candidate>> {
    let cwd_text = cwd.to_str()?;
    if cwd_text.is_empty() || cwd_text.len() > MAX_PATH_BYTES || !clean_absolute(cwd_text) {
        return None;
    }
    // Доверенный cwd обязан быть физическим каталогом уже на входе: ссылка
    // в любом компоненте пути отклоняется, а не разрешается молча.
    let root = crate::machine::nofollow::open_dir(cwd).ok()?;

    let commands = commands_of(reply)?;
    if commands.len() > MAX_COMMANDS {
        return None;
    }
    let mut rows = Vec::with_capacity(commands.len());
    for command in commands {
        rows.push(parse_row(command)?);
    }

    // Столкновения отображаемых имён видны во всём ответе до фильтрации:
    // пользовательская или встроенная строка с тем же именем (в любом
    // регистре) запрещает предлагать проектную строку с этим именем.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for row in &rows {
        *name_counts.entry(row.name.to_lowercase()).or_insert(0) += 1;
    }

    let pi_dir = if cwd_text == "/" {
        "/.pi".to_owned()
    } else {
        format!("{cwd_text}/.pi")
    };
    let prefix = format!("{pi_dir}/");

    let mut candidates = Vec::new();
    for row in &rows {
        if row.scope != "project" {
            continue;
        }
        if row.base_dir.as_deref() != Some(pi_dir.as_str()) {
            return None;
        }
        let rest = row.path.strip_prefix(prefix.as_str())?;
        let (kind, display_name, components) = match row.outer_source.as_str() {
            "skill" => {
                let parts: Vec<&str> = rest.split('/').collect();
                if parts.len() != 3 || parts[0] != "skills" || parts[2] != "SKILL.md" {
                    return None;
                }
                let dir = parts[1];
                if row.name == dir {
                    // Голый алиас навыка: вызов обыграют шаблоны и расширения,
                    // нормализовать его в `skill:<имя>` нельзя.
                    continue;
                }
                if row.name != format!("skill:{dir}") {
                    return None;
                }
                if !strict_token_ok(dir) {
                    return None;
                }
                (
                    SessionCommandKind::Skill,
                    row.name.clone(),
                    vec![
                        ".pi".to_owned(),
                        "skills".to_owned(),
                        dir.to_owned(),
                        "SKILL.md".to_owned(),
                    ],
                )
            }
            "prompt" => {
                let parts: Vec<&str> = rest.split('/').collect();
                if parts.len() != 2 || parts[0] != "prompts" {
                    return None;
                }
                let file = parts[1];
                let stem = file.strip_suffix(".md")?;
                if stem.is_empty() || row.name != stem {
                    return None;
                }
                if !strict_token_ok(stem) {
                    return None;
                }
                (
                    SessionCommandKind::Prompt,
                    row.name.clone(),
                    vec![".pi".to_owned(), "prompts".to_owned(), file.to_owned()],
                )
            }
            "extension" => {
                let parts: Vec<&str> = rest.split('/').collect();
                if parts.len() != 2 || parts[0] != "extensions" {
                    return None;
                }
                let file = parts[1];
                let stem = [".js", ".mjs", ".ts"]
                    .iter()
                    .find_map(|ext| file.strip_suffix(ext));
                let stem = stem?;
                if stem.is_empty() {
                    return None;
                }
                if file == GATE_FILE {
                    continue;
                }
                if row.name.contains(':') {
                    // `skill:`-тень навыка и нестабильные суффиксы `:<цифры>`
                    // не являются устойчивой идентичностью.
                    continue;
                }
                if !strict_token_ok(&row.name) {
                    return None;
                }
                (
                    SessionCommandKind::Extension,
                    row.name.clone(),
                    vec![".pi".to_owned(), "extensions".to_owned(), file.to_owned()],
                )
            }
            _ => return None,
        };
        if name_counts
            .get(&display_name.to_lowercase())
            .copied()
            .unwrap_or(0)
            != 1
        {
            continue;
        }
        let file_identity = verify_file(&root, &components)?;
        candidates.push(Candidate {
            display_name,
            kind,
            outer_source: row.outer_source.clone(),
            path: row.path.clone(),
            inner_source: row.inner_source.clone(),
            scope: row.scope.clone(),
            origin: row.origin.clone(),
            base_dir: row.base_dir.clone(),
            file_identity,
        });
    }
    Some(candidates)
}

/// Живой ответ либо полный RPC-кадр `response`/`get_commands`, либо тело
/// `data` с единственным полем `commands`; отказ и чужие формы запрещены.
fn commands_of(reply: &Value) -> Option<&Vec<Value>> {
    let fields = reply.as_object()?;
    if let Some(kind) = fields.get("type")
        && kind.as_str() != Some("response")
    {
        return None;
    }
    if let Some(command) = fields.get("command")
        && command.as_str() != Some("get_commands")
    {
        return None;
    }
    if let Some(success) = fields.get("success")
        && success.as_bool() != Some(true)
    {
        return None;
    }
    if let Some(error) = fields.get("error")
        && !error.is_null()
    {
        return None;
    }
    let body = match fields.get("data") {
        Some(data) => data,
        None => reply,
    };
    let body_fields = body.as_object()?;
    if body_fields.len() != 1 || !body_fields.contains_key("commands") {
        return None;
    }
    body_fields.get("commands")?.as_array()
}

/// Полная проверка одной строки до любой фильтрации: точный набор полей,
/// типы, границы длины, знакомые перечисления и согласованность кортежа
/// `sourceInfo` обязательны также для строк вне кандидатов.
fn parse_row(value: &Value) -> Option<Row> {
    let fields = value.as_object()?;
    if fields.len() != 4
        || !fields.contains_key("name")
        || !fields.contains_key("description")
        || !fields.contains_key("source")
        || !fields.contains_key("sourceInfo")
    {
        return None;
    }
    let name = required_str(fields, "name", MAX_NAME_BYTES)?;
    if !tier_name_ok(name) {
        return None;
    }
    // Описание не возвращается, но его отсутствие или порча означают
    // неполную запись.
    let description = required_str(fields, "description", MAX_DESCRIPTION_BYTES)?;
    if description.chars().any(char::is_control) {
        return None;
    }
    let outer_source = required_str(fields, "source", 16)?;
    match outer_source {
        "extension" | "prompt" | "skill" => {}
        _ => return None,
    }
    let info = fields.get("sourceInfo")?.as_object()?;
    if info.len() < 4
        || info.len() > 5
        || !info.contains_key("path")
        || !info.contains_key("source")
        || !info.contains_key("scope")
        || !info.contains_key("origin")
        || info.keys().any(|key| {
            !matches!(
                key.as_str(),
                "path" | "source" | "scope" | "origin" | "baseDir"
            )
        })
    {
        return None;
    }
    let path = required_str(info, "path", MAX_PATH_BYTES)?;
    if path.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return None;
    }
    let inner_source = required_str(info, "source", 16)?;
    match inner_source {
        "auto" | "builtin" => {}
        _ => return None,
    }
    let scope = required_str(info, "scope", 16)?;
    match scope {
        "project" | "user" | "temporary" => {}
        _ => return None,
    }
    let origin = required_str(info, "origin", 32)?;
    if origin != "top-level" {
        return None;
    }
    let base_dir = match info.get("baseDir") {
        None => None,
        Some(value) => {
            let text = value.as_str()?;
            if text.len() > MAX_PATH_BYTES || !clean_absolute(text) {
                return None;
            }
            Some(text.to_owned())
        }
    };
    // Согласованность кортежа: встроенные строки — временные и без baseDir,
    // автоматические — с каталогом базы, содержащим путь файла.
    match inner_source {
        "builtin" => {
            if scope != "temporary" || base_dir.is_some() || !synthetic_path_ok(path) {
                return None;
            }
        }
        "auto" => {
            if scope == "temporary" || !clean_absolute(path) {
                return None;
            }
            let base = base_dir.as_deref()?;
            let prefix = if base == "/" {
                "/".to_owned()
            } else {
                format!("{base}/")
            };
            if !path.starts_with(prefix.as_str()) {
                return None;
            }
        }
        _ => unreachable!("inner_source уже проверен"),
    }
    Some(Row {
        name: name.to_owned(),
        outer_source: outer_source.to_owned(),
        path: path.to_owned(),
        inner_source: inner_source.to_owned(),
        scope: scope.to_owned(),
        origin: origin.to_owned(),
        base_dir,
    })
}

fn required_str<'a>(
    fields: &'a Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Option<&'a str> {
    let text = fields.get(key)?.as_str()?;
    (text.len() <= max_bytes).then_some(text)
}

/// Синтетический путь встроенной команды (`builtin:<имя>` или `<имя>`):
/// одна безопасная компонента без слэшей и пробелов.
fn synthetic_path_ok(path: &str) -> bool {
    let inner = path.strip_prefix("builtin:").or_else(|| {
        path.strip_prefix('<')
            .and_then(|text| text.strip_suffix('>'))
    });
    let Some(inner) = inner else {
        return false;
    };
    !inner.is_empty()
        && inner.len() <= 64
        && inner.chars().all(|ch| {
            (ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')) && !visually_unsafe(ch)
        })
}

/// Чистый абсолютный путь по сырым сегментам строки: без управляющих и
/// невидимых символов, обратных слэшей, пустых сегментов, `.`/`..` и
/// завершающего слэша (кроме корня). Нормализация `Path` здесь не
/// применяется: она скрывает псевдонимы вида `/./`.
fn clean_absolute(text: &str) -> bool {
    if !text.starts_with('/')
        || text.contains('\\')
        || text
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || visually_unsafe(ch))
    {
        return false;
    }
    if text == "/" {
        return true;
    }
    !text.ends_with('/')
        && text
            .split('/')
            .skip(1)
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Базовая пригодность имени для любой строки, включая отфильтровываемые:
/// одна безопасная компонента, `skill:<компонента>` или
/// `<компонента>:<цифры>`; ведущий слэш, пробелы, управляющие, невидимые и
/// направленные символы запрещены всегда.
fn tier_name_ok(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.starts_with('/')
        || name.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || visually_unsafe(ch) || matches!(ch, '/' | '\\')
        })
    {
        return false;
    }
    let token_ok = |token: &str| {
        !token.is_empty()
            && token != "."
            && token != ".."
            && !token.starts_with(':')
            && !token.ends_with(':')
            && token
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    };
    if let Some(rest) = name.strip_prefix("skill:") {
        token_ok(rest) && !rest.contains(':')
    } else if let Some((head, tail)) = name.split_once(':') {
        token_ok(head) && !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit())
    } else {
        token_ok(name)
    }
}

/// Строгая подпись кандидата: ASCII-компонента, начинающаяся и
/// заканчивающаяся буквенно-цифровым символом, без `..`.
fn strict_token_ok(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_NAME_BYTES
        && !token.contains("..")
        && token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && token
            .chars()
            .last()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn visually_unsafe(ch: char) -> bool {
    let code = ch as u32;
    matches!(code,
        0x00AD
        | 0x0300..=0x036F
        | 0x0483..=0x0489
        | 0x200B..=0x200F
        | 0x202A..=0x202E
        | 0x2060..=0x2064
        | 0x20D0..=0x20F0
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFF9..=0xFFFB
        | 0xFDD0..=0xFDEF)
        || (code & 0xFFFE) == 0xFFFE
}

/// Каталог строго под дескриптором родителя, без перехода по ссылке.
fn open_dir_at(parent: &OwnedFd, name: &str) -> Option<OwnedFd> {
    let fd = rustix::fs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let kind = FileType::from_raw_mode(rustix::fs::fstat(&fd).ok()?.st_mode);
    (kind == FileType::Directory).then_some(fd)
}

fn regular_single_link(stat: &rustix::fs::Stat) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1
}

fn identity(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev, stat.st_ino)
}

/// Содержимое не читается: тип, одна ссылка и тождество записи сверяются
/// вокруг открытия от дескриптора корня проекта, чтобы ссылка, жёсткая
/// ссылка или замена файла между проверками были видны. Возвращается
/// тождество `(dev, ino)` для привязки ручки выбора.
fn verify_file(root: &OwnedFd, components: &[String]) -> Option<(u64, u64)> {
    let (file, dirs) = components.split_last()?;
    let mut stack: Vec<OwnedFd> = Vec::with_capacity(dirs.len());
    let mut parent = root;
    for dir in dirs {
        let fd = open_dir_at(parent, dir)?;
        stack.push(fd);
        parent = stack.last().expect("fd каталога только что открыт");
    }
    let before = rustix::fs::statat(parent, file, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if !regular_single_link(&before) {
        return None;
    }
    let fd = rustix::fs::openat(
        parent,
        file,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let opened = rustix::fs::fstat(&fd).ok()?;
    if !regular_single_link(&opened) {
        return None;
    }
    let after = rustix::fs::statat(parent, file, AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if !regular_single_link(&after)
        || identity(&before) != identity(&opened)
        || identity(&after) != identity(&opened)
    {
        return None;
    }
    Some(identity(&opened))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    const TOKEN: &str = "synthetic-process-generation-1";

    fn write_file(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text.as_bytes()).unwrap();
    }

    fn skill_row_at(cwd: &Path, name: &str) -> Value {
        let dir = cwd.join(".pi/skills").join(name);
        write_file(&dir.join("SKILL.md"), "synthetic skill\n");
        json!({
            "name": format!("skill:{name}"),
            "description": "synthetic project skill",
            "source": "skill",
            "sourceInfo": {
                "path": dir.join("SKILL.md"),
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": cwd.join(".pi"),
            },
        })
    }

    fn prompt_row_at(cwd: &Path, name: &str) -> Value {
        let file = cwd.join(".pi/prompts").join(format!("{name}.md"));
        write_file(&file, "synthetic prompt\n");
        json!({
            "name": name,
            "description": "synthetic project prompt",
            "source": "prompt",
            "sourceInfo": {
                "path": file,
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": cwd.join(".pi"),
            },
        })
    }

    fn extension_row_at(cwd: &Path, name: &str, file_name: &str) -> Value {
        let file = cwd.join(".pi/extensions").join(file_name);
        write_file(&file, "// synthetic extension\n");
        json!({
            "name": name,
            "description": "synthetic project extension",
            "source": "extension",
            "sourceInfo": {
                "path": file,
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": cwd.join(".pi"),
            },
        })
    }

    fn user_row(name: &str, source: &str) -> Value {
        let path = match source {
            "skill" => format!(
                "/synthetic/agent/skills/{}/SKILL.md",
                name.trim_start_matches("skill:")
            ),
            "prompt" => format!("/synthetic/agent/prompts/{name}.md"),
            _ => "/synthetic/agent/extensions/user-ext.js".to_owned(),
        };
        json!({
            "name": name,
            "description": "synthetic user row",
            "source": source,
            "sourceInfo": {
                "path": path,
                "source": "auto",
                "scope": "user",
                "origin": "top-level",
                "baseDir": "/synthetic/agent",
            },
        })
    }

    fn builtin_llama_row() -> Value {
        json!({
            "name": "llama",
            "description": "synthetic builtin",
            "source": "extension",
            "sourceInfo": {
                "path": "builtin:llama.cpp",
                "source": "builtin",
                "scope": "temporary",
                "origin": "top-level",
            },
        })
    }

    fn reply(rows: Vec<Value>) -> Value {
        json!({
            "type": "response",
            "command": "get_commands",
            "success": true,
            "data": {"commands": rows},
        })
    }

    fn project(dir: &tempfile::TempDir, rows: Vec<Value>) -> SessionCommandsProjection {
        project_session_commands(dir.path(), &reply(rows), TOKEN)
    }

    fn choices(dir: &tempfile::TempDir, rows: Vec<Value>) -> Vec<SessionCommandChoice> {
        match project(dir, rows) {
            SessionCommandsProjection::Choices(choices) => choices,
            other => panic!("expected choices, got {other:?}"),
        }
    }

    fn names(choices: &[SessionCommandChoice]) -> Vec<(&str, SessionCommandKind)> {
        choices
            .iter()
            .map(|choice| (choice.display_name(), choice.kind()))
            .collect()
    }

    #[test]
    fn positive_project_choices_in_reply_order_user_and_builtin_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(
            &dir,
            vec![
                builtin_llama_row(),
                user_row("onlyuser", "prompt"),
                prompt_row_at(dir.path(), "review"),
                skill_row_at(dir.path(), "triage"),
                extension_row_at(dir.path(), "deploy", "deploy-tools.mjs"),
            ],
        );
        assert_eq!(
            names(&got),
            [
                ("review", SessionCommandKind::Prompt),
                ("skill:triage", SessionCommandKind::Skill),
                ("deploy", SessionCommandKind::Extension),
            ]
        );
    }

    #[test]
    fn genuinely_empty_reply_is_empty_not_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project(&dir, vec![]), SessionCommandsProjection::Empty);
        assert_eq!(
            project(
                &dir,
                vec![user_row("onlyuser", "prompt"), builtin_llama_row()]
            ),
            SessionCommandsProjection::Empty
        );
    }

    #[test]
    fn reordered_unrelated_rows_revalidate_ok() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(
            &dir,
            vec![
                prompt_row_at(dir.path(), "alpha"),
                prompt_row_at(dir.path(), "beta"),
            ],
        );
        let handle = got[0].handle().clone();
        let fresh = reply(vec![
            prompt_row_at(dir.path(), "beta"),
            prompt_row_at(dir.path(), "alpha"),
            user_row("unrelated", "prompt"),
        ]);
        let validated = revalidate_session_command(&handle, dir.path(), &fresh, TOKEN).unwrap();
        assert_eq!(validated.display_name(), "alpha");
        assert_eq!(validated.kind(), SessionCommandKind::Prompt);
    }

    #[test]
    fn stale_on_source_rebinding_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(&dir, vec![prompt_row_at(dir.path(), "alpha")]);
        let handle = got[0].handle().clone();
        // То же отображаемое имя теперь User-строка: проектного кандидата нет.
        let fresh = reply(vec![user_row("alpha", "prompt")]);
        assert_eq!(
            revalidate_session_command(&handle, dir.path(), &fresh, TOKEN),
            Err(SelectionRevalidationError::Stale)
        );
    }

    #[test]
    fn suffix_churn_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(&dir, vec![extension_row_at(dir.path(), "tool", "tool.js")]);
        let handle = got[0].handle().clone();
        let fresh = reply(vec![extension_row_at(dir.path(), "tool:1", "tool.js")]);
        assert_eq!(
            revalidate_session_command(&handle, dir.path(), &fresh, TOKEN),
            Err(SelectionRevalidationError::Stale)
        );
    }

    #[test]
    fn extension_shadowing_skill_excludes_shadowed_invocation_only() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(
            &dir,
            vec![
                skill_row_at(dir.path(), "dupskill"),
                user_row("skill:dupskill", "extension"),
                prompt_row_at(dir.path(), "other"),
            ],
        );
        assert_eq!(names(&got), [("other", SessionCommandKind::Prompt)]);
    }

    #[test]
    fn duplicate_case_aliases_are_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(
            &dir,
            vec![
                prompt_row_at(dir.path(), "Thing"),
                prompt_row_at(dir.path(), "thing"),
                prompt_row_at(dir.path(), "other"),
            ],
        );
        assert_eq!(names(&got), [("other", SessionCommandKind::Prompt)]);
    }

    #[test]
    fn unstable_suffix_gate_and_builtin_are_not_offered() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(
            &dir,
            vec![
                extension_row_at(dir.path(), "dup:1", "one.js"),
                extension_row_at(dir.path(), "gatecmd", "canterlot-pi-gate.mjs"),
                builtin_llama_row(),
                prompt_row_at(dir.path(), "keep"),
            ],
        );
        assert_eq!(names(&got), [("keep", SessionCommandKind::Prompt)]);
    }

    #[test]
    fn bare_skill_alias_is_not_offered_or_normalized() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".pi/skills/plain");
        write_file(&skill_dir.join("SKILL.md"), "synthetic\n");
        let bare = json!({
            "name": "plain",
            "description": "synthetic bare skill",
            "source": "skill",
            "sourceInfo": {
                "path": skill_dir.join("SKILL.md"),
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": dir.path().join(".pi"),
            },
        });
        assert_eq!(project(&dir, vec![bare]), SessionCommandsProjection::Empty);
    }

    #[test]
    fn malformed_and_oversize_rows_are_unavailable_even_when_user_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let good = || prompt_row_at(dir.path(), "good");

        let mut missing = user_row("personal", "prompt");
        missing.as_object_mut().unwrap().remove("sourceInfo");
        assert_eq!(
            project(&dir, vec![good(), missing]),
            SessionCommandsProjection::Unavailable
        );

        let mut extra = user_row("personal", "prompt");
        extra["unexpected"] = json!(true);
        assert_eq!(
            project(&dir, vec![good(), extra]),
            SessionCommandsProjection::Unavailable
        );

        let mut unknown_source = user_row("personal", "prompt");
        unknown_source["source"] = json!("mystery");
        assert_eq!(
            project(&dir, vec![good(), unknown_source]),
            SessionCommandsProjection::Unavailable
        );

        let mut long_desc = user_row("personal", "prompt");
        long_desc["description"] = json!("x".repeat(513));
        assert_eq!(
            project(&dir, vec![good(), long_desc]),
            SessionCommandsProjection::Unavailable
        );

        let too_many: Vec<Value> = (0..=256)
            .map(|i| user_row(&format!("user{i}"), "prompt"))
            .collect();
        assert_eq!(
            project(&dir, too_many),
            SessionCommandsProjection::Unavailable
        );

        let refused = json!({
            "type": "response", "command": "get_commands", "success": false,
            "error": "synthetic refusal", "data": {"commands": []},
        });
        assert_eq!(
            project_session_commands(dir.path(), &refused, TOKEN),
            SessionCommandsProjection::Unavailable
        );
    }

    #[test]
    fn unsafe_names_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "/leading",
            "has space",
            "trailing ",
            "\u{202e}reversed",
            "a/b",
            "a\tb",
        ] {
            let mut row = user_row("personal", "prompt");
            row["name"] = json!(bad);
            assert_eq!(
                project(&dir, vec![prompt_row_at(dir.path(), "good"), row]),
                SessionCommandsProjection::Unavailable,
                "name {bad:?}"
            );
        }
    }

    #[test]
    fn project_path_and_name_mismatch_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        // skill:foo указывает на каталог bar.
        let wrong_dir = dir.path().join(".pi/skills/bar");
        write_file(&wrong_dir.join("SKILL.md"), "synthetic\n");
        let mismatched_skill = json!({
            "name": "skill:foo",
            "description": "synthetic",
            "source": "skill",
            "sourceInfo": {
                "path": wrong_dir.join("SKILL.md"),
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": dir.path().join(".pi"),
            },
        });
        assert_eq!(
            project(&dir, vec![mismatched_skill]),
            SessionCommandsProjection::Unavailable
        );
        // Псевдоним с .. в проектном пути.
        let mut alias = prompt_row_at(dir.path(), "good");
        alias["sourceInfo"]["path"] = json!(format!(
            "{}/.pi/prompts/../prompts/good.md",
            dir.path().display()
        ));
        assert_eq!(
            project(&dir, vec![alias]),
            SessionCommandsProjection::Unavailable
        );
        // Отсутствующий файл кандидата.
        let missing = json!({
            "name": "absent",
            "description": "synthetic",
            "source": "prompt",
            "sourceInfo": {
                "path": dir.path().join(".pi/prompts/absent.md"),
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": dir.path().join(".pi"),
            },
        });
        assert_eq!(
            project(&dir, vec![missing]),
            SessionCommandsProjection::Unavailable
        );
    }

    #[test]
    fn symlinked_and_hardlinked_candidate_files_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file: PathBuf = outside.path().join("outside.md");
        write_file(&outside_file, "synthetic outside\n");

        // Файл-ссылка.
        let linked_file = dir.path().join(".pi/prompts/linked.md");
        std::fs::create_dir_all(linked_file.parent().unwrap()).unwrap();
        symlink(&outside_file, &linked_file).unwrap();
        let mut row = prompt_row_at(dir.path(), "linked");
        // prompt_row_at создал настоящий файл; подменяем его ссылкой заново.
        std::fs::remove_file(&linked_file).unwrap();
        symlink(&outside_file, &linked_file).unwrap();
        row["sourceInfo"]["path"] = json!(linked_file);
        assert_eq!(
            project(&dir, vec![row]),
            SessionCommandsProjection::Unavailable
        );

        // Каталог на пути — ссылка.
        let dir2 = tempfile::tempdir().unwrap();
        let prompts_target = outside.path().join("prompts");
        std::fs::create_dir_all(&prompts_target).unwrap();
        write_file(&prompts_target.join("via-dir.md"), "synthetic\n");
        std::fs::create_dir_all(dir2.path().join(".pi")).unwrap();
        symlink(&prompts_target, dir2.path().join(".pi/prompts")).unwrap();
        let via_dir = json!({
            "name": "via-dir",
            "description": "synthetic",
            "source": "prompt",
            "sourceInfo": {
                "path": dir2.path().join(".pi/prompts/via-dir.md"),
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": dir2.path().join(".pi"),
            },
        });
        assert_eq!(
            project(&dir2, vec![via_dir]),
            SessionCommandsProjection::Unavailable
        );

        // Жёсткая ссылка (nlink > 1).
        let dir3 = tempfile::tempdir().unwrap();
        let hard = dir3.path().join(".pi/prompts/hardlinked.md");
        std::fs::create_dir_all(hard.parent().unwrap()).unwrap();
        std::fs::hard_link(&outside_file, &hard).unwrap();
        let hard_row = json!({
            "name": "hardlinked",
            "description": "synthetic",
            "source": "prompt",
            "sourceInfo": {
                "path": hard,
                "source": "auto",
                "scope": "project",
                "origin": "top-level",
                "baseDir": dir3.path().join(".pi"),
            },
        });
        assert_eq!(
            project(&dir3, vec![hard_row]),
            SessionCommandsProjection::Unavailable
        );
    }

    #[test]
    fn replaced_candidate_file_is_stale_on_revalidation() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(&dir, vec![prompt_row_at(dir.path(), "alpha")]);
        let handle = got[0].handle().clone();
        let target = dir.path().join(".pi/prompts/alpha.md");
        // Замена новым файлом через rename: inode гарантированно другой,
        // пока исходный файл ещё существует при создании замены.
        let replacement = dir.path().join("replacement-synthetic.md");
        write_file(&replacement, "replacement synthetic\n");
        std::fs::rename(&replacement, &target).unwrap();
        let fresh = reply(vec![prompt_row_at(dir.path(), "alpha")]);
        // prompt_row_at перезаписал файл тем же содержимым через запись; inode мог
        // сохраниться при записи поверх, поэтому замена выше уже произошла до fresh.
        assert_eq!(
            revalidate_session_command(&handle, dir.path(), &fresh, TOKEN),
            Err(SelectionRevalidationError::Stale)
        );
    }

    #[test]
    fn newly_conflicting_row_is_stale_on_revalidation() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(&dir, vec![prompt_row_at(dir.path(), "alpha")]);
        let handle = got[0].handle().clone();
        let fresh = reply(vec![
            prompt_row_at(dir.path(), "alpha"),
            user_row("alpha", "extension"),
        ]);
        assert_eq!(
            revalidate_session_command(&handle, dir.path(), &fresh, TOKEN),
            Err(SelectionRevalidationError::Stale)
        );
    }

    #[test]
    fn process_token_mismatch_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let got = choices(&dir, vec![prompt_row_at(dir.path(), "alpha")]);
        let handle = got[0].handle().clone();
        let fresh = reply(vec![prompt_row_at(dir.path(), "alpha")]);
        assert_eq!(
            revalidate_session_command(&handle, dir.path(), &fresh, "other-generation"),
            Err(SelectionRevalidationError::Stale)
        );
    }

    #[test]
    fn debug_and_errors_do_not_leak_paths_token_or_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let secret_token = "TOKEN_SYNTHETIC_SECRET_1";
        let mut row = prompt_row_at(dir.path(), "alpha");
        row["description"] = json!("DESCRIPTION_SYNTHETIC_SECRET");
        let projection = project_session_commands(dir.path(), &reply(vec![row]), secret_token);
        let debug = format!("{projection:?}");
        assert!(!debug.contains(secret_token), "{debug}");
        assert!(!debug.contains("DESCRIPTION_SYNTHETIC_SECRET"), "{debug}");
        let root = dir.path().to_string_lossy().into_owned();
        assert!(!debug.contains(&root), "{debug}");
        let SessionCommandsProjection::Choices(choices) = &projection else {
            panic!("expected choices, got {projection:?}");
        };
        let handle_debug = format!("{:?}", choices[0].handle());
        assert!(!handle_debug.contains(secret_token), "{handle_debug}");
        assert!(!handle_debug.contains(&root), "{handle_debug}");
        let fresh = reply(vec![user_row("alpha", "prompt")]);
        let error =
            revalidate_session_command(choices[0].handle(), dir.path(), &fresh, secret_token)
                .unwrap_err();
        let text = error.to_string();
        assert!(!text.contains(secret_token), "{text}");
        assert!(!text.contains(&root), "{text}");
        assert!(!format!("{error:?}").contains(secret_token));
    }
}
