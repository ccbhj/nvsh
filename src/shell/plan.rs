use std::io::BufReader;

use brush_core::Shell;
use brush_core::extensions::ShellExtensions;
use brush_parser::ast::SeparatorOperator;
use brush_parser::{ParseError, Parser, ParserOptions};

/// Unified classification of a submitted shell command string.
///
/// Centralizing this decision ensures bare Bash job-spec shortcuts (`%`, `%1`,
/// `%1 &`) are always recognized before top-level `&` background dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPlan {
    JobShortcut {
        spec: String,
        background: bool,
    },
    Background {
        commands: Vec<String>,
        trailing_fg: Option<String>,
    },
    Foreground {
        command: String,
    },
}

/// Format a validated job-spec shortcut as an explicit `fg`/`bg` invocation.
///
/// Single-quoting `spec` prevents `brush-core` from glob-expanding `?` or `*`
/// in substring job specs such as `%?substr`.
pub fn format_job_shortcut(spec: &str, background: bool) -> String {
    let verb = if background { "bg" } else { "fg" };
    format!("{verb} '{spec}'")
}

struct HeredocSpec {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
}

/// Parse a `<<` or `<<-` heredoc operator starting at `start`.
/// Returns `None` for herestrings (`<<<`) or missing delimiters.
fn parse_heredoc_spec(s: &str, start: usize) -> Option<(HeredocSpec, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'<') || bytes.get(start + 1) != Some(&b'<') {
        return None;
    }
    if bytes.get(start + 2) == Some(&b'<') {
        return None;
    }
    let (strip_tabs, mut i) = if bytes.get(start + 2) == Some(&b'-') {
        (true, start + 3)
    } else {
        (false, start + 2)
    };
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let mut delim = String::new();
    let mut quoted = false;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        let ch_len = ch.len_utf8();
        match ch {
            '\\' => {
                quoted = true;
                i += ch_len;
                if i < bytes.len() {
                    let next = s[i..].chars().next()?;
                    if next != '\n' {
                        delim.push(next);
                    }
                    i += next.len_utf8();
                }
            }
            '\'' => {
                quoted = true;
                i += ch_len;
                while i < bytes.len() {
                    let next = s[i..].chars().next()?;
                    i += next.len_utf8();
                    if next == '\'' {
                        break;
                    }
                    delim.push(next);
                }
            }
            '"' => {
                quoted = true;
                i += ch_len;
                while i < bytes.len() {
                    let next = s[i..].chars().next()?;
                    i += next.len_utf8();
                    if next == '"' {
                        break;
                    }
                    if next == '\\' && i < bytes.len() {
                        let esc = s[i..].chars().next()?;
                        if matches!(esc, '"' | '\\' | '$' | '`') {
                            delim.push(esc);
                            i += esc.len_utf8();
                            continue;
                        }
                    }
                    delim.push(next);
                }
            }
            c if c.is_ascii_whitespace()
                || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') =>
            {
                break;
            }
            _ => {
                delim.push(ch);
                i += ch_len;
            }
        }
    }
    if delim.is_empty() {
        return None;
    }
    Some((
        HeredocSpec {
            delim,
            strip_tabs,
            quoted,
        },
        i,
    ))
}

fn expand_bg_pid_in_heredoc_line(line: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        let ch = line[i..].chars().next().unwrap();
        if ch == '\\' && i + 1 < line.len() {
            let next = line[i + 1..].chars().next().unwrap();
            out.push(ch);
            out.push(next);
            i += 1 + next.len_utf8();
            continue;
        }
        if ch == '$' {
            if line[i..].starts_with("$!") {
                out.push_str(replacement);
                i += 2;
                continue;
            }
            if line[i..].starts_with("${!}") {
                out.push_str(replacement);
                i += 4;
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn consume_heredoc_bodies(
    s: &str,
    mut i: usize,
    specs: &[HeredocSpec],
    mut out: Option<&mut String>,
    replacement: &str,
) -> usize {
    for spec in specs {
        while i < s.len() {
            let line_end = s[i..].find('\n').map_or(s.len(), |rel| i + rel);
            let line = &s[i..line_end];
            let has_nl = line_end < s.len();
            let candidate = if spec.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            let is_end = candidate == spec.delim;
            if let Some(buf) = out.as_deref_mut() {
                if spec.quoted || is_end || (!line.contains("$!") && !line.contains("${!}")) {
                    buf.push_str(line);
                } else {
                    buf.push_str(&expand_bg_pid_in_heredoc_line(line, replacement));
                }
                if has_nl {
                    buf.push('\n');
                }
            }
            i = if has_nl { line_end + 1 } else { line_end };
            if is_end {
                break;
            }
        }
    }
    i
}

/// Expand unquoted `$!` and `${!}` references to the last background job PID tracked by nvsh.
pub fn expand_last_bg_pid(command: &str, last_bg_pid: Option<i32>) -> String {
    if !command.contains("$!") && !command.contains("${!}") {
        return command.to_string();
    }
    let replacement = last_bg_pid
        .filter(|&p| p > 0)
        .map(|p| p.to_string())
        .unwrap_or_default();
    let bytes = command.as_bytes();
    let mut out = String::with_capacity(command.len());
    let mut pending_heredocs: Vec<HeredocSpec> = Vec::new();
    let mut i = 0;
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut escaped = false;
    while i < bytes.len() {
        let ch = command[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if escaped {
            out.push(ch);
            escaped = false;
            i += ch_len;
            continue;
        }
        if in_ansi_single {
            out.push(ch);
            if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_ansi_single = false;
            }
            i += ch_len;
            continue;
        }
        if ch == '\\' && !in_single {
            out.push(ch);
            escaped = true;
            i += ch_len;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if !in_single && !in_double && ch == '$' && bytes.get(i + 1) == Some(&b'\'') {
            in_ansi_single = true;
            out.push_str("$'");
            i += 2;
            continue;
        }
        if !in_single && !in_double && ch == '<' && bytes.get(i + 1) == Some(&b'<') {
            if bytes.get(i + 2) == Some(&b'<') {
                out.push_str("<<<");
                i += 3;
                continue;
            }
            if let Some((spec, end)) = parse_heredoc_spec(command, i) {
                out.push_str(&command[i..end]);
                pending_heredocs.push(spec);
                i = end;
                continue;
            }
        }
        if !in_single && !in_double && ch == '\n' && !pending_heredocs.is_empty() {
            out.push('\n');
            i += 1;
            let specs = std::mem::take(&mut pending_heredocs);
            i = consume_heredoc_bodies(command, i, &specs, Some(&mut out), &replacement);
            continue;
        }
        if !in_single && ch == '$' {
            if command[i..].starts_with("$!") {
                out.push_str(&replacement);
                i += 2;
                continue;
            }
            if command[i..].starts_with("${!}") {
                out.push_str(&replacement);
                i += 4;
                continue;
            }
        }
        out.push(ch);
        i += ch_len;
    }
    out
}

/// Split a command string on top-level unquoted `&` background separators.
/// Ignores `&&`, `>&`, `<&`, `&>`, `|&`, `;&`, `;;&`, comments, heredocs, and compound bodies.
fn split_top_level_async(command: &str) -> Option<(Vec<String>, Option<String>)> {
    let bytes = command.as_bytes();
    let mut bg_cmds = Vec::new();
    let mut pending_heredocs: Vec<HeredocSpec> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut dbracket_depth = 0usize;
    let mut compound_depth = 0usize;
    let mut at_cmd_pos = true;
    let mut prev_boundary = true;

    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            prev_boundary = false;
            i += 1;
            continue;
        }
        if in_ansi_single {
            if b == b'\\' {
                escaped = true;
            } else if b == b'\'' {
                in_ansi_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && !in_single {
            escaped = true;
            prev_boundary = false;
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            prev_boundary = false;
            if !in_single {
                at_cmd_pos = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            prev_boundary = false;
            if !in_double {
                at_cmd_pos = false;
            }
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if b == b'$' && bytes.get(i + 1) == Some(&b'\'') {
                in_ansi_single = true;
                prev_boundary = false;
                at_cmd_pos = false;
                i += 2;
                continue;
            }
            if b == b'#' && prev_boundary {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'<' && bytes.get(i + 1) == Some(&b'<') {
                if bytes.get(i + 2) == Some(&b'<') {
                    prev_boundary = true;
                    i += 3;
                    continue;
                }
                if let Some((spec, end)) = parse_heredoc_spec(command, i) {
                    pending_heredocs.push(spec);
                    prev_boundary = true;
                    i = end;
                    continue;
                }
            }
            if b == b'\n' {
                i += 1;
                if !pending_heredocs.is_empty() {
                    let specs = std::mem::take(&mut pending_heredocs);
                    i = consume_heredoc_bodies(command, i, &specs, None, "");
                }
                prev_boundary = true;
                at_cmd_pos = true;
                continue;
            }
            if b.is_ascii_whitespace() {
                prev_boundary = true;
                i += 1;
                continue;
            }
            match b {
                b'(' => {
                    paren_depth += 1;
                    prev_boundary = true;
                    at_cmd_pos = true;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    prev_boundary = true;
                    at_cmd_pos = true;
                }
                b'{' if at_cmd_pos => {
                    brace_depth += 1;
                    prev_boundary = true;
                    at_cmd_pos = true;
                }
                b'}' if at_cmd_pos => {
                    brace_depth = brace_depth.saturating_sub(1);
                    prev_boundary = true;
                    at_cmd_pos = false;
                }
                b';' | b'|' => {
                    prev_boundary = true;
                    at_cmd_pos = true;
                }
                b'<' | b'>' => {
                    prev_boundary = true;
                }
                b'&' => {
                    let prev = i.checked_sub(1).map(|idx| bytes[idx]);
                    let next = bytes.get(i + 1).copied();
                    let is_other_op = matches!(next, Some(b'&') | Some(b'>'))
                        || matches!(prev, Some(b'>') | Some(b'<') | Some(b'|') | Some(b'&') | Some(b';'));
                    if is_other_op {
                        prev_boundary = true;
                        at_cmd_pos = true;
                        i += 1;
                        continue;
                    }
                    if paren_depth == 0
                        && brace_depth == 0
                        && dbracket_depth == 0
                        && compound_depth == 0
                        && pending_heredocs.is_empty()
                    {
                        let seg = command[start..i].trim();
                        if !seg.is_empty() {
                            bg_cmds.push(format!("{seg} &"));
                        }
                        start = i + 1;
                    }
                    prev_boundary = true;
                    at_cmd_pos = true;
                }
                _ if prev_boundary => {
                    let mut end = i;
                    while end < bytes.len() {
                        let c = bytes[end];
                        if c.is_ascii_whitespace()
                            || matches!(
                                c,
                                b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' | b'\'' | b'"' | b'\\'
                            )
                        {
                            break;
                        }
                        end += 1;
                    }
                    let word = &command[i..end];
                    if at_cmd_pos {
                        match word {
                            "if" | "for" | "select" | "while" | "until" | "case" => {
                                compound_depth += 1;
                                at_cmd_pos = true;
                            }
                            "then" | "do" | "else" | "elif" | "!" => {
                                at_cmd_pos = true;
                            }
                            "fi" | "done" | "esac" => {
                                compound_depth = compound_depth.saturating_sub(1);
                                at_cmd_pos = false;
                            }
                            "[[" => {
                                dbracket_depth += 1;
                                at_cmd_pos = false;
                            }
                            "]]" => {
                                dbracket_depth = dbracket_depth.saturating_sub(1);
                                at_cmd_pos = false;
                            }
                            _ => {
                                at_cmd_pos = false;
                            }
                        }
                    } else if word == "]]" && dbracket_depth > 0 {
                        dbracket_depth -= 1;
                    }
                    prev_boundary = false;
                    i = end;
                    continue;
                }
                _ => {
                    prev_boundary = false;
                    at_cmd_pos = false;
                }
            }
        }
        i += 1;
    }

    if bg_cmds.is_empty() {
        return None;
    }
    let tail = command[start..].trim();
    let trailing_fg = (!tail.is_empty()).then(|| tail.to_string());
    Some((bg_cmds, trailing_fg))
}

/// Classify a command string before execution.
///
/// Commands with piped stdin always execute in the foreground.
pub fn plan_command<SE: ShellExtensions>(
    shell: &Shell<SE>,
    command: &str,
    has_stdin: bool,
) -> CommandPlan {
    if !has_stdin {
        if let Some((spec, background)) = parse_job_spec_shortcut(command) {
            return CommandPlan::JobShortcut { spec, background };
        }
        if let Some((commands, trailing_fg)) = split_top_level_async(command) {
            return CommandPlan::Background {
                commands,
                trailing_fg,
            };
        }
        if is_background_command(shell, command) {
            return CommandPlan::Background {
                commands: vec![command.to_string()],
                trailing_fg: None,
            };
        }
    }
    CommandPlan::Foreground {
        command: command.to_string(),
    }
}

/// Returns `true` if `word` is a syntactically valid bare Bash job spec token
/// (e.g. `%`, `%+`, `%%`, `%-`, `%1`, `%prefix`, `%?substr`).
pub fn is_job_spec_token(word: &str) -> bool {
    word.starts_with('%')
        && !word.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '|' | ';' | '&' | '<' | '>' | '(' | ')' | '\'' | '"' | '`' | '$' | '\\' | '#'
                )
        })
}

fn parse_job_spec_shortcut(command: &str) -> Option<(String, bool)> {
    let trimmed = command.trim();
    if !trimmed.starts_with('%') {
        return None;
    }
    let (spec, background) = if let Some(before) = trimmed.strip_suffix('&') {
        if before.ends_with('&') {
            return None;
        }
        (before.trim_end(), true)
    } else {
        (trimmed, false)
    };
    if !is_job_spec_token(spec) {
        return None;
    }
    Some((spec.to_string(), background))
}

/// Detect whether the top-level parsed shell program ends with an async background separator (`&`).
fn is_background_command<SE: ShellExtensions>(shell: &Shell<SE>, command: &str) -> bool {
    let Ok(program) = shell.parse_string(command) else {
        return false;
    };
    program
        .complete_commands
        .last()
        .and_then(|cmd_list| cmd_list.0.last())
        .is_some_and(|item| matches!(item.1, SeparatorOperator::Async))
}

/// Check whether `input` forms a complete shell command or needs more continuation lines.
///
/// Genuine syntax errors (e.g. `;;`) return `true` so they are submitted and reported
/// immediately rather than trapping the user in a multi-line prompt.
pub fn is_command_complete(input: &str, parser_options: &ParserOptions) -> bool {
    if input.trim().is_empty() {
        return true;
    }

    let parse_result =
        Parser::new(BufReader::new(input.as_bytes()), parser_options).parse_program();

    match parse_result {
        Ok(_) => !ends_with_unescaped_backslash(input),
        Err(ParseError::ParsingAtEndOfInput) => false,
        Err(ParseError::Tokenizing { inner, .. }) => !inner.is_incomplete(),
        Err(_) => true,
    }
}

pub(crate) fn ends_with_unescaped_backslash(input: &str) -> bool {
    let trimmed = input
        .strip_suffix("\r\n")
        .or_else(|| input.strip_suffix('\n'))
        .unwrap_or(input);
    let backslash_count = trimmed
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count();
    backslash_count % 2 == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_completeness_cases() {
        let opts = ParserOptions::default();

        assert!(is_command_complete("", &opts));
        assert!(is_command_complete("   \n", &opts));
        assert!(is_command_complete("echo hi", &opts));
        assert!(is_command_complete("ls | wc -l", &opts));
        assert!(is_command_complete("echo hello \\\\", &opts));

        assert!(!is_command_complete("echo \"unclosed", &opts));
        assert!(!is_command_complete("if true; then", &opts));
        assert!(!is_command_complete("ls |", &opts));
        assert!(!is_command_complete("echo hello \\", &opts));
        assert!(!is_command_complete("echo hello \\\n", &opts));

        // Genuine syntax errors should submit immediately so the shell reports them.
        assert!(is_command_complete(";;", &opts));
    }

    #[test]
    fn job_spec_shortcut_handles_bash_forms_and_rejects_non_shortcuts() {
        let cases = [
            ("%", Some("fg '%'")),
            ("  %  ", Some("fg '%'")),
            ("%+", Some("fg '%+'")),
            ("%%", Some("fg '%%'")),
            ("%-", Some("fg '%-'")),
            ("%1", Some("fg '%1'")),
            ("%tail", Some("fg '%tail'")),
            ("%?ansi.rs", Some("fg '%?ansi.rs'")),
            ("% &", Some("bg '%'")),
            ("%&", Some("bg '%'")),
            ("%1 &", Some("bg '%1'")),
            ("%tail &", Some("bg '%tail'")),
            ("%?ansi.rs &", Some("bg '%?ansi.rs'")),
            ("", None),
            ("echo %", None),
            ("%1 extra", None),
            ("%1 && echo hi", None),
            ("%1 &&", None),
            ("%1; echo hi", None),
            ("%1 | cat", None),
            ("%1 > out", None),
            ("%1 & echo hi", None),
            ("%1 & &", None),
            ("%'quoted'", None),
            ("%$VAR", None),
        ];
        for (input, expected) in cases {
            let formatted = parse_job_spec_shortcut(input)
                .map(|(spec, bg)| format_job_shortcut(&spec, bg));
            assert_eq!(
                formatted.as_deref(),
                expected,
                "unexpected shortcut parse for {input:?}"
            );
        }
    }

    #[tokio::test]
    async fn plan_command_orders_job_shortcut_before_background_and_respects_stdin() {
        let shell = brush_core::Shell::builder()
            .rc(brush_core::RcLoadBehavior::Skip)
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .build()
            .await
            .expect("build shell");

        assert_eq!(
            plan_command(&shell, "%1 &", false),
            CommandPlan::JobShortcut {
                spec: "%1".to_string(),
                background: true,
            }
        );
        assert_eq!(
            plan_command(&shell, "%", false),
            CommandPlan::JobShortcut {
                spec: "%".to_string(),
                background: false,
            }
        );
        assert_eq!(
            plan_command(&shell, "sleep 1 &", false),
            CommandPlan::Background {
                commands: vec!["sleep 1 &".to_string()],
                trailing_fg: None,
            }
        );
        assert_eq!(
            plan_command(&shell, "sleep 1 & sleep 2 &", false),
            CommandPlan::Background {
                commands: vec!["sleep 1 &".to_string(), "sleep 2 &".to_string()],
                trailing_fg: None,
            }
        );
        assert_eq!(
            plan_command(&shell, "sleep 1 & echo $!", false),
            CommandPlan::Background {
                commands: vec!["sleep 1 &".to_string()],
                trailing_fg: Some("echo $!".to_string()),
            }
        );
        assert_eq!(
            plan_command(&shell, "echo a && echo b", false),
            CommandPlan::Foreground {
                command: "echo a && echo b".to_string(),
            }
        );
        assert_eq!(
            expand_last_bg_pid("echo $! ${!} '$!' \\$!", Some(1234)),
            "echo 1234 1234 '$!' \\$!"
        );
        assert_eq!(
            plan_command(&shell, "%1 &", true),
            CommandPlan::Foreground {
                command: "%1 &".to_string(),
            }
        );
        assert_eq!(
            plan_command(&shell, "sleep 1 &", true),
            CommandPlan::Foreground {
                command: "sleep 1 &".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn split_async_ignores_comments_heredocs_case_fallthrough_and_compounds() {
        let shell = brush_core::Shell::builder()
            .rc(brush_core::RcLoadBehavior::Skip)
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .build()
            .await
            .expect("build shell");

        // #1: comments and ANSI-C quotes.
        for cmd in [
            "echo ok # comment & rm -rf /",
            "# full comment & echo nope",
            "echo $'it\\'s & still quoted'",
        ] {
            assert_eq!(
                plan_command(&shell, cmd, false),
                CommandPlan::Foreground {
                    command: cmd.to_string(),
                },
                "should not split: {cmd:?}"
            );
        }

        // #2: case fallthrough (`;&`, `;;&`), heredocs containing `&`, compound bodies, and `if &`.
        for cmd in [
            "case a in a) echo 1 ;& b) echo 2 ;; esac",
            "case a in a) echo 1 ;;& b) echo 2 ;; esac",
            "cat <<EOF\na & b\nEOF",
            "cat <<-EOF\n\ta & b\n\tEOF",
            "if true; then echo a & echo b; fi",
            "for x in 1 2; do echo $x & done",
            "while false; do echo $x & done",
            "if &",
            "[[ a == b ]] && echo ok",
        ] {
            assert_eq!(
                plan_command(&shell, cmd, false),
                CommandPlan::Foreground {
                    command: cmd.to_string(),
                },
                "should not split: {cmd:?}"
            );
        }

        // Compound followed by top-level `&` still splits outside compound body.
        assert_eq!(
            plan_command(&shell, "if true; then echo a; fi & echo after", false),
            CommandPlan::Background {
                commands: vec!["if true; then echo a; fi &".to_string()],
                trailing_fg: Some("echo after".to_string()),
            }
        );
        // Comment on first line does not suppress top-level `&` on second line.
        assert_eq!(
            plan_command(&shell, "echo a # skip &\necho b & echo c", false),
            CommandPlan::Background {
                commands: vec!["echo a # skip &\necho b &".to_string()],
                trailing_fg: Some("echo c".to_string()),
            }
        );
    }

    #[test]
    fn expand_last_bg_pid_skips_quoted_heredocs_and_expands_unquoted() {
        let single_quoted = "cat <<'EOF'\n$! ${!}\nEOF\necho $!";
        assert_eq!(
            expand_last_bg_pid(single_quoted, Some(4242)),
            "cat <<'EOF'\n$! ${!}\nEOF\necho 4242"
        );
        let strip_tabs_quoted = "cat <<-'END'\n\t$!\n\tEND\necho ${!}";
        assert_eq!(
            expand_last_bg_pid(strip_tabs_quoted, Some(4242)),
            "cat <<-'END'\n\t$!\n\tEND\necho 4242"
        );
        let double_quoted = "cat <<\"EOF\"\n$!\nEOF";
        assert_eq!(expand_last_bg_pid(double_quoted, Some(4242)), double_quoted);
        let escaped_delim = "cat <<\\EOF\n$!\nEOF";
        assert_eq!(expand_last_bg_pid(escaped_delim, Some(4242)), escaped_delim);
        let unquoted = "cat <<EOF\n$! \\$!\nEOF";
        assert_eq!(
            expand_last_bg_pid(unquoted, Some(4242)),
            "cat <<EOF\n4242 \\$!\nEOF"
        );
    }
}
