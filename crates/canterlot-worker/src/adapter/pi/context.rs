//! Контекстные файлы Pi для режимов «Без инструкций» и пресета.
//!
//! Pi ищет `AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md` и
//! `CLAUDE.MD` от рабочего каталога до корня файловой системы, поэтому в
//! «Без инструкций» в контекст попадали личные файлы владельца. Для этих режимов
//! Pi запускается с `--no-context-files`, а воркер сам собирает разрешённые файлы
//! от корня репозитория вниз до рабочего каталога и передаёт их текстом через
//! `--append-system-prompt`.

use crate::adapter::{InstructionMode, InstructionSpec};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// Порядок кандидатов Pi (`loadContextFileFromDir`): первый существующий файл
/// каталога выигрывает.
pub const CANDIDATES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// Предел одного файла: больше модель всё равно не прочитает осмысленно, а
/// контекст Pi ограничен.
const MAX_FILE_BYTES: usize = 64 * 1024;
/// Предел всего собранного текста вместе с текстом пресета.
const MAX_TOTAL_BYTES: usize = 256 * 1024;

/// Выбранный контекстный файл с путём относительно корня репозитория.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub relative: String,
    pub content: String,
}

/// Что не удалось прочитать или пришлось сократить: в ленту идёт диагностикой,
/// запуск не прерывает.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: &'static str,
    pub relative: String,
}

/// Результат выбора файлов.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub root: PathBuf,
    pub files: Vec<ContextFile>,
    pub problems: Vec<Problem>,
}

/// Файл, записанный для `--append-system-prompt`; `None` — режим владельца.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub path: Option<PathBuf>,
    pub problems: Vec<Problem>,
    /// Инструкция подсказки следующего сообщения вошла в файл целиком.
    pub inline_included: bool,
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Корень репозитория: ближайший каталог от рабочего вверх с записью `.git`;
/// без git — сам рабочий каталог. Pi работает от физического cwd, поэтому
/// символические ссылки рабочего каталога раскрываются.
fn root(workdir: &Path) -> PathBuf {
    crate::adapter::claude_code::process::repository_root(workdir)
}

/// Взять кандидата каталога так, как это делает Pi: первый существующий
/// обычный файл. Нечитаемый файл даёт диагностику, но поиск продолжается.
fn pick(dir: &Path, relative_dir: &Path, problems: &mut Vec<Problem>) -> Option<ContextFile> {
    for name in CANDIDATES {
        let path = dir.join(name);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if !metadata.is_file() {
            continue;
        }
        let relative = if relative_dir.as_os_str().is_empty() {
            name.to_owned()
        } else {
            format!("{}/{}", relative_dir.display(), name)
        };
        match fs::read(&path) {
            Ok(bytes) => {
                return Some(ContextFile {
                    path,
                    relative,
                    content: String::from_utf8_lossy(&bytes).into_owned(),
                });
            }
            Err(_) => problems.push(Problem {
                kind: "context_file_unreadable",
                relative,
            }),
        }
    }
    None
}

/// Разрешённые файлы от корня репозитория вниз до рабочего каталога. Файлы
/// строго выше корня не читаются; если корень — сам `$HOME`, его личные файлы
/// исключены. Связанная рабочая копия git: её корень — ближайший `.git`
/// (сам каталог или файл), а файл основного репозитория лежит выше корня и в
/// выбор не попадает, как и затенённый файл в Pi.
pub fn select(workdir: &Path, home: &Path) -> Selection {
    let workdir = canonical(workdir);
    let home = canonical(home);
    let root = root(&workdir);
    let mut selection = Selection {
        root: root.clone(),
        ..Selection::default()
    };
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut current = Some(workdir.as_path());
    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir == root {
            break;
        }
        current = dir.parent();
    }
    chain.reverse();
    let skip_home = root == home;
    for dir in chain {
        if skip_home && dir == home {
            continue;
        }
        let relative_dir = dir.strip_prefix(&root).unwrap_or(Path::new(""));
        if let Some(file) = pick(&dir, relative_dir, &mut selection.problems) {
            selection.files.push(file);
        }
    }
    selection
}

/// Текст для `--append-system-prompt`: контекстные файлы в форме Pi
/// (`<project_instructions path="…">`), затем текст пресета.
pub fn render(files: &[ContextFile], preset: Option<&str>) -> String {
    let mut out = String::new();
    if !files.is_empty() {
        out.push_str("Project-specific instructions and guidelines:\n\n");
        for (index, file) in files.iter().enumerate() {
            if index > 0 {
                out.push_str("\n\n");
            }
            out.push_str(&format!(
                "<project_instructions path=\"{}\">\n{}\n</project_instructions>",
                file.relative, file.content
            ));
        }
    }
    if let Some(preset) = preset.filter(|text| !text.is_empty()) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(preset);
    }
    out
}

fn cut(text: &mut String, limit: usize) -> bool {
    if text.len() <= limit {
        return false;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Собрать текст, сократив файлы до пределов; сокращение — диагностикой.
fn bounded(files: Vec<ContextFile>, preset: Option<&str>) -> (String, Vec<Problem>) {
    let mut problems = Vec::new();
    let mut kept: Vec<ContextFile> = Vec::new();
    for mut file in files {
        if cut(&mut file.content, MAX_FILE_BYTES) {
            problems.push(Problem {
                kind: "context_file_truncated",
                relative: file.relative.clone(),
            });
        }
        kept.push(file);
    }
    // Общий предел держим целыми файлами, чтобы не разрезать заголовок или
    // закрывающий тег: лишние файлы в конец не попадают.
    let mut text = render(&kept, preset);
    while text.len() > MAX_TOTAL_BYTES && !kept.is_empty() {
        let dropped = kept.pop().expect("checked above");
        problems.push(Problem {
            kind: "context_file_truncated",
            relative: dropped.relative,
        });
        text = render(&kept, preset);
    }
    if cut(&mut text, MAX_TOTAL_BYTES) {
        problems.push(Problem {
            kind: "context_file_truncated",
            relative: ".".into(),
        });
    }
    (text, problems)
}

/// Записать `<exec_dir>/canterlot-instructions.md` (0600) для режимов без
/// инструкций владельца; в режиме владельца устаревший файл удаляется.
/// Подсказка DIL и инструкция подсказки следующего сообщения дописываются один раз
/// после собранного текста, в этом порядке; в режиме владельца с подсказкой файл несёт
/// только их, а поиск контекстных файлов Pi при этом не отключается (вызывающий не
/// ставит `--no-context-files`).
pub fn prepare(
    exec_dir: &Path,
    workdir: &Path,
    home: &Path,
    instructions: &InstructionSpec,
    dil_hint: bool,
    inline_revision: u64,
) -> io::Result<Prepared> {
    let path = exec_dir.join("canterlot-instructions.md");
    if instructions.mode == InstructionMode::Owner && !dil_hint && inline_revision == 0 {
        match fs::symlink_metadata(&path) {
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        return Ok(Prepared {
            path: None,
            problems: Vec::new(),
            inline_included: false,
        });
    }
    let (text, problems, inline_included) = if instructions.mode == InstructionMode::Owner {
        // Подсказки одни: контекстные файлы Pi читает сам, дублировать их нельзя.
        let text = crate::adapter::dil_guidance::append_to("", dil_hint);
        let included = inline_revision > 0;
        (
            crate::adapter::inline_next_guidance::append_to(&text, inline_revision),
            Vec::new(),
            included,
        )
    } else {
        let selection = select(workdir, home);
        let preset =
            (instructions.mode == InstructionMode::Preset).then_some(instructions.text.as_str());
        let (text, mut problems) = bounded(selection.files, preset);
        problems.extend(selection.problems);
        // Подсказка DIL занимает место в общем пределе и не вытесняет текст:
        // не влезает целиком — пропускается, собранное не урезается.
        let text = crate::adapter::dil_guidance::append_to_within(&text, dil_hint, MAX_TOTAL_BYTES);
        let (text, inline_included) = crate::adapter::inline_next_guidance::append_to_within(
            &text,
            inline_revision,
            MAX_TOTAL_BYTES,
        );
        (text, problems, inline_included)
    };
    fs::create_dir_all(exec_dir)?;
    let temporary = exec_dir.join(format!(
        ".canterlot-instructions.md.tmp-{}",
        std::process::id()
    ));
    fs::write(&temporary, text.as_bytes())?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    fs::rename(&temporary, &path)?;
    Ok(Prepared {
        path: Some(path),
        problems,
        inline_included,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn names(selection: &Selection) -> Vec<&str> {
        selection
            .files
            .iter()
            .map(|file| file.relative.as_str())
            .collect()
    }

    fn repo(root: &Path) -> PathBuf {
        let repo = root.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        repo
    }

    #[test]
    fn selects_from_the_root_down_to_the_workdir_and_skips_above_and_home() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        let workdir = repo.join("crates/app");
        fs::create_dir_all(&workdir).unwrap();
        write(&home.join("CLAUDE.md"), "HOME_CANARY");
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        write(&repo.join("crates/CLAUDE.md"), "CRATES_CANARY");
        write(&workdir.join("AGENTS.md"), "APP_CANARY");

        let selection = select(&workdir, &home);

        assert_eq!(selection.root, repo);
        assert_eq!(
            names(&selection),
            ["AGENTS.md", "crates/CLAUDE.md", "crates/app/AGENTS.md"]
        );
        let text = render(&selection.files, None);
        assert!(text.contains("ROOT_CANARY"), "{text}");
        assert!(text.contains("CRATES_CANARY"), "{text}");
        assert!(text.contains("APP_CANARY"), "{text}");
        assert!(!text.contains("HOME_CANARY"), "{text}");
        assert!(selection.problems.is_empty(), "{selection:?}");
    }

    #[test]
    fn agents_wins_over_claude_in_the_same_directory() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), "AGENTS_CANARY");
        write(&repo.join("CLAUDE.md"), "CLAUDE_CANARY");
        write(&repo.join("AGENTS.override.md"), "OVERRIDE_CANARY");

        let selection = select(&repo, &home);

        assert_eq!(names(&selection), ["AGENTS.override.md"]);
        assert_eq!(selection.files[0].content, "OVERRIDE_CANARY");

        fs::remove_file(repo.join("AGENTS.override.md")).unwrap();
        let selection = select(&repo, &home);
        assert_eq!(names(&selection), ["AGENTS.md"]);
        assert_eq!(selection.files[0].content, "AGENTS_CANARY");
    }

    #[test]
    fn without_git_only_the_workdir_file_is_used() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let workdir = home.join("plain/deep");
        fs::create_dir_all(&workdir).unwrap();
        write(&home.join("AGENTS.md"), "HOME_CANARY");
        write(&home.join("plain/CLAUDE.md"), "PLAIN_CANARY");
        write(&workdir.join("AGENTS.md"), "DEEP_CANARY");

        let selection = select(&workdir, &home);

        assert_eq!(selection.root, workdir);
        assert_eq!(names(&selection), ["AGENTS.md"]);
        assert_eq!(selection.files[0].content, "DEEP_CANARY");
    }

    #[test]
    fn workdir_equal_home_without_git_gives_nothing() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        fs::create_dir_all(&home).unwrap();
        write(&home.join("CLAUDE.md"), "HOME_CANARY");

        let selection = select(&home, &home);

        assert!(selection.files.is_empty(), "{selection:?}");
    }

    #[test]
    fn git_root_at_home_excludes_home_files() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let workdir = home.join("sub");
        fs::create_dir_all(home.join(".git")).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        write(&home.join("CLAUDE.md"), "HOME_CANARY");
        write(&home.join("AGENTS.md"), "HOME_CANARY");
        write(&workdir.join("AGENTS.md"), "SUB_CANARY");

        let selection = select(&workdir, &home);

        assert_eq!(selection.root, home);
        assert_eq!(names(&selection), ["sub/AGENTS.md"]);
        assert_eq!(selection.files[0].content, "SUB_CANARY");
    }

    #[test]
    fn symlinked_workdir_uses_the_physical_path() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = td.path().join("real/repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        write(&sub.join("CLAUDE.md"), "SUB_CANARY");
        let link = td.path().join("link");
        symlink(&repo, &link).unwrap();

        let selection = select(&link.join("sub"), &home);

        assert_eq!(selection.root, repo);
        assert_eq!(names(&selection), ["AGENTS.md", "sub/CLAUDE.md"]);
    }

    #[test]
    fn render_keeps_pis_project_instructions_shape_then_the_preset() {
        let files = vec![
            ContextFile {
                path: PathBuf::from("/srv/repo/AGENTS.md"),
                relative: "AGENTS.md".into(),
                content: "ROOT".into(),
            },
            ContextFile {
                path: PathBuf::from("/srv/repo/sub/CLAUDE.md"),
                relative: "sub/CLAUDE.md".into(),
                content: "SUB".into(),
            },
        ];
        let text = render(&files, Some("PRESET_CANARY"));
        let expected = concat!(
            "Project-specific instructions and guidelines:\n\n",
            "<project_instructions path=\"AGENTS.md\">\nROOT\n</project_instructions>\n\n",
            "<project_instructions path=\"sub/CLAUDE.md\">\nSUB\n</project_instructions>\n\n",
            "PRESET_CANARY",
        );
        assert_eq!(text, expected);
        assert_eq!(render(&[], None), "");
        assert_eq!(render(&[], Some("ONLY_PRESET")), "ONLY_PRESET");
    }

    #[test]
    fn oversized_files_are_cut_with_a_problem() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), &"a".repeat(MAX_FILE_BYTES + 10));

        let selection = select(&repo, &home);
        let (text, problems) = bounded(selection.files, None);

        assert!(text.len() < MAX_FILE_BYTES + 200, "{}", text.len());
        assert!(
            problems
                .iter()
                .any(|problem| problem.kind == "context_file_truncated"),
            "{problems:?}"
        );
        assert!(text.ends_with("</project_instructions>"), "{text}");
    }

    #[test]
    fn total_size_drops_later_files_with_a_problem_and_keeps_the_shape() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        let mut workdir = repo.clone();
        for name in ["a", "b", "c", "d", "e"] {
            workdir = workdir.join(name);
            fs::create_dir_all(&workdir).unwrap();
            write(&workdir.join("AGENTS.md"), &"x".repeat(MAX_FILE_BYTES));
        }

        let selection = select(&workdir, &home);
        assert_eq!(selection.files.len(), 5);
        let (text, problems) = bounded(selection.files, None);

        assert!(text.len() <= MAX_TOTAL_BYTES, "{}", text.len());
        assert!(text.ends_with("</project_instructions>"), "{text}");
        let cut: Vec<&str> = problems
            .iter()
            .filter(|problem| problem.kind == "context_file_truncated")
            .map(|problem| problem.relative.as_str())
            .collect();
        assert!(!cut.is_empty(), "{problems:?}");
        assert!(
            cut.iter().any(|path| path.ends_with("e/AGENTS.md")),
            "{cut:?}"
        );
    }

    #[test]
    fn linked_worktree_root_shadows_the_main_repository_file() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let main = td.path().join("main");
        fs::create_dir_all(main.join(".git")).unwrap();
        write(&main.join("AGENTS.md"), "MAIN_CANARY");
        let worktree = main.join("feat");
        fs::create_dir_all(worktree.join("sub")).unwrap();
        write(
            &worktree.join(".git"),
            "gitdir: /srv/main/.git/worktrees/feat",
        );
        write(&worktree.join("AGENTS.md"), "WORKTREE_CANARY");

        let selection = select(&worktree.join("sub"), &home);

        assert_eq!(selection.root, worktree);
        assert_eq!(names(&selection), ["AGENTS.md"]);
        assert_eq!(selection.files[0].content, "WORKTREE_CANARY");
    }

    #[test]
    fn prepare_writes_a_private_file_with_context_and_preset() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let exec = td.path().join("exec");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "PRESET_CANARY".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };

        let prepared = prepare(&exec, &repo, &home, &spec, false, 0).unwrap();

        let path = prepared.path.expect("instructions file");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("ROOT_CANARY"), "{text}");
        assert!(text.contains("PRESET_CANARY"), "{text}");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn prepare_appends_the_dil_guidance_once_after_context_and_preset() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        let exec = td.path().join("exec");
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "PRESET_CANARY".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };

        let prepared = prepare(&exec, &repo, &home, &spec, true, 0).unwrap();
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();

        assert!(text.contains("ROOT_CANARY"), "{text}");
        assert!(text.contains("PRESET_CANARY"), "{text}");
        assert_eq!(
            text.matches("<<<CANTERLOT-DIL-GUIDANCE>>>").count(),
            1,
            "{text}"
        );
        assert!(
            text.rfind("<<<CANTERLOT-DIL-GUIDANCE>>>").unwrap()
                > text.find("PRESET_CANARY").unwrap(),
            "the guidance follows the preserved preset text: {text}"
        );
    }

    #[test]
    fn prepare_appends_the_inline_next_guidance_after_dil() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        let exec = td.path().join("exec");
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "PRESET_CANARY".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };

        let prepared = prepare(&exec, &repo, &home, &spec, true, 4).unwrap();
        assert!(prepared.inline_included);
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();
        assert_eq!(
            text.matches("<<<CANTERLOT-INLINE-NEXT>>>").count(),
            1,
            "{text}"
        );
        let dil = text.find("<<<CANTERLOT-DIL-GUIDANCE>>>").unwrap();
        let inline = text.find("<<<CANTERLOT-INLINE-NEXT>>>").unwrap();
        assert!(inline > dil, "DIL stays first: {text}");
        assert!(inline > text.find("PRESET_CANARY").unwrap(), "{text}");

        // Без ревизии байты прежние: инструкции подсказки нет.
        let prepared = prepare(&exec, &repo, &home, &spec, true, 0).unwrap();
        assert!(!prepared.inline_included);
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();
        assert!(!text.contains("CANTERLOT-INLINE-NEXT"), "{text}");
    }

    #[test]
    fn owner_markers_do_not_suppress_the_inline_next_guidance() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let workdir = td.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "preset <<<CANTERLOT-INLINE-NEXT>>> <<<END-CANTERLOT-INLINE-NEXT>>>".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };
        let prepared = prepare(&td.path().join("exec"), &workdir, &home, &spec, false, 4).unwrap();
        assert!(prepared.inline_included);
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();
        let guidance =
            crate::adapter::inline_next_guidance::INLINE_NEXT_GUIDANCE.trim_end_matches('\n');
        assert_eq!(text.matches(guidance).count(), 1, "{text}");
    }

    #[test]
    fn owner_mode_carries_only_the_inline_next_guidance_when_dil_is_off() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let workdir = td.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let spec = InstructionSpec {
            mode: InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let prepared = prepare(&td.path().join("exec"), &workdir, &home, &spec, false, 7).unwrap();
        assert!(prepared.inline_included);
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();
        assert!(text.contains("<<<CANTERLOT-INLINE-NEXT>>>"), "{text}");
        assert!(!text.contains("CANTERLOT-DIL-GUIDANCE"), "{text}");
    }

    #[test]
    fn prepare_skips_the_hint_when_it_would_exceed_the_total_limit() {
        let td = TempDir::new().unwrap();
        let workdir = td.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let exec = td.path().join("exec");
        // Пресет ровно в пределе: подсказка целиком не влезает и не урезает его.
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "a".repeat(MAX_TOTAL_BYTES),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };

        let prepared = prepare(&exec, &workdir, &workdir, &spec, true, 0).unwrap();
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();

        assert!(text.len() <= MAX_TOTAL_BYTES, "{}", text.len());
        assert!(
            !text.contains("CANTERLOT-DIL-GUIDANCE"),
            "the hint is skipped whole rather than truncated or overflowing"
        );
        assert!(text.starts_with('a'), "the preset text is preserved");
    }

    #[test]
    fn prepare_appends_the_hint_when_it_fits_the_total_limit() {
        let td = TempDir::new().unwrap();
        let workdir = td.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let exec = td.path().join("exec");
        let framed = crate::adapter::dil_guidance::DIL_GUIDANCE.trim_end_matches('\n');
        let spec = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "a".repeat(MAX_TOTAL_BYTES - framed.len() - 4),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };

        let prepared = prepare(&exec, &workdir, &workdir, &spec, true, 0).unwrap();
        let text = fs::read_to_string(prepared.path.expect("instructions file")).unwrap();

        assert_eq!(
            text.matches("<<<CANTERLOT-DIL-GUIDANCE>>>").count(),
            1,
            "the hint fits whole"
        );
        assert!(text.len() <= MAX_TOTAL_BYTES, "{}", text.len());
    }

    #[test]
    fn prepare_removes_the_file_in_owner_mode() {
        let td = TempDir::new().unwrap();
        let workdir = td.path().join("work");
        fs::create_dir_all(&workdir).unwrap();
        let exec = td.path().join("exec");
        let preset = InstructionSpec {
            mode: InstructionMode::Preset,
            text: "PRESET_CANARY".into(),
            preset_id: None,
            revision: 1,
            title: String::new(),
        };
        let path = prepare(&exec, &workdir, &workdir, &preset, false, 0)
            .unwrap()
            .path
            .unwrap();
        assert!(path.is_file());

        let owner = InstructionSpec {
            mode: InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };
        let prepared = prepare(&exec, &workdir, &workdir, &owner, false, 0).unwrap();
        assert!(prepared.path.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn prepare_in_owner_mode_with_the_hint_writes_only_the_hint() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("home");
        let repo = repo(&home);
        write(&repo.join("AGENTS.md"), "ROOT_CANARY");
        let exec = td.path().join("exec");
        let owner = InstructionSpec {
            mode: InstructionMode::Owner,
            text: String::new(),
            preset_id: None,
            revision: 0,
            title: String::new(),
        };

        let prepared = prepare(&exec, &repo, &home, &owner, true, 0).unwrap();
        assert!(
            !prepared.inline_included,
            "a resumed owner session with inline disabled confirms no revision"
        );
        let text = fs::read_to_string(prepared.path.expect("hint file")).unwrap();

        assert_eq!(
            text.matches("<<<CANTERLOT-DIL-GUIDANCE>>>").count(),
            1,
            "DIL survives an inline disable: {text}"
        );
        assert!(
            !text.contains("<<<CANTERLOT-INLINE-NEXT>>>"),
            "the disabled inline hint is absent: {text}"
        );
        assert!(
            !text.contains("ROOT_CANARY"),
            "owner context files stay Pi's own business, not duplicated: {text}"
        );
        let mode = fs::metadata(exec.join("canterlot-instructions.md"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
