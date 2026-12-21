#![forbid(unsafe_code)]

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=src");
    check_limits_boundary();
}

#[derive(Clone, Debug)]
struct Token {
    text: String,
    line: usize,
}

fn tokenize(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    let mut line = 1usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\n' {
            line += 1;
            index += 1;
            continue;
        }
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        if ch == '/' && chars.get(index + 1) == Some(&'/') {
            while index < chars.len() && chars[index] != '\n' {
                index += 1;
            }
            continue;
        }
        if ch == '/' && chars.get(index + 1) == Some(&'*') {
            let mut depth = 1usize;
            index += 2;
            while index < chars.len() && depth > 0 {
                if chars[index] == '\n' {
                    line += 1;
                    index += 1;
                } else if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
                    depth += 1;
                    index += 2;
                } else if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                    depth -= 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            continue;
        }
        // Строковые литералы и их префиксы: r, br, b, c, обычные и raw.
        let raw_prefix = if ch == 'r' {
            Some(1usize)
        } else if ch == 'b' && chars.get(index + 1) == Some(&'r') {
            Some(2usize)
        } else {
            None
        };
        if let Some(prefix) = raw_prefix {
            let mut cursor = index + prefix;
            let mut hashes = 0usize;
            while chars.get(cursor) == Some(&'#') {
                hashes += 1;
                cursor += 1;
            }
            if chars.get(cursor) == Some(&'"') {
                cursor += 1;
                let mut closed = false;
                while cursor < chars.len() {
                    if chars[cursor] == '\n' {
                        line += 1;
                    }
                    if chars[cursor] == '"' {
                        let mut seen = 0usize;
                        while seen < hashes && chars.get(cursor + 1 + seen) == Some(&'#') {
                            seen += 1;
                        }
                        if seen == hashes {
                            cursor += 1 + hashes;
                            closed = true;
                            break;
                        }
                    }
                    cursor += 1;
                }
                index = cursor;
                if closed {
                    continue;
                }
            }
        }
        let string_prefix = if (ch == 'b' || ch == 'c') && chars.get(index + 1) == Some(&'"') {
            Some(1usize)
        } else if ch == '"' {
            Some(0usize)
        } else {
            None
        };
        if let Some(prefix) = string_prefix {
            let mut cursor = index + prefix + 1;
            while cursor < chars.len() {
                match chars[cursor] {
                    '\\' => {
                        cursor += 2;
                    }
                    '"' => {
                        cursor += 1;
                        break;
                    }
                    '\n' => {
                        line += 1;
                        cursor += 1;
                    }
                    _ => cursor += 1,
                }
            }
            index = cursor;
            continue;
        }
        if ch == '\'' {
            // Символьный литерал закрывается в пределах нескольких знаков; иначе это lifetime.
            let mut cursor = index + 1;
            let mut closed = false;
            while cursor < chars.len() && cursor <= index + 4 {
                if chars[cursor] == '\\' {
                    cursor += 2;
                    continue;
                }
                if chars[cursor] == '\'' {
                    closed = true;
                    cursor += 1;
                    break;
                }
                if chars[cursor] == '\n' {
                    break;
                }
                cursor += 1;
            }
            if closed {
                index = cursor;
            } else {
                index += 1;
            }
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let start = index;
            index += 1;
            while index < chars.len() && (chars[index].is_alphanumeric() || chars[index] == '_') {
                index += 1;
            }
            let text: String = chars[start..index].iter().collect();
            tokens.push(Token { text, line });
            continue;
        }
        if ch.is_ascii_digit() {
            index += 1;
            while index < chars.len()
                && (chars[index].is_ascii_alphanumeric() || matches!(chars[index], '_' | '.'))
            {
                index += 1;
            }
            continue;
        }
        if ch == ':' && chars.get(index + 1) == Some(&':') {
            tokens.push(Token {
                text: "::".into(),
                line,
            });
            index += 2;
            continue;
        }
        tokens.push(Token {
            text: ch.to_string(),
            line,
        });
        index += 1;
    }
    tokens
}

fn quota_aliases(tokens: &[Token]) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.text == "as"
            && let Some(next) = tokens.get(index + 1)
            && tokens.get(index.wrapping_sub(1)).is_some_and(|previous| {
                matches!(previous.text.as_str(), "LimitsSnapshot" | "PollLimits")
            })
        {
            aliases.insert(next.text.clone());
        }
        if token.text == "type"
            && let Some(name) = tokens.get(index + 1)
            && tokens.get(index + 2).is_some_and(|eq| eq.text == "=")
            && tokens
                .get(index + 3)
                .is_some_and(|ty| matches!(ty.text.as_str(), "LimitsSnapshot" | "PollLimits"))
        {
            aliases.insert(name.text.clone());
        }
    }
    aliases
}

fn collect_rs_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn check_limits_boundary() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let src = manifest.join("src");
    let mut violations = Vec::new();
    for path in collect_rs_files(&src) {
        let relative = path
            .strip_prefix(&manifest)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(&path).expect("read hub source");
        let tokens = tokenize(&source);
        let boundary = relative.ends_with("src/limits_boundary.rs");
        let session = relative.ends_with("src/session.rs");
        let aliases = quota_aliases(&tokens);
        let is_quota_type =
            |name: &str| matches!(name, "LimitsSnapshot" | "PollLimits") || aliases.contains(name);
        for (index, token) in tokens.iter().enumerate() {
            if !boundary && is_quota_type(&token.text) {
                let next = tokens.get(index + 1).map(|t| t.text.as_str());
                let previous = tokens.get(index.wrapping_sub(1)).map(|t| t.text.as_str());
                let before_previous = tokens.get(index.wrapping_sub(2)).map(|t| t.text.as_str());
                if next == Some("{") {
                    violations.push(format!(
                        "{relative}:{}: forbidden construction of {} outside limits_boundary.rs",
                        token.line, token.text
                    ));
                } else if previous == Some("::") && before_previous == Some("Msg") {
                    violations.push(format!(
                        "{relative}:{}: forbidden construction/use of quota message variant Msg::{} outside limits_boundary.rs",
                        token.line, token.text
                    ));
                } else if previous == Some("::") {
                    violations.push(format!(
                        "{relative}:{}: forbidden associated construction/path {}:: outside limits_boundary.rs",
                        token.line, token.text
                    ));
                }
            }
            if !boundary
                && token.text == "Msg"
                && tokens.get(index + 1).is_some_and(|t| t.text == "::")
                && tokens
                    .get(index + 2)
                    .is_some_and(|t| is_quota_type(&t.text))
            {
                violations.push(format!(
                    "{relative}:{}: forbidden quota ControlDown variant Msg::{} outside limits_boundary.rs",
                    token.line,
                    tokens[index + 2].text
                ));
            }
        }
        // Сырой отправитель ControlDown нельзя выпускать из реестра в другой модуль.
        if !session && !boundary {
            for (index, token) in tokens.iter().enumerate() {
                if token.text == "command_sender" {
                    let mut cursor = index + 1;
                    let mut presence_check = false;
                    if tokens.get(cursor).is_some_and(|t| t.text == "(") {
                        let mut depth = 0usize;
                        while cursor < tokens.len() {
                            if tokens[cursor].text == "(" {
                                depth += 1;
                            } else if tokens[cursor].text == ")" {
                                depth -= 1;
                                if depth == 0 {
                                    cursor += 1;
                                    break;
                                }
                            }
                            cursor += 1;
                        }
                        if tokens.get(cursor).is_some_and(|t| t.text == ".")
                            && tokens
                                .get(cursor + 1)
                                .is_some_and(|t| matches!(t.text.as_str(), "is_none" | "is_some"))
                        {
                            presence_check = true;
                        }
                    }
                    if !presence_check {
                        violations.push(format!(
                            "{relative}:{}: forbidden raw ControlDown dispatch via command_sender outside limits_boundary.rs",
                            token.line
                        ));
                    }
                }
                if token.text == "command_session"
                    && !relative.ends_with("src/secrets.rs")
                    && !relative.ends_with("src/outbox.rs")
                {
                    violations.push(format!(
                        "{relative}:{}: forbidden raw ControlDown dispatch via command_session outside limits_boundary.rs",
                        token.line
                    ));
                }
                if token.text == "legacy_control_channel"
                    || token.text == "legacy_control_channel_for_connection"
                {
                    let mut cursor = index + 1;
                    while cursor < tokens.len()
                        && tokens[cursor].text != ";"
                        && tokens[cursor].text != "}"
                    {
                        if tokens[cursor].text == "."
                            && tokens.get(cursor + 1).is_some_and(|t| {
                                matches!(t.text.as_str(), "send" | "try_send" | "try_reserve")
                            })
                        {
                            violations.push(format!(
                                "{relative}:{}: forbidden raw ControlDown dispatch via legacy control channel outside limits_boundary.rs",
                                token.line
                            ));
                            break;
                        }
                        cursor += 1;
                    }
                }
            }
        }
        // Параметр ControlDown, переданный в сырую отправку, — обход фильтра.
        let mut index = 0usize;
        while index < tokens.len() {
            if tokens[index].text != "fn" {
                index += 1;
                continue;
            }
            let Some(name_token) = tokens.get(index + 1) else {
                break;
            };
            let mut cursor = index + 2;
            while cursor < tokens.len() && tokens[cursor].text != "(" {
                cursor += 1;
            }
            if cursor >= tokens.len() {
                break;
            }
            let params_start = cursor + 1;
            let mut depth = 1usize;
            cursor += 1;
            while cursor < tokens.len() && depth > 0 {
                if tokens[cursor].text == "(" {
                    depth += 1;
                } else if tokens[cursor].text == ")" {
                    depth -= 1;
                }
                cursor += 1;
            }
            let params_end = cursor.saturating_sub(1);
            let mut raw_params = BTreeSet::new();
            let mut param_index = params_start;
            let mut param_start = params_start;
            let mut paren = 0usize;
            while param_index <= params_end {
                let at_end = param_index == params_end;
                let text = tokens
                    .get(param_index)
                    .map(|t| t.text.as_str())
                    .unwrap_or(",");
                if text == "(" || text == "[" || text == "<" {
                    paren += 1;
                } else if text == ")" || text == "]" || text == ">" {
                    paren = paren.saturating_sub(1);
                }
                if at_end || (text == "," && paren == 0) {
                    let segment = &tokens[param_start..param_index];
                    if let Some(colon) = segment.iter().position(|t| t.text == ":")
                        && segment
                            .iter()
                            .skip(colon + 1)
                            .any(|t| t.text == "ControlDown")
                        && let Some(name) = segment.get(colon.wrapping_sub(1))
                    {
                        raw_params.insert(name.text.clone());
                    }
                    param_start = param_index + 1;
                }
                param_index += 1;
            }
            while cursor < tokens.len() && tokens[cursor].text != "{" && tokens[cursor].text != ";"
            {
                cursor += 1;
            }
            if tokens.get(cursor).is_none_or(|t| t.text != "{") {
                index = cursor.max(index + 1);
                continue;
            }
            let body_start = cursor;
            let mut braces = 1usize;
            cursor += 1;
            while cursor < tokens.len() && braces > 0 {
                if tokens[cursor].text == "{" {
                    braces += 1;
                } else if tokens[cursor].text == "}" {
                    braces -= 1;
                }
                cursor += 1;
            }
            let body_end = cursor.saturating_sub(1);
            // Простые псевдонимы параметра внутри тела.
            let mut scan = body_start;
            while scan + 4 < body_end {
                if tokens[scan].text == "let"
                    && tokens[scan + 2].text == "="
                    && raw_params.contains(&tokens[scan + 3].text)
                {
                    raw_params.insert(tokens[scan + 1].text.clone());
                }
                scan += 1;
            }
            if !raw_params.is_empty() {
                let mut scan = body_start;
                while scan < body_end {
                    if tokens[scan].text == "."
                        && tokens.get(scan + 1).is_some_and(|t| {
                            matches!(t.text.as_str(), "send" | "try_send" | "try_reserve")
                        })
                    {
                        let mut arg_cursor = scan + 2;
                        while arg_cursor < body_end && tokens[arg_cursor].text != "(" {
                            arg_cursor += 1;
                        }
                        if arg_cursor < body_end {
                            let mut arg_depth = 1usize;
                            arg_cursor += 1;
                            let args_start = arg_cursor;
                            while arg_cursor < body_end && arg_depth > 0 {
                                if tokens[arg_cursor].text == "(" {
                                    arg_depth += 1;
                                } else if tokens[arg_cursor].text == ")" {
                                    arg_depth -= 1;
                                }
                                arg_cursor += 1;
                            }
                            let args_end = arg_cursor.saturating_sub(1);
                            if tokens[args_start..args_end]
                                .iter()
                                .any(|t| raw_params.contains(&t.text))
                            {
                                violations.push(format!(
                                    "{relative}:{}: forbidden raw ControlDown dispatch bypass of limits_boundary.rs in fn {}",
                                    tokens[scan].line, name_token.text
                                ));
                            }
                        }
                    }
                    scan += 1;
                }
            }
            index = cursor.max(index + 1);
        }
    }
    if !violations.is_empty() {
        for violation in &violations {
            eprintln!("limits boundary violation: {violation}");
        }
        panic!(
            "limits boundary guard rejected {} operation(s)",
            violations.len()
        );
    }
}
