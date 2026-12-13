//! Проекция живого `skills/list` в имена проектных навыков для сессии.
//! Только просмотр: пути, описания и содержимое наружу не идут, вызов навыка
//! эта проекция не разрешает и не подразумевает.

use serde_json::Value;
use std::path::Path;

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
const MAX_DEPENDENCIES: usize = 16;

/// Проекция ответа `skills/list` для точного физического `cwd`.
pub fn project_skills_list(_cwd: &Path, _reply: &Value) -> SkillsProjection {
    let _bounds = (
        MAX_GROUPS,
        MAX_TOTAL_SKILLS,
        MAX_PATH_BYTES,
        MAX_DESCRIPTION_BYTES,
        MAX_SCOPE_BYTES,
        MAX_PLUGIN_BYTES,
        MAX_DEPENDENCIES,
    );
    SkillsProjection::Unavailable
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
            "pluginId": "",
        })
    }

    fn user_row(name: &str) -> Value {
        json!({
            "name": name,
            "description": "synthetic user skill",
            "path": format!("/synthetic/codex-home/skills/{name}/SKILL.md"),
            "scope": "user",
            "enabled": true,
            "pluginId": "",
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
            "pluginId": "",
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
        let mut plugin = repo_row(dir.path(), "plug");
        plugin["pluginId"] = json!("example@example");
        let mut dependent = repo_row(dir.path(), "needs-dep");
        dependent["dependencies"] = json!([{"type": "mcp", "value": "synthetic"}]);
        let got = project(&dir, vec![plugin, dependent, repo_row(dir.path(), "plain")]);
        assert_eq!(got, SkillsProjection::Names(vec!["plain".into()]));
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
            "pluginId": "",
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
            "pluginId": "",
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
        let mut mutations: Vec<Box<dyn Fn(&mut Value)>> = vec![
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
