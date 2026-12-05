//! Закрепление CLI выпуска (`cli/cli-manifest.json`) и таблица версий в
//! `docs/configuration.md` — один источник: образ воркера ставит ровно то, что написано
//! в документации, а lock-файлы описывают тот же пакет той же версии.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use canterlot_worker::cli_install::CliManifest;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Строки таблицы между пометками: CLI → (пакет, версия).
fn docs_pins() -> BTreeMap<String, (String, String)> {
    let text = fs::read_to_string(repo().join("docs/configuration.md")).unwrap();
    let start = text
        .find("<!-- cli-pins:start -->")
        .expect("docs/configuration.md has no cli-pins table");
    let end = text
        .find("<!-- cli-pins:end -->")
        .expect("docs/configuration.md has no cli-pins end marker");
    let mut pins = BTreeMap::new();
    for line in text[start..end].lines() {
        let cells: Vec<&str> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|cell| cell.trim().trim_matches('`'))
            .collect();
        if cells.len() != 3 || cells[0] == "CLI" || cells[0].starts_with("---") {
            continue;
        }
        pins.insert(
            cells[0].to_owned(),
            (cells[1].to_owned(), cells[2].to_owned()),
        );
    }
    pins
}

fn manifest() -> CliManifest {
    let bytes = fs::read(repo().join("cli/cli-manifest.json")).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn cli_manifest_matches_docs() {
    let manifest = manifest();
    let from_manifest: BTreeMap<String, (String, String)> = manifest
        .clis
        .iter()
        .map(|cli| (cli.name.clone(), (cli.package.clone(), cli.version.clone())))
        .collect();
    assert_eq!(
        from_manifest.len(),
        manifest.clis.len(),
        "duplicate CLI names"
    );
    assert_eq!(from_manifest, docs_pins());
    // Имена каталогов задаёт `worker.toml` bootstrap: `<prefix>/<name>/current/.bin/<name>`.
    let names: Vec<&str> = from_manifest.keys().map(String::as_str).collect();
    assert_eq!(names, ["claude", "codex", "opencode", "pi"]);

    let docs = fs::read_to_string(repo().join("docs/configuration.md")).unwrap();
    for cli in &manifest.clis {
        assert_eq!(cli.bin, cli.name, "{}: bin must equal the name", cli.name);
        // Закреплённая версия входит в проверенные версии абзаца адаптера.
        let paragraph = match cli.name.as_str() {
            "claude" => "Адаптер Claude Code",
            "codex" => "Адаптер Codex",
            "opencode" => "Адаптер OpenCode",
            "pi" => "Адаптер Pi",
            other => panic!("unexpected CLI {other}"),
        };
        let line = docs
            .lines()
            .find(|line| line.starts_with(paragraph))
            .unwrap_or_else(|| panic!("no paragraph {paragraph:?}"));
        let tested = line
            .split_once("проверен")
            .map(|(_, rest)| rest.split_once(';').map_or(rest, |(head, _)| head))
            .unwrap_or_else(|| panic!("{paragraph}: no tested versions"));
        assert!(
            tested.contains(&cli.version),
            "{}: pin {} is not among the tested versions",
            cli.name,
            cli.version
        );
    }
}

#[test]
fn cli_locks_pin_the_manifest_versions() {
    let manifest = manifest();
    for cli in &manifest.clis {
        let path = repo().join("cli").join(&cli.lock);
        let lock: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap())
            .unwrap_or_else(|error| {
                panic!("{}: {error}", path.display());
            });
        assert_eq!(lock["lockfileVersion"], 3, "{}", cli.name);
        // `cli ensure` пишет рядом с lock такой package.json; npm ci требует совпадения.
        let root = &lock["packages"][""];
        assert_eq!(
            root["dependencies"],
            serde_json::json!({ &cli.package: &cli.version }),
            "{}: lock root dependencies",
            cli.name
        );
        let installed = &lock["packages"][format!("node_modules/{}", cli.package)];
        assert_eq!(installed["version"], cli.version.as_str(), "{}", cli.name);
        assert!(
            installed["integrity"]
                .as_str()
                .is_some_and(|value| value.starts_with("sha512-")),
            "{}: no integrity",
            cli.name
        );
    }
}
