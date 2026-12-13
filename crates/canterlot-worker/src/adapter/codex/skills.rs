//! Проекция живого `skills/list` в имена проектных навыков для сессии.
//! Только просмотр: пути, описания и содержимое наружу не идут, вызов навыка
//! эта проекция не разрешает и не подразумевает.
//!
//! Транспорт, версию CLI, живость процесса, тред и свежесть ответа проверяет
//! вызывающий этап: сюда приходят уже доставленный ответ и доверенный
//! физический `cwd`. Проверка не гарантирует, что сам Codex при обнаружении
//! не читал другие источники, и не атомарна с возможным чтением файла при
//! ходе: содержимое здесь не читается, следующий этап обязан перепроверять
//! привязку в момент использования.

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use serde_json::{Map, Value};
use std::{collections::HashSet, os::fd::OwnedFd, path::Path};

/// Итог проекции: недоступно, достоверно пусто или имена для показа.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsProjection {
    Unavailable,
    Empty,
    Names(Vec<String>),
}

const MAX_GROUPS: usize = 16;
const MAX_SKILLS_PER_GROUP: usize = 256;
const MAX_TOTAL_SKILLS: usize = 1024;
const MAX_NAME_BYTES: usize = 64;
const MAX_PATH_BYTES: usize = 2048;
const MAX_DESCRIPTION_BYTES: usize = 4096;
const MAX_SCOPE_BYTES: usize = 32;
const MAX_PLUGIN_BYTES: usize = 256;
const MAX_DEPENDENCY_TOOLS: usize = 16;
const MAX_TOOL_TYPE_BYTES: usize = 128;
const MAX_TOOL_VALUE_BYTES: usize = 1024;
const MAX_TOOL_TEXT_BYTES: usize = 1024;

/// Одна запись ответа после полной структурной проверки. Описание не хранится:
/// оно нужно только как признак целостной записи и наружу не идёт.
struct Row {
    name: String,
    path: String,
    scope: String,
    enabled: bool,
    plugin: bool,
    has_dependencies: bool,
}

impl Row {
    fn candidate(&self) -> bool {
        self.enabled && self.scope == "repo" && !self.plugin && !self.has_dependencies
    }
}

/// Проекция ответа `skills/list` для точного физического `cwd`.
///
/// Любая неполнота ответа, неоднозначность подписи или непроверяемый файл
/// кандидата даёт `Unavailable` целиком: частичной проекции нет. Записи вне
/// кандидатов (выключенные, пользовательские, системные, административные,
/// плагинные, с зависимостями) сначала проходят ту же структурную проверку и
/// только потом отбрасываются.
pub fn project_skills_list(cwd: &Path, reply: &Value) -> SkillsProjection {
    match project(cwd, reply) {
        Some(names) if names.is_empty() => SkillsProjection::Empty,
        Some(names) => SkillsProjection::Names(names),
        None => SkillsProjection::Unavailable,
    }
}

fn project(cwd: &Path, reply: &Value) -> Option<Vec<String>> {
    let cwd_text = cwd.to_str()?;
    if cwd_text.is_empty() || cwd_text.len() > MAX_PATH_BYTES || !clean_absolute(cwd_text) {
        return None;
    }
    // Доверенный cwd обязан быть физическим каталогом уже на входе: ссылка в
    // любом компоненте пути отклоняется, а не разрешается молча.
    let root = crate::machine::nofollow::open_dir(cwd).ok()?;

    let body = response_body(reply)?;
    let groups = body.get("data")?.as_array()?;
    if groups.is_empty() || groups.len() > MAX_GROUPS {
        return None;
    }

    let mut seen_cwds: HashSet<&str> = HashSet::new();
    let mut total = 0usize;
    let mut matching: Option<Vec<Row>> = None;
    for group in groups {
        let fields = group.as_object()?;
        let group_cwd = required_str(fields, "cwd", MAX_PATH_BYTES)?;
        if !clean_absolute(group_cwd) || !seen_cwds.insert(group_cwd) {
            return None;
        }
        // Частичный ответ недопустим ни в одной группе, не только в нашей.
        if !fields
            .get("errors")?
            .as_array()
            .is_some_and(|errors| errors.is_empty())
        {
            return None;
        }
        let skills = fields.get("skills")?.as_array()?;
        if skills.len() > MAX_SKILLS_PER_GROUP {
            return None;
        }
        total += skills.len();
        if total > MAX_TOTAL_SKILLS {
            return None;
        }
        let mut rows = Vec::with_capacity(skills.len());
        for skill in skills {
            rows.push(parse_row(skill)?);
        }
        // Столкновения проверяются до фильтрации по включению, области,
        // плагину и зависимостям, иначе скрытый дубликат выглядел бы чистым.
        let mut labels: HashSet<(&str, String)> = HashSet::new();
        let mut paths: HashSet<&str> = HashSet::new();
        for row in &rows {
            if !labels.insert((row.scope.as_str(), row.name.to_lowercase()))
                || !paths.insert(row.path.as_str())
            {
                return None;
            }
        }
        if group_cwd == cwd_text {
            if matching.is_some() {
                return None;
            }
            matching = Some(rows);
        }
    }
    let rows = matching?;

    let candidates: Vec<&Row> = rows.iter().filter(|row| row.candidate()).collect();
    if candidates.is_empty() {
        return Some(Vec::new());
    }
    let agents = open_dir_at(&root, ".agents")?;
    let skills_dir = open_dir_at(&agents, "skills")?;
    let mut names = Vec::with_capacity(candidates.len());
    for row in candidates {
        if !strict_name_ok(&row.name) {
            return None;
        }
        let expected = cwd
            .join(".agents")
            .join("skills")
            .join(&row.name)
            .join("SKILL.md");
        // Сравнение по строке, а не по компонентам `Path`: нормализация
        // компонентов скрыла бы псевдонимы вида `/./` и завершающий слэш.
        if expected.to_str() != Some(row.path.as_str()) {
            return None;
        }
        verify_skill_file(&skills_dir, &row.name)?;
        names.push(row.name.clone());
    }
    Some(names)
}

/// Живой ответ приходит либо телом результата, либо в JSON-RPC обёртке;
/// обе формы в одной записи недопустимы.
fn response_body(reply: &Value) -> Option<&Value> {
    let fields = reply.as_object()?;
    if fields.contains_key("method") || fields.contains_key("error") {
        return None;
    }
    match fields.get("result") {
        Some(result) => {
            if fields.contains_key("data") || !result.is_object() {
                return None;
            }
            Some(result)
        }
        None => Some(reply),
    }
}

/// Полная проверка одной записи до любой фильтрации: обязательные поля,
/// типы, границы длины и знакомая область обязательны всегда.
fn parse_row(value: &Value) -> Option<Row> {
    let fields = value.as_object()?;
    let name = required_str(fields, "name", MAX_NAME_BYTES)?;
    if !tier_name_ok(name) {
        return None;
    }
    // Описание не возвращается, но его отсутствие означает неполную запись.
    required_str(fields, "description", MAX_DESCRIPTION_BYTES)?;
    let path = required_str(fields, "path", MAX_PATH_BYTES)?;
    if !clean_absolute(path) {
        return None;
    }
    let scope = required_str(fields, "scope", MAX_SCOPE_BYTES)?;
    match scope {
        "repo" | "user" | "system" | "admin" => {}
        _ => return None,
    }
    let enabled = fields.get("enabled")?.as_bool()?;
    // Предлагаемым считается только отсутствующий или null `pluginId`:
    // любая строка, включая пустую, означает плагинную запись.
    let plugin = match fields.get("pluginId") {
        None | Some(Value::Null) => false,
        Some(Value::String(plugin)) => {
            if plugin.len() > MAX_PLUGIN_BYTES || plugin.chars().any(char::is_control) {
                return None;
            }
            true
        }
        Some(_) => return None,
    };
    let has_dependencies = parse_dependencies(fields.get("dependencies"))?;
    Some(Row {
        name: name.to_owned(),
        path: path.to_owned(),
        scope: scope.to_owned(),
        enabled,
        plugin,
        has_dependencies,
    })
}

/// Точная форма `dependencies` из протокола 0.177.4: поле отсутствует, null
/// или объект с обязательным массивом `tools`; массив верхнего уровня протоколом не предусмотрен и запрещён целиком.
fn parse_dependencies(value: Option<&Value>) -> Option<bool> {
    let dependencies = match value {
        None | Some(Value::Null) => return Some(false),
        Some(Value::Object(dependencies)) => dependencies,
        Some(_) => return None,
    };
    let tools = dependencies.get("tools")?.as_array()?;
    if tools.len() > MAX_DEPENDENCY_TOOLS {
        return None;
    }
    for tool in tools {
        let tool = tool.as_object()?;
        required_tool_str(tool, "type", MAX_TOOL_TYPE_BYTES)?;
        required_tool_str(tool, "value", MAX_TOOL_VALUE_BYTES)?;
        for optional in ["command", "description", "transport", "url"] {
            match tool.get(optional) {
                None | Some(Value::Null) => {}
                Some(Value::String(text)) => {
                    if text.len() > MAX_TOOL_TEXT_BYTES || text.chars().any(char::is_control) {
                        return None;
                    }
                }
                Some(_) => return None,
            }
        }
    }
    Some(!tools.is_empty())
}

fn required_tool_str(fields: &Map<String, Value>, key: &str, max_bytes: usize) -> Option<()> {
    let text = fields.get(key)?.as_str()?;
    if text.is_empty() || text.len() > max_bytes || text.chars().any(char::is_control) {
        return None;
    }
    Some(())
}

fn required_str<'a>(
    fields: &'a Map<String, Value>,
    key: &str,
    max_bytes: usize,
) -> Option<&'a str> {
    let text = fields.get(key)?.as_str()?;
    (text.len() <= max_bytes).then_some(text)
}

/// Чистый абсолютный путь по сырым сегментам строки: без управляющих
/// символов, обратных слэшей, пустых сегментов, `.`/`..` и завершающего
/// слэша (кроме корня). Нормализация `Path` здесь не применяется: она
/// скрывает псевдонимы вида `/./`.
fn clean_absolute(text: &str) -> bool {
    if !text.starts_with('/') || text.contains('\\') || text.chars().any(char::is_control) {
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

/// Базовая пригодность имени для любой записи, включая отфильтровываемые.
fn tier_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .chars()
            .all(|ch| !ch.is_control() && !ch.is_whitespace() && ch != '/' && ch != '\\')
}

/// Строгая подпись кандидата: одна визуально однозначная компонента пути.
fn strict_name_ok(name: &str) -> bool {
    if !tier_name_ok(name) || name.contains("..") {
        return false;
    }
    let first = name.chars().next().is_some_and(char::is_alphanumeric);
    let last = name.chars().last().is_some_and(char::is_alphanumeric);
    first
        && last
        && name.chars().all(|ch| {
            (ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')) && !visually_unsafe(ch)
        })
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

/// Содержимое не читается: сверяются тип, одна ссылка и тождество записи
/// вокруг открытия, чтобы замена файла между проверками была видна.
fn verify_skill_file(skills_dir: &OwnedFd, name: &str) -> Option<()> {
    let dir = open_dir_at(skills_dir, name)?;
    let before = rustix::fs::statat(&dir, "SKILL.md", AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if !regular_single_link(&before) {
        return None;
    }
    let fd = rustix::fs::openat(
        &dir,
        "SKILL.md",
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let opened = rustix::fs::fstat(&fd).ok()?;
    if !regular_single_link(&opened) {
        return None;
    }
    let after = rustix::fs::statat(&dir, "SKILL.md", AtFlags::SYMLINK_NOFOLLOW).ok()?;
    if !regular_single_link(&after)
        || identity(&before) != identity(&opened)
        || identity(&after) != identity(&opened)
    {
        return None;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    fn write_skill(cwd: &Path, name: &str) {
        let dir = cwd.join(".agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), b"synthetic skill\n").unwrap();
    }

    fn cwd_string(cwd: &Path) -> String {
        cwd.to_str().unwrap().to_owned()
    }

    fn repo_row(cwd: &Path, name: &str) -> Value {
        json!({
            "name": name,
            "description": "synthetic project skill",
            "path": cwd.join(".agents/skills").join(name).join("SKILL.md"),
            "scope": "repo",
            "enabled": true,
        })
    }

    fn user_row(name: &str) -> Value {
        json!({
            "name": name,
            "description": "synthetic user skill",
            "path": format!("/synthetic/codex-home/skills/{name}/SKILL.md"),
            "scope": "user",
            "enabled": true,
        })
    }

    fn group(cwd: &Path, skills: Vec<Value>) -> Value {
        json!({"cwd": cwd_string(cwd), "skills": skills, "errors": []})
    }

    fn reply_with(skills: Vec<Value>, cwd: &Path) -> Value {
        json!({"data": [group(cwd, skills)]})
    }

    fn project(dir: &tempfile::TempDir, skills: Vec<Value>) -> SkillsProjection {
        project_skills_list(dir.path(), &reply_with(skills, dir.path()))
    }

    #[test]
    fn returns_names_of_valid_project_skills_in_reply_order() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "review");
        write_skill(dir.path(), "deploy-notes");
        let got = project(
            &dir,
            vec![
                repo_row(dir.path(), "review"),
                repo_row(dir.path(), "deploy-notes"),
            ],
        );
        assert_eq!(
            got,
            SkillsProjection::Names(vec!["review".into(), "deploy-notes".into()])
        );
    }

    #[test]
    fn accepts_a_jsonrpc_envelope_as_well_as_the_result_object() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "review");
        let envelope = json!({
            "id": 7,
            "result": reply_with(vec![repo_row(dir.path(), "review")], dir.path()),
        });
        assert_eq!(
            project_skills_list(dir.path(), &envelope),
            SkillsProjection::Names(vec!["review".into()])
        );
        let both = json!({
            "data": [],
            "result": reply_with(vec![repo_row(dir.path(), "review")], dir.path()),
        });
        assert_eq!(
            project_skills_list(dir.path(), &both),
            SkillsProjection::Unavailable
        );
        let with_error = json!({"id": 7, "error": {"code": -1, "message": "synthetic"}});
        assert_eq!(
            project_skills_list(dir.path(), &with_error),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn genuinely_empty_group_is_empty_not_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(project(&dir, vec![]), SkillsProjection::Empty);
    }

    #[test]
    fn same_name_in_user_scope_is_nonofferable_and_repo_name_wins() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "shared");
        let got = project(
            &dir,
            vec![user_row("shared"), repo_row(dir.path(), "shared")],
        );
        assert_eq!(got, SkillsProjection::Names(vec!["shared".into()]));
    }

    #[test]
    fn only_nonofferable_rows_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let disabled_repo = json!({
            "name": "off",
            "description": "synthetic",
            "path": dir.path().join(".agents/skills/off/SKILL.md"),
            "scope": "repo",
            "enabled": false,
        });
        let system_row = json!({
            "name": "bundled",
            "description": "synthetic",
            "path": "/synthetic/codex/skills/bundled/SKILL.md",
            "scope": "system",
            "enabled": true,
        });
        let got = project(&dir, vec![user_row("personal"), disabled_repo, system_row]);
        assert_eq!(got, SkillsProjection::Empty);
    }

    #[test]
    fn plugin_and_dependency_rows_are_nonofferable() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "plain");
        write_skill(dir.path(), "null-fields");
        let mut plugin = repo_row(dir.path(), "plug");
        plugin["pluginId"] = json!("example@example");
        let mut empty_plugin = repo_row(dir.path(), "empty-plug");
        empty_plugin["pluginId"] = json!("");
        let mut dependent = repo_row(dir.path(), "needs-dep");
        dependent["dependencies"] = json!({"tools": [{"type": "mcp", "value": "synthetic"}]});
        let mut null_fields = repo_row(dir.path(), "null-fields");
        null_fields["pluginId"] = Value::Null;
        null_fields["dependencies"] = Value::Null;
        let got = project(
            &dir,
            vec![
                plugin,
                empty_plugin,
                dependent,
                repo_row(dir.path(), "plain"),
                null_fields,
            ],
        );
        assert_eq!(
            got,
            SkillsProjection::Names(vec!["plain".into(), "null-fields".into()])
        );
        // Пустая строка pluginId не равна отсутствию плагина.
        let mut only_empty = repo_row(dir.path(), "plain");
        only_empty["pluginId"] = json!("");
        assert_eq!(project(&dir, vec![only_empty]), SkillsProjection::Empty);
    }

    #[test]
    fn invalid_dependency_shapes_are_unavailable_even_when_filterable() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "good");
        for dependencies in [
            json!([]),
            json!([{"type": "mcp", "value": "synthetic"}]),
            json!({}),
            json!({"tools": "synthetic"}),
            json!({"tools": [{}]}),
            json!({"tools": [{"type": "mcp"}]}),
            json!({"tools": [{"value": "synthetic"}]}),
            json!({"tools": [{"type": 1, "value": "synthetic"}]}),
            json!({"tools": [{"type": "mcp", "value": 2}]}),
            json!({"tools": [{"type": "mcp", "value": "synthetic", "command": 3}]}),
            json!({"tools": [{"type": "mcp", "value": "synthetic", "url": true}]}),
            json!("synthetic"),
            json!(42),
        ] {
            let mut bad = user_row("personal");
            bad["dependencies"] = dependencies;
            assert_eq!(
                project(&dir, vec![repo_row(dir.path(), "good"), bad]),
                SkillsProjection::Unavailable
            );
        }
        // Неверный тип pluginId — та же неполная запись до фильтрации.
        let mut bad_plugin = user_row("personal");
        bad_plugin["pluginId"] = json!(3);
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "good"), bad_plugin]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn path_aliases_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "aliased");
        let base = cwd_string(dir.path());
        for alias in [
            format!("{base}/./.agents/skills/aliased/SKILL.md"),
            format!("{base}/.agents/skills/aliased/SKILL.md/"),
            format!("{base}//.agents/skills/aliased/SKILL.md"),
            format!("{base}/.agents/skills/../skills/aliased/SKILL.md"),
            format!("{base}/.agents/./skills/aliased/SKILL.md"),
        ] {
            let mut row = repo_row(dir.path(), "aliased");
            row["path"] = json!(alias);
            assert_eq!(project(&dir, vec![row]), SkillsProjection::Unavailable);
        }
        // Псевдоним в самом cwd группы не принимается как точное совпадение.
        let aliased_cwd = format!("{base}/.");
        let aliased_group = json!({"data": [{
            "cwd": aliased_cwd,
            "skills": [repo_row(dir.path(), "aliased")],
            "errors": [],
        }]});
        assert_eq!(
            project_skills_list(dir.path(), &aliased_group),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn duplicate_names_collide_before_filtering() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "dup");
        // Выключенный дубликат в той же области запрещает всю проекцию.
        let mut disabled_dup = repo_row(dir.path(), "dup");
        disabled_dup["enabled"] = json!(false);
        disabled_dup["path"] = json!(dir.path().join(".agents/skills/dup-other/SKILL.md"));
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "dup"), disabled_dup]),
            SkillsProjection::Unavailable
        );
        // Дубликат пользовательской области тоже виден до фильтрации.
        let mut second_user = user_row("personal");
        second_user["enabled"] = json!(false);
        second_user["path"] = json!("/synthetic/codex-home/other/SKILL.md");
        assert_eq!(
            project(&dir, vec![user_row("personal"), second_user]),
            SkillsProjection::Unavailable
        );
        // Регистровый вариант той же подписи не различается для глаза.
        let mut case_dup = repo_row(dir.path(), "DUP");
        case_dup["path"] = json!(dir.path().join(".agents/skills/DUP/SKILL.md"));
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "dup"), case_dup]),
            SkillsProjection::Unavailable
        );
        // Один и тот же путь у разных записей запрещает проекцию.
        let mut same_path = user_row("elsewhere");
        same_path["path"] = repo_row(dir.path(), "dup")["path"].clone();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "dup"), same_path]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn selects_exactly_one_matching_cwd_group_without_leaking_others() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "mine");
        let reply = json!({"data": [
            group(other.path(), vec![repo_row(other.path(), "foreign")]),
            group(dir.path(), vec![repo_row(dir.path(), "mine")]),
        ]});
        assert_eq!(
            project_skills_list(dir.path(), &reply),
            SkillsProjection::Names(vec!["mine".into()])
        );
        // Группы нужного cwd нет — недоступно, а не пусто.
        let only_other = json!({"data": [group(other.path(), vec![])]});
        assert_eq!(
            project_skills_list(dir.path(), &only_other),
            SkillsProjection::Unavailable
        );
        // Два совпавших cwd недопустимы.
        let twice = json!({"data": [
            group(dir.path(), vec![repo_row(dir.path(), "mine")]),
            group(dir.path(), vec![]),
        ]});
        assert_eq!(
            project_skills_list(dir.path(), &twice),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn group_errors_make_the_whole_projection_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "review");
        let mut bad = group(dir.path(), vec![repo_row(dir.path(), "review")]);
        bad["errors"] = json!([{"message": "synthetic partial failure"}]);
        assert_eq!(
            project_skills_list(dir.path(), &json!({"data": [bad]})),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn candidate_outside_the_project_layout_is_unavailable_without_partial_names() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "good");
        // Файл существует, но не под <cwd>/.agents/skills/<name>/.
        let legacy_dir = dir.path().join(".codex/skills/legacy");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("SKILL.md"), b"synthetic\n").unwrap();
        let legacy = json!({
            "name": "legacy",
            "description": "synthetic",
            "path": legacy_dir.join("SKILL.md"),
            "scope": "repo",
            "enabled": true,
        });
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "good"), legacy]),
            SkillsProjection::Unavailable
        );
        // Каталог на пути не совпадает с именем навыка.
        let mismatched_dir = dir.path().join(".agents/skills/someone-else");
        std::fs::create_dir_all(&mismatched_dir).unwrap();
        std::fs::write(mismatched_dir.join("SKILL.md"), b"synthetic\n").unwrap();
        let mismatched = json!({
            "name": "claimed",
            "description": "synthetic",
            "path": mismatched_dir.join("SKILL.md"),
            "scope": "repo",
            "enabled": true,
        });
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "good"), mismatched]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn missing_or_nonregular_skill_file_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "absent")]),
            SkillsProjection::Unavailable
        );
        let as_dir = dir.path().join(".agents/skills/asdir/SKILL.md");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "asdir")]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn symlinked_components_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_skill = outside.path().join("hidden/SKILL.md");
        std::fs::create_dir_all(outside_skill.parent().unwrap()).unwrap();
        std::fs::write(&outside_skill, b"synthetic\n").unwrap();

        // .agents — ссылка наружу.
        let agents_outside = outside.path().join("agents-root");
        std::fs::create_dir_all(agents_outside.join("skills/linked")).unwrap();
        std::fs::write(
            agents_outside.join("skills/linked/SKILL.md"),
            b"synthetic\n",
        )
        .unwrap();
        symlink(&agents_outside, dir.path().join(".agents")).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "linked")]),
            SkillsProjection::Unavailable
        );
        std::fs::remove_file(dir.path().join(".agents")).unwrap();

        // Каталог навыка — ссылка наружу.
        let skills_root = dir.path().join(".agents/skills");
        std::fs::create_dir_all(&skills_root).unwrap();
        symlink(outside.path().join("hidden"), skills_root.join("linked")).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "linked")]),
            SkillsProjection::Unavailable
        );
        std::fs::remove_file(skills_root.join("linked")).unwrap();

        // Сам SKILL.md — ссылка наружу.
        let real_dir = skills_root.join("linked");
        std::fs::create_dir_all(&real_dir).unwrap();
        symlink(&outside_skill, real_dir.join("SKILL.md")).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "linked")]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn hardlinked_skill_file_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("shared.md");
        std::fs::write(&outside_file, b"synthetic\n").unwrap();
        let skill_dir = dir.path().join(".agents/skills/linked-once");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::hard_link(&outside_file, skill_dir.join("SKILL.md")).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "linked-once")]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn replaced_skill_file_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("replacement.md");
        std::fs::write(&outside_file, b"synthetic\n").unwrap();
        write_skill(dir.path(), "swapped");
        let target = dir.path().join(".agents/skills/swapped/SKILL.md");
        std::fs::remove_file(&target).unwrap();
        symlink(&outside_file, target).unwrap();
        assert_eq!(
            project(&dir, vec![repo_row(dir.path(), "swapped")]),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn linked_project_parent_is_unavailable() {
        let base = tempfile::tempdir().unwrap();
        let real_project = base.path().join("project");
        std::fs::create_dir_all(&real_project).unwrap();
        write_skill(&real_project, "review");
        let link_base = base.path().join("link");
        symlink(base.path(), &link_base).unwrap();
        let linked_cwd: PathBuf = link_base.join("project");
        let reply = reply_with(vec![repo_row(&linked_cwd, "review")], &linked_cwd);
        assert_eq!(
            project_skills_list(&linked_cwd, &reply),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn relative_cwd_is_unavailable() {
        let relative = Path::new("relative/project");
        let reply = json!({"data": [{
            "cwd": "relative/project",
            "skills": [],
            "errors": [],
        }]});
        assert_eq!(
            project_skills_list(relative, &reply),
            SkillsProjection::Unavailable
        );
    }

    #[test]
    fn malformed_rows_are_unavailable_even_when_they_would_be_filtered() {
        let dir = tempfile::tempdir().unwrap();
        write_skill(dir.path(), "good");
        type MutateRow = Box<dyn Fn(&mut Value)>;
        let mut mutations: Vec<MutateRow> = vec![
            Box::new(|row| {
                row.as_object_mut().unwrap().remove("enabled");
            }),
            Box::new(|row| {
                row["enabled"] = json!("true");
            }),
            Box::new(|row| {
                row.as_object_mut().unwrap().remove("path");
            }),
            Box::new(|row| {
                row.as_object_mut().unwrap().remove("scope");
            }),
            Box::new(|row| {
                row.as_object_mut().unwrap().remove("description");
            }),
            Box::new(|row| {
                row["scope"] = json!("cloud");
            }),
            Box::new(|row| {
                row["path"] = json!("relative/SKILL.md");
            }),
        ];
        for mutate in mutations.drain(..) {
            // Порча ставится на пользовательской записи: фильтр её бы спрятал.
            let mut bad = user_row("personal");
            mutate(&mut bad);
            assert_eq!(
                project(&dir, vec![repo_row(dir.path(), "good"), bad]),
                SkillsProjection::Unavailable
            );
        }
        // Группа без поля ошибок неполна.
        let mut incomplete = group(dir.path(), vec![]);
        incomplete.as_object_mut().unwrap().remove("errors");
        assert_eq!(
            project_skills_list(dir.path(), &json!({"data": [incomplete]})),
            SkillsProjection::Unavailable
        );
        // Не объект, не массив и чужая форма ответа.
        for bad_reply in [
            json!(null),
            json!({"data": {}}),
            json!({"data": [{"cwd": cwd_string(dir.path()), "skills": {}, "errors": []}]}),
        ] {
            assert_eq!(
                project_skills_list(dir.path(), &bad_reply),
                SkillsProjection::Unavailable
            );
        }
    }

    #[test]
    fn over_limit_rows_and_names_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let many: Vec<Value> = (0..=MAX_SKILLS_PER_GROUP)
            .map(|index| user_row(&format!("skill-{index}")))
            .collect();
        assert_eq!(project(&dir, many), SkillsProjection::Unavailable);
        let long_name = "a".repeat(MAX_NAME_BYTES + 1);
        let mut row = user_row(&long_name);
        row["path"] = json!(format!("/synthetic/codex-home/skills/{long_name}/SKILL.md"));
        assert_eq!(project(&dir, vec![row]), SkillsProjection::Unavailable);
    }

    #[test]
    fn visually_unsafe_candidate_names_are_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "has space",
            "has/slash",
            "..",
            "-leading",
            "trailing-",
            "double..dot",
            "\u{202e}reversed",
        ] {
            let mut row = repo_row(dir.path(), "placeholder");
            row["name"] = json!(name);
            row["path"] = json!(
                dir.path()
                    .join(".agents/skills")
                    .join("placeholder/SKILL.md")
            );
            assert_eq!(
                project(&dir, vec![row]),
                SkillsProjection::Unavailable,
                "name {name:?}"
            );
        }
    }
}
