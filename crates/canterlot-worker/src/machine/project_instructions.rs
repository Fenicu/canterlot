//! Файлы инструкций проекта сессии: `CLAUDE.md`, `AGENTS.md` и
//! `AGENTS.override.md` в рабочем каталоге и во всех каталогах выше него до
//! корня git-репозитория. Без репозитория — только рабочий каталог.
//!
//! Клиент называет файл только непрозрачным идентификатором из списка, путь
//! строит воркер. Каждый кандидат обязан лежать ровно в ожидаемом каталоге:
//! каталог-ссылка в цепочке отказывает (`outside_root`), а не уводит в чужое
//! место. Создавать файл можно только в рабочем каталоге или в корне
//! репозитория; правка идёт через те же проверки и атомарную запись, что и
//! глобальные файлы (см. `owner_instructions`).

use super::owner_instructions::{
    self, CODE_CREATE_NOT_ALLOWED, CODE_INVALID, CODE_NOT_UTF8, CODE_OUTSIDE_ROOT, CODE_SYMLINK,
    CODE_TOO_LARGE, DIGEST_ABSENT, MAX_OWNER_FILE_BYTES, REASON_SYMLINK, ReadOutcome,
};
use canterlot_proto::worker::v1::ProjectFile;
use std::path::{Component, Path, PathBuf};

const NAMES: &[&str] = &["CLAUDE.md", "AGENTS.md", "AGENTS.override.md"];

struct Candidate {
    expected: PathBuf,
    dir: PathBuf,
    file_id: String,
    path: String,
    can_create: bool,
    outside: bool,
}

struct View {
    root: PathBuf,
    candidates: Vec<Candidate>,
}

/// Раскрыть `.` и `..` без перехода по ссылкам: цепочку проверяем в том виде,
/// в каком её назвала сессия, а не в раскрытом виде.
fn normalize_absolute(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => out = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Корень репозитория: ближайший каталог вверх, где есть `.git` (файл или
/// каталог). Без него корнем считается сам рабочий каталог.
fn repo_root(workdir: &Path) -> PathBuf {
    let mut dir = workdir.to_path_buf();
    loop {
        if dir.join(".git").exists() {
            return dir;
        }
        let Some(parent) = dir.parent() else {
            return workdir.to_path_buf();
        };
        dir = parent.to_path_buf();
    }
}

fn candidate_id(expected: &Path) -> String {
    owner_instructions::content_digest(expected.to_string_lossy().as_bytes())
}

fn view(raw_workdir: &str) -> Result<View, &'static str> {
    if raw_workdir.contains('\0') {
        return Err(CODE_OUTSIDE_ROOT);
    }
    let workdir = normalize_absolute(Path::new(raw_workdir)).ok_or(CODE_OUTSIDE_ROOT)?;
    let root = repo_root(&workdir);
    let mut dirs = Vec::new();
    let mut dir = workdir.clone();
    loop {
        if dirs.len() >= 64 {
            break;
        }
        dirs.push(dir.clone());
        if dir == root {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent.to_path_buf();
    }
    let mut candidates = Vec::new();
    for dir in dirs {
        // Ссылка в цепочке: ожидаемый каталог не совпадает с раскрытым.
        let outside = std::fs::canonicalize(&dir)
            .map(|canonical| canonical != dir)
            .unwrap_or(true);
        let can_create = !outside && (dir == workdir || dir == root);
        for name in NAMES {
            let expected = dir.join(name);
            let Some(relative) = expected.strip_prefix(&root).ok() else {
                continue;
            };
            let Some(path) = relative.to_str() else {
                continue;
            };
            candidates.push(Candidate {
                file_id: candidate_id(&expected),
                path: path.to_owned(),
                expected,
                dir: dir.clone(),
                can_create,
                outside,
            });
        }
    }
    Ok(View { root, candidates })
}

fn entry(candidate: &Candidate) -> ProjectFile {
    let base = ProjectFile {
        file_id: candidate.file_id.clone(),
        path: candidate.path.clone(),
        ..Default::default()
    };
    if candidate.outside {
        return ProjectFile {
            reason: CODE_OUTSIDE_ROOT.into(),
            digest: DIGEST_ABSENT.into(),
            ..base
        };
    }
    match owner_instructions::read_text(&candidate.expected, &candidate.dir) {
        ReadOutcome::Text {
            size,
            mtime,
            digest,
            ..
        } => ProjectFile {
            present: true,
            size,
            mtime_ms: mtime,
            digest,
            ..base
        },
        ReadOutcome::Symlink => ProjectFile {
            reason: REASON_SYMLINK.into(),
            digest: DIGEST_ABSENT.into(),
            ..base
        },
        ReadOutcome::Absent => ProjectFile {
            can_create: candidate.can_create,
            digest: DIGEST_ABSENT.into(),
            ..base
        },
    }
}

/// Список файлов проекта: корень репозитория и записи в порядке от рабочего
/// каталога вверх. Каждый существующий файл читается для отпечатка.
pub fn list(raw_workdir: &str) -> Result<(String, Vec<ProjectFile>), &'static str> {
    let view = view(raw_workdir)?;
    let files = view.candidates.iter().map(entry).collect();
    Ok((view.root.to_string_lossy().into_owned(), files))
}

pub struct ReadResult {
    pub file: Option<ProjectFile>,
    pub content: String,
    pub truncated: bool,
    pub code: &'static str,
}

fn find<'a>(view: &'a View, file_id: &str) -> Result<&'a Candidate, &'static str> {
    view.candidates
        .iter()
        .find(|candidate| candidate.file_id == file_id)
        .ok_or(CODE_OUTSIDE_ROOT)
}

/// Прочитать файл по идентификатору из списка.
pub fn read(raw_workdir: &str, file_id: &str) -> ReadResult {
    let empty = |code| ReadResult {
        file: None,
        content: String::new(),
        truncated: false,
        code,
    };
    let view = match view(raw_workdir) {
        Ok(view) => view,
        Err(code) => return empty(code),
    };
    let candidate = match find(&view, file_id) {
        Ok(candidate) => candidate,
        Err(code) => return empty(code),
    };
    if candidate.outside {
        return ReadResult {
            file: Some(entry(candidate)),
            content: String::new(),
            truncated: false,
            code: CODE_OUTSIDE_ROOT,
        };
    }
    let base = entry(candidate);
    match owner_instructions::read_text(&candidate.expected, &candidate.dir) {
        ReadOutcome::Text {
            text,
            size,
            mtime,
            truncated,
            digest,
        } => ReadResult {
            file: Some(ProjectFile {
                present: true,
                size,
                mtime_ms: mtime,
                digest,
                ..base
            }),
            content: text,
            truncated,
            code: "",
        },
        ReadOutcome::Symlink => ReadResult {
            content: String::new(),
            truncated: false,
            code: CODE_SYMLINK,
            file: Some(base),
        },
        ReadOutcome::Absent => ReadResult {
            content: String::new(),
            truncated: false,
            code: "",
            file: Some(base),
        },
    }
}

pub struct WriteResult {
    pub file: Option<ProjectFile>,
    pub code: &'static str,
    pub current_digest: String,
}

/// Записать файл по идентификатору из списка.
pub fn write_bytes(
    raw_workdir: &str,
    file_id: &str,
    base_digest: &str,
    content: &[u8],
) -> WriteResult {
    let refused = |code, current_digest| WriteResult {
        file: None,
        code,
        current_digest,
    };
    let view = match view(raw_workdir) {
        Ok(view) => view,
        Err(code) => return refused(code, DIGEST_ABSENT.into()),
    };
    let candidate = match find(&view, file_id) {
        Ok(candidate) => candidate,
        Err(code) => return refused(code, DIGEST_ABSENT.into()),
    };
    let base = entry(candidate);
    if candidate.outside {
        return WriteResult {
            file: Some(base),
            code: CODE_OUTSIDE_ROOT,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    if content.len() > MAX_OWNER_FILE_BYTES {
        return WriteResult {
            file: Some(base),
            code: CODE_TOO_LARGE,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    if std::str::from_utf8(content).is_err() || content.contains(&0) {
        return WriteResult {
            file: Some(base),
            code: CODE_NOT_UTF8,
            current_digest: DIGEST_ABSENT.into(),
        };
    }
    let outcome = owner_instructions::write_at(
        &candidate.expected,
        &candidate.dir,
        true,
        base_digest,
        content,
        candidate.can_create,
    );
    let code = if outcome.ok {
        ""
    } else if outcome.code == CODE_CREATE_NOT_ALLOWED && candidate.can_create {
        CODE_INVALID
    } else {
        outcome.code
    };
    WriteResult {
        file: Some(ProjectFile {
            present: outcome.ok,
            size: outcome.size,
            mtime_ms: outcome.mtime_ms,
            digest: outcome.digest,
            ..base
        }),
        code,
        current_digest: outcome.current_digest,
    }
}

pub fn write(raw_workdir: &str, file_id: &str, base_digest: &str, content: &str) -> WriteResult {
    write_bytes(raw_workdir, file_id, base_digest, content.as_bytes())
}
