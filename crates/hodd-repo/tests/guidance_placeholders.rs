//! Checks literal templates and literal keys on direct error-builder chains in
//! crate source, crate tests, and Rust tools. Helper calls, computed arguments
//! and attachments on separate expressions require inspection at the call site.

use std::{fs, path::Path};

#[test]
fn guidance_placeholders_have_context() {
    let mut failures = Vec::new();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let crates = workspace.join("crates");
    for entry in fs::read_dir(crates).unwrap() {
        let crate_root = entry.unwrap().path();
        for source_dir in ["src", "tests"] {
            let dir = crate_root.join(source_dir);
            if dir.is_dir() {
                check_sources(&dir, &mut failures);
            }
        }
    }
    let tools = workspace.join("tools");
    if tools.is_dir() {
        check_sources(&tools, &mut failures);
    }
    failures.sort();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn check_sources(dir: &Path, failures: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check_sources(&path, failures);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            check_templates(&source, &path, failures);
        }
    }
}

fn check_templates(source: &str, path: &Path, failures: &mut Vec<String>) {
    let tokens = tokenize(source);
    for index in 0..tokens.len() {
        let (open, template_arg) = match &tokens[index..] {
            ["RusticError", ":", ":", "new" | "with_source", "(", ..] => (index + 4, 1),
            [
                ".",
                "prepend_guidance_line" | "append_guidance_line",
                "(",
                ..,
            ] => (index + 2, 0),
            _ => continue,
        };
        let (arguments, mut tail) = call(&tokens[open..]);
        let Some(template) = literal_argument(&arguments, template_arg) else {
            continue;
        };
        let placeholders = template.match_indices('{').filter_map(|(start, _)| {
            let (key, _) = template[start + 1..].split_once('}')?;
            (!key.is_empty() && key.bytes().all(is_key_byte)).then_some(key)
        });

        let mut keys = Vec::new();
        while let [".", method, "(", ..] = tail {
            // Only follow methods that keep building the same error.
            if !matches!(
                *method,
                "attach_context"
                    | "attach_error_code"
                    | "attach_source"
                    | "ask_report"
                    | "overwrite_kind"
                    | "append_guidance_line"
                    | "prepend_guidance_line"
            ) {
                break;
            }
            let (arguments, rest) = call(&tail[2..]);
            if *method == "attach_context"
                && let Some(key) = literal_argument(&arguments, 0)
            {
                keys.push(key);
            }
            tail = rest;
        }

        for key in placeholders.filter(|key| !keys.contains(key)) {
            // The display regression deliberately exercises an unmatched placeholder.
            if path.ends_with("hodd-repo/src/error.rs")
                && template == "{path} {path} {reason} {unknown}"
                && key == "unknown"
            {
                continue;
            }
            failures.push(format!(
                "{}: missing guidance context for {{{key}}} in {template:?}",
                path.display()
            ));
        }
    }
}

fn is_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn literal_argument<'a>(arguments: &[&[&'a str]], index: usize) -> Option<&'a str> {
    let [token] = *arguments.get(index)? else {
        return None;
    };
    if let Some(cooked) = token.strip_prefix('"') {
        return cooked.strip_suffix('"');
    }
    let (prefix, rest) = token.split_once('"')?;
    let hashes = prefix.strip_prefix('r')?;
    rest.strip_suffix(hashes)?.strip_suffix('"')
}

// Split the arguments at top-level commas and return the remaining builder chain.
fn call<'a, 'src>(tokens: &'a [&'src str]) -> (Vec<&'a [&'src str]>, &'a [&'src str]) {
    let mut arguments = Vec::new();
    let mut start = 1;
    let mut depth = 0;
    for (index, &token) in tokens.iter().enumerate().skip(1) {
        match token {
            ")" if depth == 0 => {
                arguments.push(&tokens[start..index]);
                return (arguments, &tokens[index + 1..]);
            }
            "," if depth == 0 => {
                arguments.push(&tokens[start..index]);
                start = index + 1;
            }
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            _ => {}
        }
    }
    (Vec::new(), &[])
}

// Keep identifiers and punctuation separate. Treat quoted text as one token so
// punctuation in a template or argument cannot affect the call boundaries.
fn tokenize(mut source: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    while let Some(first) = source.chars().next() {
        let len = if first.is_whitespace() {
            source = source.trim_start();
            continue;
        } else if source.starts_with("//") {
            source = source.find('\n').map_or("", |end| &source[end..]);
            continue;
        } else if let Some(comment) = source.strip_prefix("/*") {
            source = after_block_comment(comment);
            continue;
        } else if let Some(len) = quoted_len(source) {
            len
        } else if first.is_ascii_alphanumeric() || first == '_' {
            source.bytes().take_while(|&byte| is_key_byte(byte)).count()
        } else {
            first.len_utf8()
        };
        tokens.push(&source[..len]);
        source = &source[len..];
    }
    tokens
}

fn after_block_comment(mut text: &str) -> &str {
    let mut depth = 1;
    while let Some(start) = text.find(['/', '*']) {
        let tail = &text[start..];
        if let Some(rest) = tail.strip_prefix("/*") {
            depth += 1;
            text = rest;
        } else if let Some(rest) = tail.strip_prefix("*/") {
            depth -= 1;
            if depth == 0 {
                return rest;
            }
            text = rest;
        } else {
            text = &tail[1..];
        }
    }
    ""
}

fn quoted_len(source: &str) -> Option<usize> {
    let (prefix_len, raw) = source
        .strip_prefix("br")
        .map(|raw| (2, raw))
        .or_else(|| source.strip_prefix('r').map(|raw| (1, raw)))
        .unwrap_or((0, ""));
    if prefix_len != 0 {
        let hashes = raw.bytes().take_while(|&byte| byte == b'#').count();
        let body = raw[hashes..].strip_prefix('"')?;
        let end = body
            .match_indices('"')
            .find(|(index, _)| body[index + 1..].starts_with(&raw[..hashes]))?
            .0;
        return Some(prefix_len + hashes + 1 + end + 1 + hashes);
    }
    let mut chars = source.char_indices();
    match chars.next()?.1 {
        '"' => {
            while let Some((index, ch)) = chars.next() {
                match ch {
                    '\\' => {
                        let _ = chars.next();
                    }
                    '"' => return Some(index + 1),
                    _ => {}
                }
            }
            None
        }
        '\'' => {
            let (_, ch) = chars.next()?;
            if ch == '\\' {
                let (_, escape) = chars.next()?;
                match escape {
                    'x' => {
                        let _ = chars.nth(1)?;
                    }
                    'u' => {
                        let _ = chars.find(|&(_, ch)| ch == '}')?;
                    }
                    _ => {}
                }
            }
            // A lifetime starts with the same apostrophe but has no closing quote.
            let (end, ch) = chars.next()?;
            (ch == '\'').then_some(end + 1)
        }
        _ => None,
    }
}

#[test]
fn unrelated_context_does_not_satisfy_a_placeholder() {
    let mut failures = Vec::new();
    check_templates(
        r#"
            RusticError::new(ErrorKind::Other, "{correct} {typo}")
                .attach_context("correct", format!("({typo})"));
            err.append_guidance_line("{tail}").attach_context("tail", ")");
            err.attach_context("typo", "belongs to another expression");
        "#,
        Path::new("example.rs"),
        &mut failures,
    );
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("missing guidance context for {typo}"));
}

#[test]
fn raw_byte_strings_are_single_tokens() {
    let literal = r##"br#"\" .attach_context("ghost", "value")"#"##;
    let source = format!("{literal}.len()");
    assert_eq!(tokenize(&source), vec![literal, ".", "len", "(", ")"]);
}
