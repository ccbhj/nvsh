use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use brush_core::completion::{SpecName, SpecialSpec};
use brush_core::extensions::ShellExtensions;
use brush_core::variables::{FormatStyle, ShellValue, ShellVariable};
use brush_core::Shell;
use brush_parser::unquote_str;

use crate::types::PromptCompletionItem;

use super::{
    LineIndex, floor_char_boundary, resolve_shell_path, single_line_replacement_span,
    truncate_chars, KIND_FILE, KIND_FOLDER, KIND_FUNCTION, KIND_KEYWORD, KIND_MODULE, KIND_TEXT,
    KIND_VALUE, KIND_VARIABLE, SHELL_KEYWORDS,
};

const MAX_COMPLETION_ITEMS: usize = 200;
const COMMAND_PREFIX_KEYWORDS: &[&str] = &["!", "then", "do", "else", "elif", "time", "coproc"];

/// Generate completion candidates for the Active Prompt at 0-based `(line, col)` byte position.
pub async fn complete_prompt<SE: ShellExtensions>(
    shell: &mut Shell<SE>,
    text: &str,
    line: usize,
    col: usize,
) -> Vec<PromptCompletionItem> {
    let line_index = LineIndex::new(text);
    let cursor_byte = line_index.line_col_to_byte(text, line, col);

    if let Some(var_span) = detect_var_completion_at(text, cursor_byte) {
        return complete_variables(shell, text, &line_index, &var_span);
    }

    let saved_status = shell.save_command_status();
    let brush_completions = shell.complete(text, cursor_byte).await;
    shell.restore_command_status(saved_status);

    let Ok(completions) = brush_completions else {
        return Vec::new();
    };

    let start_byte = completions.insertion_index.min(text.len());
    let end_byte = completions
        .insertion_index
        .saturating_add(completions.delete_count)
        .min(text.len());
    let (rep_line, start_col, end_col) =
        single_line_replacement_span(text, &line_index, start_byte, end_byte);

    let word_prefix = text.get(start_byte..end_byte).unwrap_or("");
    let ctx = analyze_command_context(text, cursor_byte);
    let has_custom_spec = ctx.command_name.as_deref().is_some_and(|cmd| {
        shell
            .completion_config()
            .get(SpecName::Command(cmd))
            .is_some()
    });
    let has_initial_spec = shell
        .completion_config()
        .get(SpecName::Special(SpecialSpec::InitialWord))
        .is_some();

    // `brush-core`'s basic lookup strips an open quote before checking `$VAR` prefixes, so it
    // can emit variable completions inside single quotes where bash never expands variables.
    if quote_state_at(text, cursor_byte) == QuoteState::Single
        && !has_custom_spec
        && !has_initial_spec
        && !completions.options.treat_as_filenames
    {
        return Vec::new();
    }

    let mut raw_candidates = completions.candidates;

    // `brush-core`'s basic lookup only runs command lookup when cword == Some(0) and token != "".
    // Supplement command candidates in command positions after `|`, `&&`, `||`, `;`, `\n`, etc.
    let mut path_execs: HashMap<String, PathBuf> = HashMap::new();
    let complete_commands =
        ctx.is_command_position && !has_initial_spec && !word_prefix.contains('/');

    if complete_commands {
        let case_insensitive = shell.options().case_insensitive_pathname_expansion;
        for path in shell.find_executables_in_path_with_prefix(word_prefix, case_insensitive) {
            if let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) {
                path_execs.entry(name).or_insert(path);
            }
        }

        // Merge aliases, keywords, functions, enabled builtins, and PATH executables so command
        // positions after pipes, lists, and newlines get full shell completion too.
        for name in shell.aliases().keys() {
            if name.starts_with(word_prefix) {
                raw_candidates.push(name.clone());
            }
        }
        for &kw in SHELL_KEYWORDS {
            if shell.is_keyword(kw) && kw.starts_with(word_prefix) {
                raw_candidates.push(kw.to_string());
            }
        }
        for (name, _) in shell.funcs().iter() {
            if name.starts_with(word_prefix) {
                raw_candidates.push(name.clone());
            }
        }
        for (name, reg) in shell.builtins().iter() {
            if reg.is_enabled() && name.starts_with(word_prefix) {
                raw_candidates.push(name.to_string());
            }
        }
        for name in path_execs.keys() {
            raw_candidates.push(name.clone());
        }
    }

    // For `cd`/`pushd`/`rmdir` without a custom completion spec, restrict candidates to directories.
    let dir_only = !ctx.is_command_position
        && !has_custom_spec
        && matches!(ctx.command_name.as_deref(), Some("cd" | "pushd" | "rmdir"));

    if dir_only {
        raw_candidates.retain(|cand| is_dir_candidate(shell, cand));
    }

    let mut seen = HashSet::with_capacity(raw_candidates.len().min(MAX_COMPLETION_ITEMS * 2));
    let mut classified: Vec<(u8, PromptCompletionItem)> = Vec::new();

    for cand in raw_candidates {
        let (tier, item) = classify_completion_candidate(
            shell,
            cand,
            complete_commands,
            completions.options.treat_as_filenames,
            &path_execs,
            rep_line,
            start_col,
            end_col,
        );
        if seen.insert(item.insert_text.clone()) {
            classified.push((tier, item));
        }
    }

    if !has_custom_spec {
        classified.sort_by(|(tier_a, a), (tier_b, b)| {
            tier_a
                .cmp(tier_b)
                .then_with(|| a.label.cmp(&b.label))
        });
    }

    classified
        .into_iter()
        .take(MAX_COMPLETION_ITEMS)
        .map(|(_, item)| item)
        .collect()
}


struct VarCompletionSpan<'a> {
    start_byte: usize,
    end_byte: usize,
    prefix: &'a str,
    braced: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QuoteState {
    None,
    Single,
    Double,
}

pub(super) fn quote_state_at(text: &str, byte_offset: usize) -> QuoteState {
    let prefix = &text[..floor_char_boundary(text, byte_offset)];
    let mut state = QuoteState::None;
    let mut escaped = false;
    for ch in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match state {
            QuoteState::None => match ch {
                '\\' => escaped = true,
                '\'' => state = QuoteState::Single,
                '"' => state = QuoteState::Double,
                _ => {}
            },
            QuoteState::Single => {
                if ch == '\'' {
                    state = QuoteState::None;
                }
            }
            QuoteState::Double => match ch {
                '\\' => escaped = true,
                '"' => state = QuoteState::None,
                _ => {}
            },
        }
    }
    state
}

pub(super) fn is_var_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(super) fn is_unescaped_at(text: &str, idx: usize) -> bool {
    let bs = text.as_bytes()[..idx]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    bs % 2 == 0
}

fn detect_var_completion_at<'a>(text: &'a str, cursor_byte: usize) -> Option<VarCompletionSpan<'a>> {
    if quote_state_at(text, cursor_byte) == QuoteState::Single {
        return None;
    }

    let bytes = text.as_bytes();
    let mut name_start = cursor_byte;
    while name_start > 0 && is_var_name_byte(bytes[name_start - 1]) {
        name_start -= 1;
    }

    if name_start >= 2
        && &bytes[name_start - 2..name_start] == b"${"
        && is_unescaped_at(text, name_start - 2)
    {
        let start_byte = name_start - 2;
        let end_byte = if bytes.get(cursor_byte) == Some(&b'}') {
            cursor_byte + 1
        } else {
            cursor_byte
        };
        return Some(VarCompletionSpan {
            start_byte,
            end_byte,
            prefix: &text[name_start..cursor_byte],
            braced: true,
        });
    }

    if name_start >= 1
        && bytes[name_start - 1] == b'$'
        && is_unescaped_at(text, name_start - 1)
    {
        // Don't hijack `$(` or `$'` when prefix is empty and cursor is right after `$`.
        let next = bytes.get(cursor_byte).copied();
        if name_start == cursor_byte && matches!(next, Some(b'(' | b'\'' | b'{')) {
            return None;
        }
        return Some(VarCompletionSpan {
            start_byte: name_start - 1,
            end_byte: cursor_byte,
            prefix: &text[name_start..cursor_byte],
            braced: false,
        });
    }

    None
}

fn complete_variables<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    span: &VarCompletionSpan<'_>,
) -> Vec<PromptCompletionItem> {
    let (rep_line, start_col, end_col) =
        single_line_replacement_span(text, line_index, span.start_byte, span.end_byte);

    let mut entries: Vec<(&String, &ShellVariable)> = shell
        .env()
        .iter()
        .filter(|(name, var)| name.starts_with(span.prefix) && var.is_enumerable())
        .collect();
    entries.sort_by_key(|(a, _)| *a);

    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for (name, var) in entries {
        if !seen.insert(name.as_str()) {
            continue;
        }
        let formatted = if span.braced {
            format!("${{{name}}}")
        } else {
            format!("${name}")
        };
        let detail = Some(format_var_completion_detail(shell, var));
        items.push(PromptCompletionItem {
            label: formatted.clone(),
            kind: KIND_VARIABLE,
            detail,
            insert_text: formatted,
            line: rep_line,
            start_col,
            end_col,
        });
        if items.len() >= MAX_COMPLETION_ITEMS {
            break;
        }
    }
    items
}

fn format_var_completion_detail<SE: ShellExtensions>(
    shell: &Shell<SE>,
    var: &ShellVariable,
) -> String {
    let resolved = var.resolve_value(shell);
    let preview = match &resolved {
        ShellValue::String(s) => truncate_chars(s, 64),
        ShellValue::IndexedArray(_) | ShellValue::AssociativeArray(_) => {
            let formatted = resolved
                .format(FormatStyle::DeclarePrint, shell)
                .map(|c| c.into_owned())
                .unwrap_or_default();
            truncate_chars(&formatted, 64)
        }
        ShellValue::Unset(_) => "(unset)".to_string(),
        ShellValue::Dynamic { .. } => String::new(),
    };
    let tag = if var.is_exported() { "env" } else { "var" };
    if preview.is_empty() {
        tag.to_string()
    } else {
        format!("{tag}: {preview}")
    }
}

struct CommandContext {
    is_command_position: bool,
    command_name: Option<String>,
}

pub(super) fn is_shell_assignment(word: &str) -> bool {
    let Some((lhs, _)) = word.split_once('=') else {
        return false;
    };
    let lhs = lhs.strip_suffix('+').unwrap_or(lhs);
    let mut bytes = lhs.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_') && bytes.all(is_var_name_byte)
}

fn analyze_command_context(text: &str, cursor_byte: usize) -> CommandContext {
    let prefix = &text[..floor_char_boundary(text, cursor_byte)];
    let mut completed_words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut quote = QuoteState::None;
    let mut escaped = false;
    let mut in_comment = false;

    for ch in prefix.chars() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                completed_words.clear();
                current.clear();
            }
            continue;
        }

        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }

        match quote {
            QuoteState::Single => {
                if ch == '\'' {
                    quote = QuoteState::None;
                }
                current.push(ch);
            }
            QuoteState::Double => {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    quote = QuoteState::None;
                }
                current.push(ch);
            }
            QuoteState::None => match ch {
                '\\' => escaped = true,
                '\'' => {
                    quote = QuoteState::Single;
                    current.push(ch);
                }
                '"' => {
                    quote = QuoteState::Double;
                    current.push(ch);
                }
                '#' if current.is_empty() => {
                    in_comment = true;
                }
                ';' | '|' | '&' | '\n' | '(' | '{' => {
                    completed_words.clear();
                    current.clear();
                }
                c if c.is_ascii_whitespace() => {
                    if !current.is_empty() {
                        completed_words.push(std::mem::take(&mut current));
                    }
                }
                c => current.push(c),
            },
        }
    }

    for word in &completed_words {
        if COMMAND_PREFIX_KEYWORDS.contains(&word.as_str()) || is_shell_assignment(word) {
            continue;
        }
        return CommandContext {
            is_command_position: false,
            command_name: Some(unquote_str(word)),
        };
    }

    CommandContext {
        is_command_position: true,
        command_name: None,
    }
}

fn is_dir_candidate<SE: ShellExtensions>(shell: &Shell<SE>, cand: &str) -> bool {
    if cand.ends_with('/') {
        return true;
    }
    let unquoted = unquote_str(cand);
    resolve_shell_path(shell, &unquoted).is_dir()
}

fn ensure_trailing_slash(s: String) -> String {
    if s.ends_with('/') {
        s
    } else {
        format!("{s}/")
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_completion_candidate<SE: ShellExtensions>(
    shell: &Shell<SE>,
    cand: String,
    is_command_position: bool,
    treat_as_filenames: bool,
    path_execs: &HashMap<String, PathBuf>,
    line: usize,
    start_col: usize,
    end_col: usize,
) -> (u8, PromptCompletionItem) {
    if is_command_position {
        if let Some(expansion) = shell.aliases().get(&cand) {
            return (
                0,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_VALUE,
                    detail: Some(format!("alias: {expansion}")),
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
        if shell.funcs().get(&cand).is_some() {
            return (
                1,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_FUNCTION,
                    detail: Some("function".to_string()),
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
        if shell
            .builtins()
            .get(&cand)
            .is_some_and(|reg| reg.is_enabled())
        {
            return (
                2,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_KEYWORD,
                    detail: Some("builtin".to_string()),
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
        if shell.is_keyword(&cand) {
            return (
                2,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_KEYWORD,
                    detail: Some("keyword".to_string()),
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
        if let Some(path) = path_execs.get(&cand) {
            return (
                3,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_MODULE,
                    detail: Some(path.to_string_lossy().into_owned()),
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
    }

    if treat_as_filenames {
        if is_dir_candidate(shell, &cand) {
            let formatted = ensure_trailing_slash(cand);
            return (
                4,
                PromptCompletionItem {
                    label: formatted.clone(),
                    kind: KIND_FOLDER,
                    detail: Some("directory".to_string()),
                    insert_text: formatted,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
        let unquoted = unquote_str(&cand);
        if resolve_shell_path(shell, &unquoted).exists() {
            return (
                5,
                PromptCompletionItem {
                    label: cand.clone(),
                    kind: KIND_FILE,
                    detail: None,
                    insert_text: cand,
                    line,
                    start_col,
                    end_col,
                },
            );
        }
    }

    (
        6,
        PromptCompletionItem {
            label: cand.clone(),
            kind: KIND_TEXT,
            detail: None,
            insert_text: cand,
            line,
            start_col,
            end_col,
        },
    )
}

// ============================================================================
// Diagnostics Helpers
// ============================================================================


