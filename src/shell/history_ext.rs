use std::io::Write;

use brush_core::builtins::{Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use brush_core::{ExecutionContext, ExecutionResult};

use crate::session::HistoryStore;
use crate::shell::NvshExtensions;

/// Outcome of applying Bash `!` history expansion to an interactive command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryExpandResult {
    Unchanged,
    Expanded(String),
    Error(String),
}

/// Returns `true` when `word` looks like a Bash history designator command (`!!`, `!$`, `!*`,
/// `!N`, `!-N`, `!?substr`, `!prefix`, or `^old^new`) so Prompt LSP does not flag it unknown.
pub fn is_history_expansion_command(word: &str) -> bool {
    if word.starts_with('^') && word[1..].contains('^') {
        return true;
    }
    let Some(rest) = word.strip_prefix('!') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('=') || rest.starts_with('(') {
        return false;
    }
    matches!(rest.as_bytes()[0], b'!' | b'$' | b'*' | b'?' | b'-' | b'0'..=b'9')
        || rest.bytes().all(|b| b.is_ascii_graphic())
}

fn split_words(s: &str) -> Vec<&str> {
    s.split_whitespace().collect()
}

fn expand_bang_token(rest: &str, entries: &[String]) -> Option<(String, usize, String)> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }

    match bytes[0] {
        b'!' => {
            let expanded = entries.last()?.clone();
            Some((expanded, 1, "!!".to_string()))
        }
        b'$' => {
            let last = entries.last()?;
            let word = split_words(last).last().copied().unwrap_or("").to_string();
            Some((word, 1, "!$".to_string()))
        }
        b'*' => {
            let last = entries.last()?;
            let words = split_words(last);
            let joined = if words.len() > 1 {
                words[1..].join(" ")
            } else {
                String::new()
            };
            Some((joined, 1, "!*".to_string()))
        }
        b'?' => {
            let close = rest[1..].find('?');
            let (needle, consumed) = match close {
                Some(idx) => (&rest[1..1 + idx], idx + 2),
                None => (&rest[1..], rest.len()),
            };
            if needle.is_empty() {
                return None;
            }
            let designator = format!("!{}", &rest[..consumed]);
            let found = entries.iter().rev().find(|e| e.contains(needle))?.clone();
            Some((found, consumed, designator))
        }
        b'-' if bytes.get(1).is_some_and(u8::is_ascii_digit) => {
            let mut end = 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let n = rest[1..end].parse::<usize>().ok()?;
            if n == 0 || n > entries.len() {
                return None;
            }
            let designator = format!("!{}", &rest[..end]);
            Some((entries[entries.len() - n].clone(), end, designator))
        }
        b'0'..=b'9' => {
            let mut end = 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let n = rest[..end].parse::<usize>().ok()?;
            if n == 0 || n > entries.len() {
                return None;
            }
            let designator = format!("!{}", &rest[..end]);
            Some((entries[n - 1].clone(), end, designator))
        }
        b if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'/' => {
            let mut end = 1;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_whitespace()
                    || matches!(c, b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')' | b'\'' | b'"' | b'`')
                {
                    break;
                }
                end += 1;
            }
            let prefix = &rest[..end];
            let designator = format!("!{prefix}");
            let found = entries.iter().rev().find(|e| e.starts_with(prefix))?.clone();
            Some((found, end, designator))
        }
        _ => None,
    }
}

fn designator_span_len(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    match first {
        b'!' | b'$' | b'*' => Some(1),
        b'?' => Some(rest[1..].find('?').map_or(rest.len(), |idx| idx + 2)),
        b'-' if bytes.get(1).is_some_and(u8::is_ascii_digit) => {
            let mut end = 2;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            Some(end)
        }
        b'0'..=b'9' => {
            let mut end = 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            Some(end)
        }
        b if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'/' => {
            let mut end = 1;
            while end < bytes.len() {
                let c = bytes[end];
                if c.is_ascii_whitespace()
                    || matches!(c, b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')' | b'\'' | b'"' | b'`')
                {
                    break;
                }
                end += 1;
            }
            Some(end)
        }
        _ => None,
    }
}

/// Expand Bash `!` history designators (`!!`, `!$`, `!*`, `!N`, `!-N`, `!prefix`, `!?substr`)
/// and leading quick substitution (`^old^new[^]`).
///
/// Single-quoted regions and `\!` escapes are left untouched, as are standalone `!` negations
/// such as `! true` or `!=`.
pub fn expand_history(input: &str, entries: &[String]) -> HistoryExpandResult {
    let trimmed = input.trim_start();
    if let Some(after_caret) = trimmed.strip_prefix('^')
        && let Some(mid) = after_caret.find('^')
    {
        let old = &after_caret[..mid];
        let rest = &after_caret[mid + 1..];
        let new = rest.split('^').next().unwrap_or(rest);
        let Some(last) = entries.last() else {
            return HistoryExpandResult::Error(format!(
                "nvsh: :s^{old}^{new}: substitution failed"
            ));
        };
        if !last.contains(old) {
            return HistoryExpandResult::Error(format!(
                "nvsh: :s^{old}^{new}: substitution failed"
            ));
        }
        return HistoryExpandResult::Expanded(last.replacen(old, new, 1));
    }

    if !input.contains('!') {
        return HistoryExpandResult::Unchanged;
    }

    let mut out = String::with_capacity(input.len());
    let mut changed = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_boundary = true;
    let mut i = 0usize;
    let bytes = input.as_bytes();

    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();

        if ch == '\'' && !in_double {
            in_single = !in_single;
            prev_boundary = false;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            prev_boundary = false;
            out.push(ch);
            i += ch_len;
            continue;
        }
        if !in_single && ch == '\\' && i + 1 < bytes.len() {
            let next_ch = input[i + 1..].chars().next().unwrap();
            let next_len = next_ch.len_utf8();
            prev_boundary = false;
            out.push(ch);
            out.push(next_ch);
            i += 1 + next_len;
            continue;
        }
        if !in_single && !in_double && ch == '#' && prev_boundary {
            let end = input[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            out.push_str(&input[i..end]);
            i = end;
            prev_boundary = true;
            continue;
        }
        if !in_single && ch == '!' && !input[..i].ends_with("${") {
            let rest = &input[i + 1..];
            if let Some(span_len) = designator_span_len(rest) {
                match expand_bang_token(rest, entries) {
                    Some((expanded, consumed, _)) => {
                        out.push_str(&expanded);
                        i += 1 + consumed;
                        changed = true;
                        prev_boundary = false;
                        continue;
                    }
                    None => {
                        let token = format!("!{}", &rest[..span_len]);
                        return HistoryExpandResult::Error(format!(
                            "nvsh: {token}: event not found"
                        ));
                    }
                }
            }
        }
        prev_boundary = ch.is_whitespace()
            || matches!(ch, ';' | '&' | '|' | '(' | ')' | '<' | '>' | '\n');
        out.push(ch);
        i += ch_len;
    }

    if changed {
        HistoryExpandResult::Expanded(out)
    } else {
        HistoryExpandResult::Unchanged
    }
}

// ============================================================================
// Builtin: history [-c] [-d offset] [-a|-w|-r] [n]
// ============================================================================

#[derive(Default)]
pub struct NvshHistoryCommand {
    clear: bool,
    delete_offset: Option<isize>,
    append_file: bool,
    write_file: bool,
    read_file: bool,
    count: Option<usize>,
}

impl ParseArgs for NvshHistoryCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [-c] [-d offset] [-awr] [n]\n"),
            _ => format!("{name} - Display or manipulate the history list.\n"),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut cmd = Self::default();
        let mut args = invocation.into_args().into_iter();
        let mut end_opts = false;
        while let Some(arg) = args.next() {
            let s = String::from(arg);
            if !end_opts && s == "--" {
                end_opts = true;
                continue;
            }
            if !end_opts && s.starts_with('-') && s.len() > 1 {
                let mut chars = s[1..].chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        'c' => cmd.clear = true,
                        'a' => cmd.append_file = true,
                        'w' => cmd.write_file = true,
                        'r' => cmd.read_file = true,
                        'd' => {
                            let rest: String = chars.collect();
                            let raw = if rest.is_empty() {
                                args.next()
                                    .map(String::from)
                                    .ok_or_else(|| UsageError::new("history: -d: option requires an argument"))?
                            } else {
                                rest
                            };
                            let offset = raw.parse::<isize>().map_err(|_| {
                                UsageError::new(format!("history: {raw}: history position out of range"))
                            })?;
                            cmd.delete_offset = Some(offset);
                            break;
                        }
                        _ => return Err(UsageError::new(format!("history: -{ch}: invalid option"))),
                    }
                }
                continue;
            }
            let n = s
                .parse::<usize>()
                .map_err(|_| UsageError::new(format!("history: {s}: numeric argument required")))?;
            cmd.count = Some(n);
        }
        Ok(cmd)
    }
}

impl Builtin<NvshExtensions> for NvshHistoryCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, NvshExtensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let history: HistoryStore = context
            .shell
            .process_launcher()
            .history
            .clone()
            .unwrap_or_default();

        if self.clear {
            history.clear();
            return Ok(ExecutionResult::new(0));
        }
        if let Some(offset) = self.delete_offset {
            if !history.delete_one_based(offset) {
                let _ = writeln!(
                    context.stderr(),
                    "{}: {offset}: history position out of range",
                    context.command_name
                );
                return Ok(ExecutionResult::new(1));
            }
            return Ok(ExecutionResult::new(0));
        }
        if self.read_file {
            if let Err(err) = history.reload_from_disk() {
                let _ = writeln!(context.stderr(), "{}: {err}", context.command_name);
                return Ok(ExecutionResult::new(1));
            }
            return Ok(ExecutionResult::new(0));
        }
        if self.append_file || self.write_file {
            if let Err(err) = history.flush_to_disk() {
                let _ = writeln!(context.stderr(), "{}: {err}", context.command_name);
                return Ok(ExecutionResult::new(1));
            }
            return Ok(ExecutionResult::new(0));
        }

        let entries = history.entries();
        let start = match self.count {
            Some(n) => entries.len().saturating_sub(n),
            None => 0,
        };
        let mut stdout = context.stdout();
        for (idx, entry) in entries.iter().enumerate().skip(start) {
            let _ = writeln!(stdout, "{:>5}  {}", idx + 1, entry);
        }
        let _ = stdout.flush();
        Ok(ExecutionResult::new(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist() -> Vec<String> {
        vec![
            "git status".to_string(),
            "echo alpha beta".to_string(),
            "ls -la src".to_string(),
        ]
    }

    #[test]
    fn expand_history_covers_bash_designators_and_guards() {
        let h = hist();
        assert_eq!(
            expand_history("!!", &h),
            HistoryExpandResult::Expanded("ls -la src".to_string())
        );
        assert_eq!(
            expand_history("echo !$", &h),
            HistoryExpandResult::Expanded("echo src".to_string())
        );
        assert_eq!(
            expand_history("echo !*", &h),
            HistoryExpandResult::Expanded("echo -la src".to_string())
        );
        assert_eq!(
            expand_history("!1", &h),
            HistoryExpandResult::Expanded("git status".to_string())
        );
        assert_eq!(
            expand_history("!-2", &h),
            HistoryExpandResult::Expanded("echo alpha beta".to_string())
        );
        assert_eq!(
            expand_history("!git", &h),
            HistoryExpandResult::Expanded("git status".to_string())
        );
        assert_eq!(
            expand_history("!?alpha?", &h),
            HistoryExpandResult::Expanded("echo alpha beta".to_string())
        );
        assert_eq!(
            expand_history("^src^lua", &h),
            HistoryExpandResult::Expanded("ls -la lua".to_string())
        );

        // Single quotes, escaped `\!`, negation `! true`, and `!=` stay unchanged.
        assert_eq!(expand_history("echo '!!'", &h), HistoryExpandResult::Unchanged);
        assert_eq!(expand_history("echo \\!!", &h), HistoryExpandResult::Unchanged);
        assert_eq!(expand_history("! true", &h), HistoryExpandResult::Unchanged);
        assert_eq!(expand_history("test a != b", &h), HistoryExpandResult::Unchanged);

        // Missing designators return an event-not-found error.
        assert!(matches!(
            expand_history("!nope", &h),
            HistoryExpandResult::Error(msg) if msg.contains("event not found")
        ));
        assert!(matches!(
            expand_history("!99", &h),
            HistoryExpandResult::Error(msg) if msg.contains("event not found")
        ));
        assert!(matches!(
            expand_history("^missing^new", &h),
            HistoryExpandResult::Error(msg) if msg.contains("substitution failed")
        ));

        // #13: parameter indirection/keys, comments, and apostrophes inside double quotes.
        assert_eq!(
            expand_history("echo ${!var} ${!arr[@]}", &h),
            HistoryExpandResult::Unchanged
        );
        assert_eq!(
            expand_history("echo ok # !nope", &h),
            HistoryExpandResult::Unchanged
        );
        assert_eq!(
            expand_history("# !! ignored comment", &h),
            HistoryExpandResult::Unchanged
        );
        assert_eq!(
            expand_history("echo \"it's\" '!!'", &h),
            HistoryExpandResult::Unchanged
        );
        assert_eq!(
            expand_history("echo \"!!\"", &h),
            HistoryExpandResult::Expanded("echo \"ls -la src\"".to_string())
        );
    }

    #[test]
    fn lsp_helper_accepts_history_designators_only() {
        assert!(is_history_expansion_command("!!"));
        assert!(is_history_expansion_command("!$"));
        assert!(is_history_expansion_command("!*"));
        assert!(is_history_expansion_command("!12"));
        assert!(is_history_expansion_command("!-1"));
        assert!(is_history_expansion_command("!git"));
        assert!(is_history_expansion_command("!?foo?"));
        assert!(is_history_expansion_command("^old^new"));
        assert!(!is_history_expansion_command("!"));
        assert!(!is_history_expansion_command("!="));
        assert!(!is_history_expansion_command("echo"));
    }
}
