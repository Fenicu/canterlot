//! Инструкция подсказки следующего сообщения для модели: один общий текст
//! (`inline_next_guidance.txt`) для Pi, Codex и OpenCode. Подключается только к обычному
//! разговору владельца и только с действующей ревизией согласия из запуска; делегат,
//! осиротевший потомок и боковой чат её не получают. Текст не пишется в пользовательские
//! инструкции и пресеты: каждый адаптер добавляет его сам на своей границе композиции
//! инструкций, после подсказки DIL, и не трогает прежние байты, когда ревизии нет.

use crate::adapter::StartSpec;
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

/// Текст инструкции целиком, включая delimiters; единственный источник правды.
pub(crate) const INLINE_NEXT_GUIDANCE: &str = include_str!("inline_next_guidance.txt");

#[cfg(test)]
const OPEN: &str = "<<<CANTERLOT-INLINE-NEXT>>>";
#[cfg(test)]
const CLOSE: &str = "<<<END-CANTERLOT-INLINE-NEXT>>>";

/// Обычный разговор владельца с разрешённой подсказкой: не делегат и не боковой чат.
/// Нативная ветка — обычный разговор и получает инструкцию.
pub(crate) fn eligible(spec: &StartSpec) -> bool {
    spec.inline_suggestion_revision > 0
        && !spec.isolate_mcp
        && !spec.fork.as_ref().is_some_and(|fork| fork.side_mcp)
}

/// Ревизия, которую этот запуск вправе установить; ноль — инструкции нет.
pub(crate) fn revision(spec: &StartSpec) -> u64 {
    if eligible(spec) {
        spec.inline_suggestion_revision
    } else {
        0
    }
}

/// Инструкция для текста одной композиции: пустая строка, когда ревизии нет.
///
/// Наличие маркеров в пользовательском пресете или контексте ничего не доказывает:
/// владелец может написать их сам, поэтому инструкция не пропускается по тексту.
/// Однократность обеспечивает вызывающий: каждая композиция собирается заново.
pub(crate) fn framed_for(_text: &str, revision: u64) -> &'static str {
    if revision > 0 {
        INLINE_NEXT_GUIDANCE.trim_end_matches('\n')
    } else {
        ""
    }
}

/// Дописать инструкцию к уже собранному тексту, сохранив его дословно первым.
pub(crate) fn append_to(text: &str, revision: u64) -> String {
    let framed = framed_for(text, revision);
    if framed.is_empty() {
        text.to_owned()
    } else if text.is_empty() {
        framed.to_owned()
    } else if text.ends_with('\n') {
        format!("{text}\n{framed}")
    } else {
        format!("{text}\n\n{framed}")
    }
}

/// Как [`append_to`], но инструкция добавляется только целиком внутри предела в байтах:
/// собранный текст не урезается и не выходит за предел из-за неё. `false` — не влезла,
/// и такая ревизия не подтверждается.
pub(crate) fn append_to_within(text: &str, revision: u64, limit: usize) -> (String, bool) {
    let framed = framed_for(text, revision);
    if framed.is_empty() {
        return (text.to_owned(), false);
    }
    let separator = if text.is_empty() {
        0
    } else if text.ends_with('\n') {
        1
    } else {
        2
    };
    if text.len() + separator + framed.len() <= limit {
        (append_to(text, revision), true)
    } else {
        (text.to_owned(), false)
    }
}

/// Файл инструкции для OpenCode (`instructions` в слое конфигурации):
/// `<exec_dir>/inline-next-guidance.md`, целиком из актива. Временный файл создаётся
/// заново (`create_new`, 0600 с рождения, непредсказуемое имя) и ставится на место одним
/// `rename`: готовый файл никогда не пишется по чужой ссылке.
pub(crate) fn write_hint_file(exec_dir: &Path) -> io::Result<PathBuf> {
    use std::io::Write as _;
    std::fs::create_dir_all(exec_dir)?;
    let path = hint_path(exec_dir);
    let temporary = exec_dir.join(format!(
        ".inline-next-guidance.md.{}.tmp",
        uuid::Uuid::now_v7().simple()
    ));
    let written = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(INLINE_NEXT_GUIDANCE.as_bytes())?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(path)
}

/// Путь файла инструкции в каталоге исполнения (тот же, что пишет [`write_hint_file`]).
pub(crate) fn hint_path(exec_dir: &Path) -> PathBuf {
    exec_dir.join("inline-next-guidance.md")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{ForkSpec, InstructionMode, InstructionSpec};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn spec(revision: u64, isolate_mcp: bool, fork: Option<ForkSpec>) -> StartSpec {
        StartSpec {
            execution_id: Uuid::now_v7(),
            generation: 1,
            workdir: PathBuf::from("/srv/repo"),
            native_conversation_id: None,
            profile: "pi".into(),
            model: String::new(),
            effort: String::new(),
            permission_mode: String::new(),
            instructions: InstructionSpec {
                mode: InstructionMode::Clean,
                text: String::new(),
                preset_id: None,
                revision: 0,
                title: String::new(),
            },
            isolate_mcp,
            prompt_suggestions: false,
            disable_claude_auto_memory: false,
            inline_suggestion_revision: revision,
            fork,
        }
    }

    fn fork(side_mcp: bool) -> ForkSpec {
        ForkSpec {
            parent_native_id: "parent".into(),
            side_mcp,
            cut: Some("turn-1".into()),
        }
    }

    #[test]
    fn only_a_main_owner_turn_with_a_revision_is_eligible() {
        assert_eq!(revision(&spec(0, false, None)), 0);
        assert_eq!(revision(&spec(3, false, None)), 3);
        assert_eq!(revision(&spec(3, false, Some(fork(false)))), 3);
        assert_eq!(revision(&spec(3, true, None)), 0);
        assert_eq!(revision(&spec(3, true, Some(fork(false)))), 0);
        assert_eq!(revision(&spec(3, false, Some(fork(true)))), 0);
    }

    #[test]
    fn appends_once_after_the_existing_text() {
        let once = append_to("PRESET\n\nDIL", 4);
        assert!(once.starts_with("PRESET\n\nDIL\n\n"), "{once}");
        assert_eq!(once.matches(OPEN).count(), 1, "{once}");
        assert_eq!(once.matches(CLOSE).count(), 1, "{once}");
        assert!(once.ends_with(CLOSE), "{once}");
        // Маркеры в пользовательском тексте не отменяют инструкцию.
        let with_marker = append_to(&format!("PRESET {OPEN} {CLOSE}"), 4);
        assert!(
            with_marker.contains(INLINE_NEXT_GUIDANCE.trim_end_matches('\n')),
            "{with_marker}"
        );
        assert_eq!(append_to("PRESET", 0), "PRESET");
        assert_eq!(append_to("", 0), "");
    }

    #[test]
    fn skips_the_hint_whole_rather_than_exceeding_or_truncating() {
        let framed = INLINE_NEXT_GUIDANCE.trim_end_matches('\n');
        let base = "x".repeat(64);
        let (fits, included) = append_to_within(&base, 2, 64 + 2 + framed.len());
        assert!(included);
        assert_eq!(fits.matches(OPEN).count(), 1, "{fits}");
        assert!(fits.starts_with(&base), "{fits}");
        let (short, included) = append_to_within(&base, 2, 64 + 2 + framed.len() - 1);
        assert!(!included);
        assert_eq!(short, base);
        assert_eq!(append_to_within(&base, 0, 0), (base.clone(), false));
    }

    #[test]
    fn the_asset_is_delimited_and_compact() {
        let asset = INLINE_NEXT_GUIDANCE.trim_end_matches('\n');
        assert!(asset.starts_with(OPEN), "{asset}");
        assert!(asset.ends_with(CLOSE), "{asset}");
        assert!(asset.len() <= 1024, "hint is {} bytes", asset.len());
        assert!(asset.contains("⟦next: "), "{asset}");
        assert!(!asset.contains("<<<CANTERLOT-DIL-GUIDANCE>>>"), "{asset}");
    }

    #[test]
    fn hint_file_is_private_and_carries_the_asset() {
        use std::os::unix::fs::PermissionsExt as _;
        let td = tempfile::TempDir::new().unwrap();
        let path = write_hint_file(td.path()).unwrap();
        assert_eq!(path, hint_path(td.path()));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            INLINE_NEXT_GUIDANCE
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
