//! Подсказка DIL для модели: один общий текст (`dil_guidance.txt`) для всех
//! четырёх адаптеров. Подключается только к обычным разговорам владельца с
//! рендерером DIL: делегированные сессии (`isolate_mcp`, включая осиротевших
//! потомков) и боковые чаты (`fork.side_mcp` — даже без флага изоляции)
//! подсказку не получают; нативные ветки — обычные разговоры и получают.
//! Текст не пишется в пользовательские инструкции и пресеты: каждый адаптер
//! добавляет его сам на своей границе композиции инструкций.

use crate::adapter::StartSpec;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

/// Текст подсказки целиком, включая delimiters; единственный источник правды.
pub(crate) const DIL_GUIDANCE: &str = include_str!("dil_guidance.txt");

const OPEN: &str = "<<<CANTERLOT-DIL-GUIDANCE>>>";
const CLOSE: &str = "<<<END-CANTERLOT-DIL-GUIDANCE>>>";

/// Обычный разговор владельца: не делегат и не боковой чат. Нативная ветка
/// (`fork` с точкой разреза, без `side_mcp`) — обычный разговор.
pub(crate) fn eligible(spec: &StartSpec) -> bool {
    !spec.isolate_mcp && !spec.fork.as_ref().is_some_and(|fork| fork.side_mcp)
}

/// Подсказка для текста инструкций одной композиции: пустая строка, когда
/// подсказка не положена или текст её уже содержит (ровно один раз на старт,
/// перезапуск, возобновление и ветку).
pub(crate) fn framed_for(text: &str, eligible: bool) -> &'static str {
    if eligible && !text.contains(OPEN) && !text.contains(CLOSE) {
        DIL_GUIDANCE.trim_end_matches('\n')
    } else {
        ""
    }
}

/// Дописать подсказку к уже собранному тексту, сохранив его дословно первым.
pub(crate) fn append_to(text: &str, eligible: bool) -> String {
    let framed = framed_for(text, eligible);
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

/// Файл подсказки для OpenCode (`instructions` в слое конфигурации):
/// `<exec_dir>/dil-guidance.md`, 0600, целиком из актива.
pub(crate) fn write_hint_file(exec_dir: &Path) -> io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(exec_dir)?;
    let path = exec_dir.join("dil-guidance.md");
    let temporary = exec_dir.join(format!(".dil-guidance.md.tmp-{}", std::process::id()));
    std::fs::write(&temporary, DIL_GUIDANCE.as_bytes())?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&temporary, &path)?;
    Ok(path)
}

/// Путь файла подсказки в каталоге исполнения (тот же, что пишет [`write_hint_file`]).
pub(crate) fn hint_path(exec_dir: &Path) -> std::path::PathBuf {
    exec_dir.join("dil-guidance.md")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{ForkSpec, InstructionMode, InstructionSpec};
    use std::path::PathBuf;
    use uuid::Uuid;

    fn spec(isolate_mcp: bool, fork: Option<ForkSpec>) -> StartSpec {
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
            fork,
        }
    }

    fn fork(side_mcp: bool, cut: Option<&str>) -> ForkSpec {
        ForkSpec {
            parent_native_id: "parent".into(),
            side_mcp,
            cut: cut.map(str::to_owned),
        }
    }

    #[test]
    fn only_main_owner_conversations_are_eligible() {
        assert!(eligible(&spec(false, None)), "main conversation");
        assert!(
            eligible(&spec(false, Some(fork(false, Some("turn-1"))))),
            "native branch is a main conversation"
        );
        assert!(
            !eligible(&spec(true, None)),
            "an isolated delegate never gets the hint"
        );
        assert!(
            !eligible(&spec(true, Some(fork(false, Some("turn-1"))))),
            "an isolated branch is still a delegate"
        );
        assert!(
            !eligible(&spec(false, Some(fork(true, None)))),
            "a side chat is excluded even without the isolation flag"
        );
        assert!(
            !eligible(&spec(true, Some(fork(true, None)))),
            "a side chat with isolation"
        );
    }

    #[test]
    fn appends_once_and_keeps_the_base_text_verbatim_first() {
        let once = append_to("PRESET", true);
        assert!(once.starts_with("PRESET\n"), "{once}");
        assert_eq!(once.matches(OPEN).count(), 1, "{once}");
        assert_eq!(once.matches(CLOSE).count(), 1, "{once}");

        let twice = append_to(&once, true);
        assert_eq!(twice, once, "a second composition adds nothing");

        assert_eq!(append_to("PRESET", false), "PRESET");
        assert_eq!(append_to("", false), "");
        let clean = append_to("", true);
        assert_eq!(clean.matches(OPEN).count(), 1, "{clean}");
        assert!(clean.starts_with(OPEN), "{clean}");
        assert!(clean.ends_with(CLOSE), "{clean}");
    }

    #[test]
    fn the_asset_is_delimited_and_compact() {
        let asset = DIL_GUIDANCE.trim_end_matches('\n');
        assert!(asset.starts_with(OPEN), "{asset}");
        assert!(asset.ends_with(CLOSE), "{asset}");
        assert!(asset.len() <= 2048, "hint is {} bytes", asset.len());
    }

    #[test]
    fn hint_file_is_private_and_carries_the_asset() {
        let td = tempfile::TempDir::new().unwrap();
        let path = write_hint_file(td.path()).unwrap();
        assert_eq!(path, hint_path(td.path()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DIL_GUIDANCE);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
