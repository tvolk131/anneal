//! Best-effort structured diagnostic extraction for common offline tool failures.
//!
//! `pipeline.rs` retains its dedicated `rust_diagnostics` parser for `rustc` compiler
//! output. This module handles other common native failures emitted by built-in rules:
//! TypeScript (`tsc`), Python tracebacks / `unittest` / syntax errors, Node `--test`
//! (spec and TAP) and standalone JS errors, and Rust panics / `libtest` failures.

use std::collections::HashSet;

mod sandbox;
pub(crate) use sandbox::{sandbox_findings, to_json as sandbox_finding_json};

const MAX_DIAGNOSTICS: usize = 32;
const MAX_CODE_LEN: usize = 64;
const MAX_MESSAGE_LEN: usize = 512;
const MAX_FILE_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Location {
    file: String,
    line: u32,
    column: Option<u32>,
    workspace_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Diagnostic {
    code: String,
    message: String,
    location: Option<Location>,
}

impl Diagnostic {
    fn into_json(self) -> serde_json::Value {
        let location = match self.location {
            Some(loc) => {
                let mut map = serde_json::Map::new();
                map.insert("file".into(), serde_json::Value::String(loc.file));
                map.insert("line".into(), serde_json::Value::from(loc.line));
                if let Some(col) = loc.column {
                    map.insert("column".into(), serde_json::Value::from(col));
                }
                if let Some(workspace_file) = loc.workspace_file {
                    map.insert(
                        "workspace_file".into(),
                        serde_json::Value::String(workspace_file),
                    );
                }
                serde_json::Value::Object(map)
            }
            None => serde_json::Value::Null,
        };
        serde_json::json!({
            "code": self.code,
            "message": self.message,
            "location": location,
        })
    }
}

struct Collector<'a> {
    package: &'a str,
    seen: HashSet<Diagnostic>,
    items: Vec<Diagnostic>,
}

impl<'a> Collector<'a> {
    fn new(package: &'a str) -> Self {
        Self {
            package,
            seen: HashSet::new(),
            items: Vec::new(),
        }
    }

    fn is_full(&self) -> bool {
        self.items.len() >= MAX_DIAGNOSTICS
    }

    fn make_location(&self, file: &str, line: u32, column: Option<u32>) -> Option<Location> {
        let trimmed = file.trim();
        if trimmed.is_empty() || line == 0 || is_pseudo_file(trimmed) {
            return None;
        }
        let column = column.filter(|&c| c > 0);
        let workspace_file = join_workspace_file(trimmed, self.package);
        Some(Location {
            file: truncate(trimmed, MAX_FILE_LEN),
            line,
            column,
            workspace_file,
        })
    }

    fn push(&mut self, code: &str, message: &str, location: Option<Location>) {
        if self.is_full() {
            return;
        }
        let code = truncate(code, MAX_CODE_LEN);
        let message = truncate(message, MAX_MESSAGE_LEN);
        if code.is_empty() || message.is_empty() {
            return;
        }
        let diag = Diagnostic {
            code,
            message,
            location,
        };
        if self.seen.insert(diag.clone()) {
            self.items.push(diag);
        }
    }

    fn into_json(self) -> Vec<serde_json::Value> {
        self.items.into_iter().map(Diagnostic::into_json).collect()
    }
}

/// Extract bounded, deduplicated structured diagnostics from tool or test output.
///
/// Each entry has string `code`, string `message`, and `location` (`null` or an object
/// with `file`, `line`, optional `column`, and optional `workspace_file` when `file` is
/// a safe relative path joined to `package`).
pub fn parse(text: &str, package: &str) -> Vec<serde_json::Value> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let cleaned = strip_ansi(text);
    let lines: Vec<&str> = cleaned.lines().collect();
    let mut consumed_js = vec![false; lines.len()];
    let mut out = Collector::new(package);

    parse_tsc(&lines, &mut out);
    parse_rust(&lines, &mut out);
    parse_python(&lines, &mut out);
    parse_node_spec(&lines, &mut consumed_js, &mut out);
    parse_tap(&lines, &mut consumed_js, &mut out);
    parse_js_errors(&lines, &consumed_js, &mut out);

    out.into_json()
}

/// Strip ANSI CSI (`\x1b[...m`) and OSC (`\x1b]...BEL|ST`) escape sequences.
fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn truncate(s: &str, max_bytes: usize) -> String {
    let s = s.trim();
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let suffix = "...";
    let limit = max_bytes.saturating_sub(suffix.len());
    let mut end = limit.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&s[..end]);
    out.push_str(suffix);
    out
}

fn is_pseudo_file(file: &str) -> bool {
    file.starts_with('<') && file.ends_with('>')
}

pub(crate) fn clean_relative_path(path: &str) -> Option<String> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || path.contains('\\')
        || path.contains(':')
        || path.chars().any(char::is_control)
        || is_pseudo_file(path)
    {
        return None;
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn clean_package(package: &str) -> Option<String> {
    let trimmed = package.trim();
    let trimmed = trimmed.strip_prefix("//").unwrap_or(trimmed);
    let trimmed = trimmed.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Some(String::new());
    }
    clean_relative_path(trimmed)
}

fn join_workspace_file(file: &str, package: &str) -> Option<String> {
    let rel = clean_relative_path(file)?;
    let pkg = clean_package(package)?;
    let joined = if pkg.is_empty() {
        rel
    } else {
        format!("{pkg}/{rel}")
    };
    Some(truncate(&joined, MAX_FILE_LEN))
}

fn parse_file_line_col(s: &str) -> Option<(String, u32, u32)> {
    let mut parts = s.trim().rsplitn(3, ':');
    let col = parts.next()?.parse::<u32>().ok()?;
    let line = parts.next()?.parse::<u32>().ok()?;
    let file = parts.next()?.trim();
    if file.is_empty() || line == 0 || col == 0 {
        return None;
    }
    Some((file.to_owned(), line, col))
}

fn parse_file_line(s: &str) -> Option<(String, u32)> {
    let (file, line_str) = s.trim().rsplit_once(':')?;
    let line = line_str.parse::<u32>().ok()?;
    let file = file.trim();
    if file.is_empty() || line == 0 {
        return None;
    }
    Some((file.to_owned(), line))
}

fn parse_ts_code_and_message(rest: &str) -> Option<(String, &str)> {
    let (digits, msg) = rest.split_once(": ")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((format!("TS{digits}"), msg.trim()))
}

/// TypeScript `tsc` diagnostics:
/// - `src/app.ts(12,5): error TS2322: ...`
/// - `src/app.ts:12:5 - error TS2322: ...`
/// - `error TS18003: ...`
fn parse_tsc(lines: &[&str], out: &mut Collector<'_>) {
    for &line in lines {
        if out.is_full() {
            return;
        }
        if let Some((code, msg, loc)) = parse_tsc_line(line.trim(), out) {
            out.push(&code, msg, loc);
        }
    }
}

fn parse_tsc_line<'a>(
    trimmed: &'a str,
    out: &Collector<'_>,
) -> Option<(String, &'a str, Option<Location>)> {
    // npm and pnpm echo script bodies. A quoted example diagnostic in a
    // command is not a file location, even if it contains valid coordinates.
    if trimmed.starts_with("> ") || trimmed.starts_with("$ ") {
        return None;
    }
    if let Some((left, right)) = trimmed.split_once("): error TS") {
        let (file, coords) = left.rsplit_once('(')?;
        let (l_str, c_str) = coords.split_once(',')?;
        let (code, msg) = parse_ts_code_and_message(right)?;
        let loc = out.make_location(file, l_str.parse().ok()?, Some(c_str.parse().ok()?))?;
        return Some((code, msg, Some(loc)));
    }
    if let Some((left, right)) = trimmed.split_once(" - error TS") {
        let (file, line_num, col_num) = parse_file_line_col(left)?;
        let (code, msg) = parse_ts_code_and_message(right)?;
        let loc = out.make_location(&file, line_num, Some(col_num))?;
        return Some((code, msg, Some(loc)));
    }
    let right = trimmed.strip_prefix("error TS")?;
    let (code, msg) = parse_ts_code_and_message(right)?;
    Some((code, msg, None))
}

/// Rust panics (modern `panicked at file:line:col:` and legacy `panicked at 'msg', file:line:col`)
/// and `libtest` failures (`---- <name> stdout ----` and `test <name> ... FAILED`).
fn parse_rust(lines: &[&str], out: &mut Collector<'_>) {
    let mut failed_cases: Vec<&str> = Vec::new();
    let mut covered_cases: HashSet<&str> = HashSet::new();
    let mut i = 0;

    while i < lines.len() && !out.is_full() {
        let trimmed = lines[i].trim();
        if let Some(case) = trimmed
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            let mut end = i + 1;
            while end < lines.len() {
                let l = lines[end].trim();
                if l.starts_with("---- ")
                    || l.starts_with("failures:")
                    || l.starts_with("test result:")
                    || l.starts_with("ANNEAL_TEST_EXIT=")
                {
                    break;
                }
                end += 1;
            }

            let mut found_panic = false;
            let mut j = i + 1;
            while j < end && !out.is_full() {
                if let Some(next_j) = parse_rust_panic_at(lines, j, end, out) {
                    found_panic = true;
                    j = next_j;
                } else {
                    j += 1;
                }
            }
            if found_panic {
                covered_cases.insert(case);
            } else if let Some(detail) = first_libtest_detail(&lines[i + 1..end]) {
                out.push("libtest_failure", &format!("{case}: {detail}"), None);
                covered_cases.insert(case);
            }
            i = end;
            continue;
        }

        if let Some(name) = parse_libtest_failed_case(trimmed) {
            failed_cases.push(name);
            i += 1;
            continue;
        }

        if let Some(next_i) = parse_rust_panic_at(lines, i, lines.len(), out) {
            i = next_i;
            continue;
        }

        i += 1;
    }

    for case in failed_cases {
        if out.is_full() {
            break;
        }
        if !covered_cases.contains(case) {
            out.push("libtest_failure", &format!("test {case} failed"), None);
        }
    }
}

fn parse_libtest_failed_case(trimmed: &str) -> Option<&str> {
    if trimmed.starts_with("test result:") {
        return None;
    }
    let body = trimmed.strip_prefix("test ")?;
    let (name, result) = body.rsplit_once(" ... ")?;
    if result != "FAILED" || name.is_empty() {
        return None;
    }
    Some(name.strip_suffix(" - should panic").unwrap_or(name))
}

fn first_libtest_detail(block: &[&str]) -> Option<String> {
    let mut first_non_empty = None;
    for &line in block {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("note: run with `RUST_BACKTRACE") {
            continue;
        }
        if trimmed.starts_with("Error:") || trimmed.starts_with("note: test did not panic") {
            return Some(trimmed.to_owned());
        }
        if first_non_empty.is_none() {
            first_non_empty = Some(trimmed.to_owned());
        }
    }
    first_non_empty
}

fn is_rust_panic_stop(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with("note:")
        || trimmed.starts_with("stack backtrace:")
        || trimmed.starts_with("---- ")
        || trimmed.starts_with("failures:")
        || trimmed.starts_with("test result:")
        || trimmed.starts_with("thread '")
        || trimmed.starts_with("ANNEAL_TEST_EXIT=")
}

fn parse_rust_panic_at(
    lines: &[&str],
    start: usize,
    end: usize,
    out: &mut Collector<'_>,
) -> Option<usize> {
    let trimmed = lines[start].trim();
    let after_thread = trimmed.strip_prefix("thread '")?;
    let (thread_name, rest) = after_thread.split_once('\'')?;
    let rest = if let Some(after_paren) = rest.strip_prefix(" (") {
        let (tid, rem) = after_paren.split_once(')')?;
        if tid.is_empty() || !tid.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        rem
    } else {
        rest
    };
    let after_at = rest.strip_prefix(" panicked at ")?;

    // Legacy Rust (< 1.73): `panicked at '<msg>', file:line:col`
    if let Some(msg_start) = after_at.strip_prefix('\'') {
        let mut parts = Vec::new();
        let limit = end.min(start + 6);
        for (offset, &raw) in lines[start..limit].iter().enumerate() {
            let chunk = if offset == 0 { msg_start } else { raw.trim() };
            if let Some((msg_tail, loc_str)) = chunk.rsplit_once("', ") {
                if let Some((file, line_num, col_num)) = parse_file_line_col(loc_str) {
                    if !msg_tail.trim().is_empty() {
                        parts.push(msg_tail.trim());
                    }
                    let msg = if parts.is_empty() {
                        format!("thread '{thread_name}' panicked")
                    } else {
                        parts.join("; ")
                    };
                    let loc = out.make_location(&file, line_num, Some(col_num));
                    out.push("rust_panic", &msg, loc);
                    return Some(start + offset + 1);
                }
            }
            if !chunk.is_empty() {
                parts.push(chunk);
            }
        }
        return None;
    }

    // Modern Rust (1.73+): `panicked at file:line:col:` followed by message line(s).
    let loc_str = after_at.strip_suffix(':')?;
    let (file, line_num, col_num) = parse_file_line_col(loc_str)?;
    let mut msg_parts: Vec<&str> = Vec::new();
    let mut idx = start + 1;
    while idx < end {
        let next = lines[idx].trim();
        if is_rust_panic_stop(next) {
            break;
        }
        if msg_parts.is_empty() || next.starts_with("left:") || next.starts_with("right:") {
            msg_parts.push(next);
            idx += 1;
            if msg_parts.len() >= 3 {
                break;
            }
        } else {
            break;
        }
    }
    let msg = if msg_parts.is_empty() {
        format!("thread '{thread_name}' panicked")
    } else {
        msg_parts.join("; ")
    };
    let loc = out.make_location(&file, line_num, Some(col_num));
    out.push("rust_panic", &msg, loc);
    Some(idx)
}

/// Python tracebacks, `unittest` failures/errors, and `SyntaxError`/`IndentationError`.
fn parse_python(lines: &[&str], out: &mut Collector<'_>) {
    let mut frames: Vec<(String, u32)> = Vec::new();

    for &line in lines {
        if out.is_full() {
            return;
        }
        if let Some((prefix, message)) = line.split_once(": error: ") {
            let location = parse_file_line_col(prefix)
                .map(|(file, line, col)| (file, line, Some(col)))
                .or_else(|| parse_file_line(prefix).map(|(file, line)| (file, line, None)));
            if let Some((file, line, col)) = location {
                if file.ends_with(".py") || file.ends_with(".pyi") {
                    out.push(
                        "python_type_error",
                        message,
                        out.make_location(&file, line, col),
                    );
                    continue;
                }
            }
        }
        if let Some(frame) = parse_python_file_line(line) {
            frames.push(frame);
            continue;
        }
        if !frames.is_empty() {
            if let Some((code, msg)) = parse_python_exception_line(line) {
                let chosen = frames
                    .iter()
                    .rev()
                    .find(|(file, _)| clean_relative_path(file).is_some())
                    .or_else(|| frames.iter().rev().find(|(file, _)| !is_pseudo_file(file)));
                let loc =
                    chosen.and_then(|(file, line_num)| out.make_location(file, *line_num, None));
                out.push(&code, &msg, loc);
                frames.clear();
                continue;
            }
        }
        let trimmed = line.trim();
        if trimmed == "Traceback (most recent call last):"
            || trimmed.starts_with("======")
            || trimmed.starts_with("------")
            || trimmed.starts_with("ANNEAL_TEST_EXIT=")
            || trimmed.starts_with("During handling of the above exception")
            || trimmed.starts_with("The above exception was the direct cause")
            || (!line.is_empty() && !line.starts_with(char::is_whitespace))
        {
            frames.clear();
        }
    }
}

fn parse_python_file_line(line: &str) -> Option<(String, u32)> {
    let rest = line.trim_start().strip_prefix("File \"")?;
    let (file, after_file) = rest.split_once("\", line ")?;
    let line_str = after_file.split([',', ' ']).next()?;
    let line_num = line_str.parse::<u32>().ok()?;
    if file.is_empty() || line_num == 0 {
        return None;
    }
    Some((file.to_owned(), line_num))
}

fn is_python_exception_name(name: &str) -> bool {
    if name.is_empty()
        || !name.split('.').all(|part| {
            let mut chars = part.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    {
        return false;
    }
    let leaf = name.rsplit('.').next().unwrap_or(name);
    leaf.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && leaf.chars().any(|c| c.is_ascii_lowercase())
}

fn parse_python_exception_line(line: &str) -> Option<(String, String)> {
    if line.is_empty() || line.starts_with(char::is_whitespace) {
        return None;
    }
    if let Some((code, msg)) = line.split_once(": ") {
        if is_python_exception_name(code) {
            let msg = msg.trim();
            return Some((
                code.to_owned(),
                if msg.is_empty() {
                    code.to_owned()
                } else {
                    msg.to_owned()
                },
            ));
        }
    } else if let Some(code) = line.strip_suffix(':') {
        if is_python_exception_name(code) {
            return Some((code.to_owned(), code.to_owned()));
        }
    } else {
        let code = line.trim();
        let leaf = code.rsplit('.').next().unwrap_or(code);
        if is_python_exception_name(code)
            && (leaf.ends_with("Error")
                || leaf.ends_with("Exception")
                || leaf.ends_with("Warning")
                || leaf.ends_with("Interrupt")
                || leaf.ends_with("Exit")
                || leaf.ends_with("Iteration"))
        {
            return Some((code.to_owned(), code.to_owned()));
        }
    }
    None
}

type RawLoc = (String, u32, Option<u32>);

fn choose_node_location(
    stack_frame: Option<RawLoc>,
    fallback: Option<RawLoc>,
    out: &Collector<'_>,
) -> Option<Location> {
    let pick = match (stack_frame, fallback) {
        (Some(sf), _) if clean_relative_path(&sf.0).is_some() => Some(sf),
        (_, Some(fb)) if clean_relative_path(&fb.0).is_some() => Some(fb),
        (Some(sf), _) => Some(sf),
        (None, Some(fb)) => Some(fb),
        (None, None) => None,
    };
    pick.and_then(|(file, line, col)| out.make_location(&file, line, col))
}

/// Node built-in `node --test` spec reporter failing section (`✖ failing tests:`).
fn parse_node_spec(lines: &[&str], consumed_js: &mut [bool], out: &mut Collector<'_>) {
    let mut in_failing_section = false;
    let mut pending_test_at: Option<RawLoc> = None;
    let mut i = 0;

    while i < lines.len() && !out.is_full() {
        let trimmed = lines[i].trim();
        if matches!(
            trimmed,
            "✖ failing tests:" | "✗ failing tests:" | "× failing tests:" | "failing tests:"
        ) {
            in_failing_section = true;
            consumed_js[i] = true;
            i += 1;
            continue;
        }
        if !in_failing_section {
            i += 1;
            continue;
        }
        if trimmed.starts_with("ANNEAL_TEST_EXIT=") {
            break;
        }
        if let Some(loc_str) = trimmed.strip_prefix("test at ") {
            pending_test_at = parse_node_loc(loc_str);
            consumed_js[i] = true;
            i += 1;
            continue;
        }
        if let Some(test_name) = parse_node_spec_failed_header(trimmed) {
            consumed_js[i] = true;
            let start = i + 1;
            let mut end = start;
            while end < lines.len() {
                let raw = lines[end];
                let dt = raw.trim();
                if dt.starts_with("ANNEAL_TEST_EXIT=")
                    || dt.starts_with("test at ")
                    || parse_node_spec_failed_header(dt).is_some()
                {
                    break;
                }
                if raw.starts_with("  ") || raw.starts_with('\t') || dt.is_empty() {
                    consumed_js[end] = true;
                    end += 1;
                } else {
                    break;
                }
            }
            let body = &lines[start..end];
            let (code, message) = extract_node_spec_error(test_name, body);
            let stack_frame = find_best_js_stack_frame(body, true);
            let location = choose_node_location(stack_frame, pending_test_at.take(), out);
            out.push(&code, &message, location);
            i = end;
            continue;
        }
        i += 1;
    }
}

fn parse_node_spec_failed_header(trimmed: &str) -> Option<&str> {
    let rest = trimmed
        .strip_prefix("✖ ")
        .or_else(|| trimmed.strip_prefix("✗ "))
        .or_else(|| trimmed.strip_prefix("× "))?;
    let without_directive = rest.split(" # ").next().unwrap_or(rest).trim();
    if without_directive.is_empty() || without_directive.ends_with(':') {
        return None;
    }
    let name = without_directive
        .rfind(" (")
        .and_then(|open| {
            let inner = without_directive[open + 2..].strip_suffix("ms)")?;
            inner
                .parse::<f64>()
                .ok()
                .map(|_| without_directive[..open].trim_end())
        })
        .unwrap_or(without_directive);
    (!name.is_empty()).then_some(name)
}

fn extract_node_spec_error(test_name: &str, body: &[&str]) -> (String, String) {
    for (idx, &raw) in body.iter().enumerate() {
        let trimmed = raw.trim();
        if let Some((code, msg, _)) = parse_js_error_line(trimmed) {
            let full_msg = extend_js_error_message(&code, &msg, &body[idx + 1..]);
            return (code, full_msg);
        }
    }
    let detail = body
        .iter()
        .copied()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("at "))
        .unwrap_or(test_name);
    ("node_test_failure".to_owned(), detail.to_owned())
}

fn extend_js_error_message(code: &str, msg: &str, rest: &[&str]) -> String {
    let needs_detail = msg.is_empty() || msg.ends_with(':');
    if !needs_detail {
        return msg.to_owned();
    }
    for &raw in rest {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("at ") || t == "{" || t == "}" {
            break;
        }
        return if msg.is_empty() {
            t.to_owned()
        } else {
            format!("{msg} {t}")
        };
    }
    if msg.is_empty() {
        code.to_owned()
    } else {
        msg.to_owned()
    }
}

/// TAP v13/v14 failing test points (`not ok ...`) with optional YAML diagnostic blocks.
fn parse_tap(lines: &[&str], consumed_js: &mut [bool], out: &mut Collector<'_>) {
    let has_tap_marker = lines.iter().any(|l| {
        let t = l.trim();
        t.starts_with("TAP version ") || is_tap_plan(t)
    });
    let mut i = 0;

    while i < lines.len() && !out.is_full() {
        let Some((indent, name, skipped)) = parse_tap_not_ok(lines[i]) else {
            i += 1;
            continue;
        };
        if skipped {
            i += 1;
            continue;
        }

        let has_yaml = i + 1 < lines.len()
            && leading_spaces(lines[i + 1]) > indent
            && lines[i + 1].trim() == "---";

        if has_yaml {
            consumed_js[i] = true;
            consumed_js[i + 1] = true;
            let yaml_indent = leading_spaces(lines[i + 1]);
            let mut j = i + 2;
            let mut yaml_lines = Vec::new();
            while j < lines.len() {
                consumed_js[j] = true;
                if leading_spaces(lines[j]) == yaml_indent && lines[j].trim() == "..." {
                    j += 1;
                    break;
                }
                yaml_lines.push(lines[j].get(yaml_indent..).unwrap_or(lines[j].trim_start()));
                j += 1;
            }
            emit_tap_yaml(&name, &yaml_lines, out);
            i = j;
            continue;
        }

        if has_tap_marker {
            out.push("tap_failure", &name, None);
        }
        i += 1;
    }
}

fn is_tap_plan(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("1..")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn leading_spaces(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b' ').count()
}

fn parse_tap_not_ok(line: &str) -> Option<(usize, String, bool)> {
    let indent = leading_spaces(line);
    let rest = line[indent..].strip_prefix("not ok")?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    let after_num = match rest.split_once(char::is_whitespace) {
        Some((tok, rem)) if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) => {
            rem.trim_start()
        }
        None if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) => "",
        _ => rest,
    };
    let (desc_raw, directive) = match after_num.find('#') {
        Some(idx) => (&after_num[..idx], Some(after_num[idx + 1..].trim())),
        None => (after_num, None),
    };
    let skipped = directive.is_some_and(|d| {
        let upper = d.to_ascii_uppercase();
        upper == "SKIP"
            || upper.starts_with("SKIP ")
            || upper.starts_with("SKIP:")
            || upper == "TODO"
            || upper.starts_with("TODO ")
            || upper.starts_with("TODO:")
    });
    let desc = desc_raw.trim().strip_prefix('-').unwrap_or(desc_raw).trim();
    let name = if desc.is_empty() {
        "failed test".to_owned()
    } else {
        desc.to_owned()
    };
    Some((indent, name, skipped))
}

fn unquote_yaml(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('\'')
        .and_then(|v| v.strip_suffix('\''))
        .or_else(|| s.strip_prefix('"').and_then(|v| v.strip_suffix('"')))
        .unwrap_or(s)
}

fn emit_tap_yaml(test_name: &str, yaml_lines: &[&str], out: &mut Collector<'_>) {
    let mut code: Option<String> = None;
    let mut err_name: Option<String> = None;
    let mut failure_type: Option<String> = None;
    let mut yaml_loc: Option<RawLoc> = None;
    let mut error_parts: Vec<String> = Vec::new();
    let mut stack_lines: Vec<&str> = Vec::new();

    let mut i = 0;
    while i < yaml_lines.len() {
        let line = yaml_lines[i];
        if line.starts_with(char::is_whitespace) {
            i += 1;
            continue;
        }
        let Some((key, raw_val)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key.trim();
        let val = raw_val.trim();
        let is_block = matches!(val, "|" | "|-" | "|+" | ">" | ">-" | ">+");

        if is_block {
            i += 1;
            let mut block = Vec::new();
            while i < yaml_lines.len() {
                let bl = yaml_lines[i];
                if bl.is_empty() || bl.starts_with(char::is_whitespace) {
                    block.push(bl.trim());
                    i += 1;
                } else {
                    break;
                }
            }
            match key {
                "error" => {
                    for b in block.into_iter().filter(|b| !b.is_empty()).take(2) {
                        error_parts.push(b.to_owned());
                    }
                }
                "stack" => stack_lines.extend(block),
                _ => {}
            }
            continue;
        }

        let unquoted = unquote_yaml(val);
        match key {
            "failureType" => failure_type = Some(unquoted.to_owned()),
            "code" if !unquoted.is_empty() => code = Some(unquoted.to_owned()),
            "name" if !unquoted.is_empty() => err_name = Some(unquoted.to_owned()),
            "location" => yaml_loc = parse_node_loc(unquoted),
            "error" if !unquoted.is_empty() => error_parts.push(unquoted.to_owned()),
            "stack" if !unquoted.is_empty() => stack_lines.push(unquoted),
            _ => {}
        }
        i += 1;
    }

    // Skip synthetic parent wrapper failures when nested subtests carry the real error.
    if failure_type.as_deref() == Some("subtestsFailed") {
        return;
    }

    let final_code = code
        .or(err_name)
        .or(failure_type)
        .unwrap_or_else(|| "tap_failure".to_owned());
    let message = if error_parts.is_empty() {
        test_name.to_owned()
    } else {
        error_parts.join(" ")
    };
    let stack_frame = find_best_js_stack_frame(&stack_lines, false);
    let location = choose_node_location(stack_frame, yaml_loc, out);
    out.push(&final_code, &message, location);
}

/// Standalone Node.js / JS syntax, assertion, and runtime errors outside `--test` blocks.
fn parse_js_errors(lines: &[&str], consumed_js: &[bool], out: &mut Collector<'_>) {
    let mut header: Option<(RawLoc, usize)> = None;
    let mut saw_caret = false;
    let mut i = 0;

    while i < lines.len() && !out.is_full() {
        if consumed_js[i] {
            header = None;
            saw_caret = false;
            i += 1;
            continue;
        }
        let line = lines[i];

        if let Some(loc) = parse_node_error_header(line) {
            header = Some((loc, i));
            saw_caret = false;
            i += 1;
            continue;
        }

        if let Some((_, header_idx)) = &header {
            if i - *header_idx <= 6 && is_caret_line(line) {
                saw_caret = true;
                i += 1;
                continue;
            }
        }

        if !line.starts_with(char::is_whitespace) {
            if let Some((code, msg, has_node_code)) = parse_js_error_line(line) {
                let mut stack_end = i + 1;
                let mut saw_stack_line = false;
                let mut detail_lines_seen = 0usize;
                while stack_end < lines.len() && !consumed_js[stack_end] {
                    let next = lines[stack_end];
                    let nt = next.trim();
                    if next.starts_with(char::is_whitespace) && nt.starts_with("at ") {
                        saw_stack_line = true;
                        stack_end += 1;
                    } else if saw_stack_line {
                        break;
                    } else if detail_lines_seen < 8
                        && (nt.is_empty()
                            || next.starts_with(char::is_whitespace)
                            || nt.starts_with('+')
                            || nt.starts_with('-')
                            || nt.contains("!==")
                            || nt.contains("=="))
                    {
                        detail_lines_seen += 1;
                        stack_end += 1;
                    } else {
                        break;
                    }
                }

                let active_header = header
                    .take()
                    .filter(|(_, idx)| saw_caret && i.saturating_sub(*idx) <= 8)
                    .map(|(loc, _)| loc);
                saw_caret = false;

                if saw_stack_line || active_header.is_some() || has_node_code {
                    let tail = &lines[i + 1..stack_end];
                    let full_msg = extend_js_error_message(&code, &msg, tail);
                    let stack_frame = find_best_js_stack_frame(tail, true);
                    let location = choose_node_location(stack_frame, active_header, out);
                    out.push(&code, &full_msg, location);
                    i = stack_end;
                    continue;
                }
            }
        }

        i += 1;
    }
}

fn is_caret_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| b == b'^' || b == b'~')
}

fn is_js_error_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.ends_with("Error")
}

fn parse_js_error_line(line: &str) -> Option<(String, String, bool)> {
    let (head, msg) = if let Some((h, m)) = line.split_once(": ") {
        (h.trim(), m.trim())
    } else if let Some(h) = line.strip_suffix(':') {
        (h.trim(), "")
    } else {
        return None;
    };
    if head.is_empty() {
        return None;
    }
    if let Some((name, rest)) = head.split_once(" [") {
        let code = rest.strip_suffix(']')?;
        if is_js_error_name(name)
            && !code.is_empty()
            && code
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Some((code.to_owned(), msg.to_owned(), true));
        }
        return None;
    }
    if is_js_error_name(head) {
        return Some((head.to_owned(), msg.to_owned(), false));
    }
    None
}

fn parse_node_loc(s: &str) -> Option<RawLoc> {
    let trimmed = s.trim();
    if let Some((file, line, col)) = parse_file_line_col(trimmed) {
        let cleaned = normalize_js_file(&file);
        return (!cleaned.is_empty() && !is_pseudo_file(&cleaned)).then_some((
            cleaned,
            line,
            Some(col),
        ));
    }
    let (file, line) = parse_file_line(trimmed)?;
    let cleaned = normalize_js_file(&file);
    (!cleaned.is_empty() && !is_pseudo_file(&cleaned)).then_some((cleaned, line, None))
}

fn parse_node_error_header(line: &str) -> Option<RawLoc> {
    if line.is_empty() || line.starts_with(char::is_whitespace) {
        return None;
    }
    let (raw_file, line_num, col) = if let Some((f, l, c)) = parse_file_line_col(line) {
        (f, l, Some(c))
    } else {
        let (f, l) = parse_file_line(line)?;
        (f, l, None)
    };
    if raw_file.contains(char::is_whitespace)
        || raw_file.starts_with("http://")
        || raw_file.starts_with("https://")
        || raw_file.starts_with("node:")
    {
        return None;
    }
    let file = normalize_js_file(&raw_file);
    let looks_like_path = file.starts_with('/')
        || file.starts_with("./")
        || file.contains('/')
        || [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".jsx", ".tsx"]
            .iter()
            .any(|ext| file.ends_with(ext));
    if !looks_like_path || is_pseudo_file(&file) {
        return None;
    }
    Some((file, line_num, col))
}

fn normalize_js_file(file: &str) -> String {
    if let Some(rest) = file.strip_prefix("file://") {
        if let Some(local) = rest.strip_prefix("localhost/") {
            format!("/{local}")
        } else {
            rest.to_owned()
        }
    } else {
        file.to_owned()
    }
}

fn find_best_js_stack_frame(lines: &[&str], require_at: bool) -> Option<RawLoc> {
    let mut fallback: Option<RawLoc> = None;
    for &line in lines {
        let Some((file, line_num, col_num)) = parse_js_stack_frame(line, require_at) else {
            continue;
        };
        let is_dep = file.starts_with("node_modules/") || file.contains("/node_modules/");
        if !is_dep {
            return Some((file, line_num, Some(col_num)));
        }
        if fallback.is_none() {
            fallback = Some((file, line_num, Some(col_num)));
        }
    }
    fallback
}

fn parse_js_stack_frame(line: &str, require_at: bool) -> Option<(String, u32, u32)> {
    let trimmed = line.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("at ") {
        r.trim()
    } else if require_at {
        return None;
    } else {
        trimmed
    };
    if rest.is_empty() {
        return None;
    }
    let candidate = rest
        .rfind('(')
        .and_then(|open| rest[open + 1..].strip_suffix(')'))
        .map_or(rest, str::trim);
    let (file, line_num, col_num) = parse_file_line_col(candidate)?;
    if file.starts_with("node:") || file.starts_with("internal/") {
        return None;
    }
    let cleaned = normalize_js_file(&file);
    if cleaned.is_empty() || is_pseudo_file(&cleaned) {
        return None;
    }
    Some((cleaned, line_num, col_num))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tsc_standard_pretty_ansi_and_global_errors() {
        let sample = "\
src/app.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.
\x1b[96m./src/util.ts\x1b[0m:\x1b[93m4\x1b[0m:\x1b[93m10\x1b[0m - \x1b[91merror\x1b[0m\x1b[90m TS2304: \x1b[0mCannot find name 'foo'.
4 const x = foo;
            ~~~
error TS18003: No inputs were found in config file 'tsconfig.json'.
";
        let diags = parse(sample, "apps/web");
        assert_eq!(diags.len(), 3, "{diags:?}");

        assert_eq!(diags[0]["code"], "TS2322");
        assert_eq!(
            diags[0]["message"],
            "Type 'string' is not assignable to type 'number'."
        );
        assert_eq!(diags[0]["location"]["file"], "src/app.ts");
        assert_eq!(diags[0]["location"]["line"], 12);
        assert_eq!(diags[0]["location"]["column"], 5);
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "apps/web/src/app.ts"
        );

        assert_eq!(diags[1]["code"], "TS2304");
        assert_eq!(diags[1]["message"], "Cannot find name 'foo'.");
        assert_eq!(diags[1]["location"]["file"], "./src/util.ts");
        assert_eq!(diags[1]["location"]["line"], 4);
        assert_eq!(diags[1]["location"]["column"], 10);
        assert_eq!(
            diags[1]["location"]["workspace_file"],
            "apps/web/src/util.ts"
        );

        assert_eq!(diags[2]["code"], "TS18003");
        assert!(diags[2]["location"].is_null());
    }

    #[test]
    fn parses_python_workspace_syntax_error_and_unittest_tracebacks() {
        let syntax = "\
Traceback (most recent call last):
  File \"<string>\", line 24, in <module>
  File \"src/app.py\", line 3
    def broken(:
               ^
SyntaxError: invalid syntax
";
        let diags = parse(syntax, "services/py");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "SyntaxError");
        assert_eq!(diags[0]["message"], "invalid syntax");
        assert_eq!(diags[0]["location"]["file"], "src/app.py");
        assert_eq!(diags[0]["location"]["line"], 3);
        assert!(diags[0]["location"].get("column").is_none());
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "services/py/src/app.py"
        );

        let unittest = "\
.FE.
======================================================================
FAIL: test_add (tests.test_math.TestMath.test_add)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"tests/test_math.py\", line 11, in test_add
    self.assertEqual(add(2, 2), 5)
AssertionError: 4 != 5

======================================================================
ERROR: test_div (tests.test_math.TestMath.test_div)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"tests/test_math.py\", line 15, in test_div
    divide(1, 0)
  File \"/usr/lib/python3.12/decimal.py\", line 99, in divide
    raise ZeroDivisionError('division by zero')
ZeroDivisionError: division by zero

======================================================================
FAIL: test_bare (tests.test_math.TestMath.test_bare)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"/tmp/sandbox/tests/test_math.py\", line 20, in test_bare
    assert False
AssertionError

----------------------------------------------------------------------
Ran 4 tests in 0.002s

FAILED (failures=2, errors=1)
";
        let diags = parse(unittest, "py");
        assert_eq!(diags.len(), 3, "{diags:?}");

        assert_eq!(diags[0]["code"], "AssertionError");
        assert_eq!(diags[0]["message"], "4 != 5");
        assert_eq!(diags[0]["location"]["file"], "tests/test_math.py");
        assert_eq!(diags[0]["location"]["line"], 11);
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "py/tests/test_math.py"
        );

        // Prefers the relative user frame over the stdlib absolute frame.
        assert_eq!(diags[1]["code"], "ZeroDivisionError");
        assert_eq!(diags[1]["message"], "division by zero");
        assert_eq!(diags[1]["location"]["file"], "tests/test_math.py");
        assert_eq!(diags[1]["location"]["line"], 15);
        assert_eq!(
            diags[1]["location"]["workspace_file"],
            "py/tests/test_math.py"
        );

        // Absolute-only traceback omits `workspace_file` instead of fabricating one.
        assert_eq!(diags[2]["code"], "AssertionError");
        assert_eq!(diags[2]["message"], "AssertionError");
        assert_eq!(
            diags[2]["location"]["file"],
            "/tmp/sandbox/tests/test_math.py"
        );
        assert_eq!(diags[2]["location"]["line"], 20);
        assert!(diags[2]["location"].get("workspace_file").is_none());
    }

    #[test]
    fn python_pseudo_file_only_does_not_invent_location() {
        let sample = "\
Traceback (most recent call last):
  File \"<string>\", line 1, in <module>
NameError: name 'missing' is not defined
";
        let diags = parse(sample, "py");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "NameError");
        assert!(diags[0]["location"].is_null());
    }

    #[test]
    fn parses_node_test_spec_and_tap_failures() {
        let spec = "\
\x1b[32m✔ passes (0.642958ms)\x1b[0m
\x1b[31m✖ fails (1.822583ms)\x1b[0m
﹣ skips (0.084917ms) # SKIP
ℹ tests 3
ℹ pass 1
ℹ fail 1
ℹ skipped 1
ℹ duration_ms 83.843375

✖ failing tests:

test at packages/app/test.mjs:4:1
✖ fails (1.822583ms)
  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:

  1 !== 2

      at TestContext.<anonymous> (file:///packages/app/test.mjs:4:28)
      at Test.runInAsyncScope (node:async_hooks:206:9)
ANNEAL_TEST_EXIT=1
";
        let diags = parse(spec, "");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "ERR_ASSERTION");
        assert_eq!(
            diags[0]["message"],
            "Expected values to be strictly equal: 1 !== 2"
        );
        assert_eq!(diags[0]["location"]["file"], "packages/app/test.mjs");
        assert_eq!(diags[0]["location"]["line"], 4);
        assert_eq!(diags[0]["location"]["column"], 1);
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "packages/app/test.mjs"
        );

        let tap = "\
TAP version 13
    # Subtest: inner bad
    not ok 1 - inner bad
      ---
      duration_ms: 1.5
      failureType: 'testCodeFailure'
      error: |-
        Expected values to be strictly equal:
        1 !== 2
      code: 'ERR_ASSERTION'
      name: 'AssertionError'
      stack: |-
        TestContext.<anonymous> (test/math.test.mjs:7:12)
        Test.runInAsyncScope (node:async_hooks:206:9)
      ...
    1..1
not ok 1 - outer suite
  ---
  failureType: 'subtestsFailed'
  ...
1..1
ANNEAL_TEST_EXIT=1
";
        let diags = parse(tap, "web");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "ERR_ASSERTION");
        assert_eq!(
            diags[0]["message"],
            "Expected values to be strictly equal: 1 !== 2"
        );
        assert_eq!(diags[0]["location"]["file"], "test/math.test.mjs");
        assert_eq!(diags[0]["location"]["line"], 7);
        assert_eq!(diags[0]["location"]["column"], 12);
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "web/test/math.test.mjs"
        );
    }

    #[test]
    fn parses_standalone_js_syntax_and_runtime_errors() {
        let syntax = "\
src/app.mjs:4
const x = ;
          ^

SyntaxError: Unexpected token ';'
    at compileSourceTextModule (node:internal/modules/esm/utils:337:16)
";
        let diags = parse(syntax, "web");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "SyntaxError");
        assert_eq!(diags[0]["message"], "Unexpected token ';'");
        assert_eq!(diags[0]["location"]["file"], "src/app.mjs");
        assert_eq!(diags[0]["location"]["line"], 4);
        assert!(diags[0]["location"].get("column").is_none());
        assert_eq!(diags[0]["location"]["workspace_file"], "web/src/app.mjs");

        let runtime = "\
TypeError: Cannot read properties of null (reading 'id')
    at render (src/view.js:18:12)
    at main (src/index.js:4:3)
";
        let diags = parse(runtime, "web");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "TypeError");
        assert_eq!(diags[0]["location"]["file"], "src/view.js");
        assert_eq!(diags[0]["location"]["line"], 18);
        assert_eq!(diags[0]["location"]["column"], 12);
        assert_eq!(diags[0]["location"]["workspace_file"], "web/src/view.js");
    }

    #[test]
    fn parses_rust_panics_and_libtest_failures() {
        let libtest = "\
running 3 tests
test tests::adds ... ok
test tests::broken ... FAILED
test tests::returns_err ... FAILED

failures:

---- tests::broken stdout ----

thread 'tests::broken' (4120) panicked at src/lib.rs:9:9:
assertion `left == right` failed
  left: 5
 right: 4
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace

---- tests::returns_err stdout ----
Error: \"missing key\"


failures:
    tests::broken
    tests::returns_err

test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s
ANNEAL_TEST_EXIT=101
";
        let diags = parse(libtest, "crates/demo");
        assert_eq!(diags.len(), 2, "{diags:?}");

        assert_eq!(diags[0]["code"], "rust_panic");
        assert_eq!(
            diags[0]["message"],
            "assertion `left == right` failed; left: 5; right: 4"
        );
        assert_eq!(diags[0]["location"]["file"], "src/lib.rs");
        assert_eq!(diags[0]["location"]["line"], 9);
        assert_eq!(diags[0]["location"]["column"], 9);
        assert_eq!(
            diags[0]["location"]["workspace_file"],
            "crates/demo/src/lib.rs"
        );

        assert_eq!(diags[1]["code"], "libtest_failure");
        assert_eq!(
            diags[1]["message"],
            "tests::returns_err: Error: \"missing key\""
        );
        assert!(diags[1]["location"].is_null());

        let legacy = "thread 'tests::legacy' panicked at 'boom', src/lib.rs:15:5\n";
        let diags = parse(legacy, "");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "rust_panic");
        assert_eq!(diags[0]["message"], "boom");
        assert_eq!(diags[0]["location"]["file"], "src/lib.rs");
        assert_eq!(diags[0]["location"]["line"], 15);
        assert_eq!(diags[0]["location"]["column"], 5);
        assert_eq!(diags[0]["location"]["workspace_file"], "src/lib.rs");

        let bare_fail = "test broken ... FAILED\n";
        let diags = parse(bare_fail, "");
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "libtest_failure");
        assert_eq!(diags[0]["message"], "test broken failed");
        assert!(diags[0]["location"].is_null());
    }

    #[test]
    fn rejects_unsafe_workspace_file_paths() {
        let sample = "\
../escape.ts(1,1): error TS2304: Cannot find name 'a'.
a/../../escape.ts(2,1): error TS2304: Cannot find name 'b'.
/abs/path.ts(3,1): error TS2304: Cannot find name 'c'.
";
        let diags = parse(sample, "apps/web");
        assert_eq!(diags.len(), 3, "{diags:?}");
        for diag in &diags {
            assert!(
                diag["location"].get("workspace_file").is_none(),
                "unsafe path must not emit workspace_file: {diag}"
            );
        }
    }

    #[test]
    fn deduplicates_and_bounds_counts_and_lengths() {
        let mut text = String::new();
        // Repeat identical error first, then emit more than MAX_DIAGNOSTICS unique errors.
        text.push_str("src/a.ts(1,1): error TS1000: duplicate message\n");
        text.push_str("src/a.ts(1,1): error TS1000: duplicate message\n");
        let long_msg = "é".repeat(400);
        text.push_str(&format!("src/a.ts(2,1): error TS1001: {long_msg}\n"));
        for line in 3..=(MAX_DIAGNOSTICS as u32 + 20) {
            text.push_str(&format!(
                "src/a.ts({line},1): error TS2000: unique error {line}\n"
            ));
        }

        let diags = parse(&text, "web");
        assert_eq!(diags.len(), MAX_DIAGNOSTICS);
        assert_eq!(diags[0]["message"], "duplicate message");
        assert_eq!(diags[1]["code"], "TS1001");
        let bounded = diags[1]["message"].as_str().unwrap();
        assert!(bounded.len() <= MAX_MESSAGE_LEN);
        assert!(bounded.ends_with("..."));
    }

    #[test]
    fn skips_unknown_passing_and_rustc_compiler_output() {
        let unknown = "\
sh: 1: foobar: not found
make: *** [Makefile:10: all] Error 2
running 2 tests
test tests::ok ... ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
error[E0308]: mismatched types
 --> src/main.rs:1:25
  |
1 | fn main() { let _: bool = 42; }
  |                           ^^ expected `bool`, found integer
";
        assert!(parse(unknown, "app").is_empty());
        assert!(parse("", "app").is_empty());
    }

    #[test]
    fn python_type_error_handles_optional_column() {
        let rows = parse("tests/typing/group.py:9: error: missing attribute  [attr-defined]\nsrc/cli.pyi:18:3: error: incompatible argument", "pkg");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["code"], "python_type_error");
        assert_eq!(
            rows[0]["location"]["workspace_file"],
            "pkg/tests/typing/group.py"
        );
        assert_eq!(rows[1]["location"]["column"], 3);
    }
}
