use brush_core::builtins::{ContentOptions, ContentType};
use brush_core::extensions::ShellExtensions;
use brush_core::variables::{FormatStyle, ShellValue};
use brush_core::Shell;

use crate::types::PromptHover;

use super::complete::{is_unescaped_at, is_var_name_byte, quote_state_at, QuoteState};
use super::{
    floor_char_boundary, markdown_fence, next_char_boundary, prev_char_boundary,
    resolve_shell_path, truncate_chars, LineIndex,
};

const MAX_HOVER_VALUE_CHARS: usize = 512;

/// Produce Markdown hover documentation for the token under 0-based `(line, col)` byte position.
pub fn hover_prompt<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line: usize,
    col: usize,
) -> Option<PromptHover> {
    let line_index = LineIndex::new(text);
    let line_str = line_index.line_str(text, line)?;
    if line_str.is_empty() {
        return None;
    }

    let clamped_col = floor_char_boundary(line_str, col.min(line_str.len()));
    let probe_col = if clamped_col == line_str.len() {
        // Allow hovering at the exact end of a non-whitespace token (e.g. cursor just after word).
        let prev = prev_char_boundary(line_str, clamped_col)?;
        if line_str[prev..].chars().next()?.is_whitespace() {
            return None;
        }
        prev
    } else {
        clamped_col
    };

    let line_start_byte = line_index.line_start(line)?;
    let probe_byte = line_start_byte + probe_col;

    if let Some((var_name, start_col, end_col)) =
        extract_var_hover_token(text, line_str, line_start_byte, probe_col, probe_byte)
    {
        return hover_variable(shell, var_name, line, start_col, end_col);
    }

    let (word, start_col, end_col) = extract_word_token(line_str, probe_col)?;
    let markdown = resolve_word_hover_markdown(shell, word)?;
    Some(PromptHover {
        markdown,
        start_line: line,
        start_col,
        end_line: line,
        end_col,
    })
}


fn extract_var_hover_token<'a>(
    text: &str,
    line_str: &'a str,
    line_start_byte: usize,
    probe_col: usize,
    probe_byte: usize,
) -> Option<(&'a str, usize, usize)> {
    if quote_state_at(text, probe_byte) == QuoteState::Single {
        return None;
    }

    let bytes = line_str.as_bytes();

    // Check `${NAME...}` containing `probe_col`.
    let mut i = 0;
    while i + 2 <= bytes.len() {
        if bytes[i] == b'$' && bytes[i + 1] == b'{' && is_unescaped_at(text, line_start_byte + i) {
            let mut name_start = i + 2;
            if matches!(bytes.get(name_start), Some(b'#' | b'!')) {
                name_start += 1;
            }
            let mut name_end = name_start;
            while name_end < bytes.len() && is_var_name_byte(bytes[name_end]) {
                name_end += 1;
            }
            let close = line_str[i + 2..]
                .find('}')
                .map(|rel| i + 2 + rel + 1)
                .unwrap_or(name_end);
            if name_end > name_start && probe_col >= i && probe_col < close {
                let name = &line_str[name_start..name_end];
                if name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_' {
                    return Some((name, i, close));
                }
            }
            i = close.max(i + 2);
            continue;
        }
        i += 1;
    }

    // Check `$NAME` containing `probe_col`.
    if bytes.get(probe_col) == Some(&b'$') && is_unescaped_at(text, line_start_byte + probe_col) {
        let name_start = probe_col + 1;
        let mut name_end = name_start;
        while name_end < bytes.len() && is_var_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        if name_end > name_start {
            let name = &line_str[name_start..name_end];
            if name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_' {
                return Some((name, probe_col, name_end));
            }
        }
    }

    if bytes.get(probe_col).is_some_and(|&b| is_var_name_byte(b)) {
        let mut name_start = probe_col;
        while name_start > 0 && is_var_name_byte(bytes[name_start - 1]) {
            name_start -= 1;
        }
        let mut name_end = probe_col + 1;
        while name_end < bytes.len() && is_var_name_byte(bytes[name_end]) {
            name_end += 1;
        }
        if name_start >= 1
            && bytes[name_start - 1] == b'$'
            && is_unescaped_at(text, line_start_byte + name_start - 1)
        {
            let name = &line_str[name_start..name_end];
            if name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_' {
                return Some((name, name_start - 1, name_end));
            }
        }
    }

    None
}

fn is_word_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '"' | '\'' | '`')
}

fn extract_word_token(line_str: &str, probe_col: usize) -> Option<(&str, usize, usize)> {
    let ch = line_str.get(probe_col..)?.chars().next()?;
    if is_word_delimiter(ch) {
        return None;
    }

    let mut start = probe_col;
    while let Some(prev) = prev_char_boundary(line_str, start) {
        let prev_ch = line_str[prev..].chars().next()?;
        if is_word_delimiter(prev_ch) {
            break;
        }
        start = prev;
    }

    let mut end = next_char_boundary(line_str, probe_col);
    while end < line_str.len() {
        let next_ch = line_str[end..].chars().next()?;
        if is_word_delimiter(next_ch) {
            break;
        }
        end = next_char_boundary(line_str, end);
    }

    if start < end {
        Some((&line_str[start..end], start, end))
    } else {
        None
    }
}

fn hover_variable<SE: ShellExtensions>(
    shell: &Shell<SE>,
    name: &str,
    line: usize,
    start_col: usize,
    end_col: usize,
) -> Option<PromptHover> {
    let var = shell.env_var(name)?;
    let resolved = var.resolve_value(shell);

    let mut attrs = Vec::new();
    match &resolved {
        ShellValue::String(_) => attrs.push("string"),
        ShellValue::IndexedArray(_) => attrs.push("indexed array"),
        ShellValue::AssociativeArray(_) => attrs.push("associative array"),
        ShellValue::Unset(_) => attrs.push("unset"),
        ShellValue::Dynamic { .. } => attrs.push("dynamic"),
    }
    if var.is_exported() {
        attrs.push("exported");
    }
    if var.is_readonly() {
        attrs.push("readonly");
    }
    if var.is_treated_as_integer() {
        attrs.push("integer");
    }
    if var.is_treated_as_nameref() {
        attrs.push("nameref");
    }

    let raw_value = match &resolved {
        ShellValue::String(s) => s.clone(),
        ShellValue::IndexedArray(_) | ShellValue::AssociativeArray(_) => resolved
            .format(FormatStyle::DeclarePrint, shell)
            .map(|c| c.into_owned())
            .unwrap_or_default(),
        ShellValue::Unset(_) => String::new(),
        ShellValue::Dynamic { .. } => String::new(),
    };

    let display_value = truncate_chars(&raw_value, MAX_HOVER_VALUE_CHARS);
    let attr_str = attrs.join(", ");
    let markdown = if resolved.is_set() {
        let fence = markdown_fence(&display_value);
        format!("**Variable** `${name}` *({attr_str})*\n\n{fence}text\n{display_value}\n{fence}")
    } else {
        format!("**Variable** `${name}` *({attr_str})*")
    };

    Some(PromptHover {
        markdown,
        start_line: line,
        start_col,
        end_line: line,
        end_col,
    })
}

fn resolve_word_hover_markdown<SE: ShellExtensions>(
    shell: &Shell<SE>,
    word: &str,
) -> Option<String> {
    if let Some(expansion) = shell.aliases().get(word) {
        let preview = truncate_chars(expansion, MAX_HOVER_VALUE_CHARS);
        let fence = markdown_fence(&preview);
        return Some(format!(
            "**Alias** `{word}`\n\n{fence}sh\n{preview}\n{fence}"
        ));
    }

    if let Some(func) = shell.funcs().get(word) {
        let def = func.definition().to_string();
        let preview = truncate_chars(def.trim(), MAX_HOVER_VALUE_CHARS);
        let fence = markdown_fence(&preview);
        return Some(format!(
            "**Function** `{word}`\n\n{fence}sh\n{preview}\n{fence}"
        ));
    }

    if let Some(builtin) = shell.builtins().get(word)
        && builtin.is_enabled()
    {
        let opts = ContentOptions::default();
        let usage = builtin
            .content(word, ContentType::ShortUsage, &opts)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let desc = builtin
            .content(word, ContentType::ShortDescription, &opts)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let mut md = format!("**Builtin** `{word}`");
        if let Some(u) = usage {
            md.push_str(&format!("\n\nUsage: `{u}`"));
        }
        if let Some(d) = desc {
            md.push_str(&format!("\n\n{d}"));
        }
        return Some(md);
    }

    if shell.is_keyword(word) {
        return Some(format!("**Keyword** `{word}` — shell reserved word"));
    }

    if !word.contains('/')
        && let Some(path) = shell.find_first_executable_in_path(word)
    {
        return Some(format!(
            "**Command** `{word}`\n\nPath: `{}`",
            path.to_string_lossy()
        ));
    }

    let resolved = resolve_shell_path(shell, word);
    if let Ok(sym_meta) = std::fs::symlink_metadata(&resolved) {
        let display_path = resolved.to_string_lossy();
        if sym_meta.file_type().is_symlink() {
            let target = std::fs::read_link(&resolved)
                .map(|t| t.to_string_lossy().into_owned())
                .unwrap_or_default();
            let kind = if resolved.is_dir() {
                "Symlink (directory)"
            } else {
                "Symlink"
            };
            return Some(format!(
                "**{kind}** `{word}`\n\nPath: `{display_path}` -> `{target}`"
            ));
        }
        if sym_meta.is_dir() {
            return Some(format!(
                "**Directory** `{word}`\n\nPath: `{display_path}`"
            ));
        }
        let size = sym_meta.len();
        return Some(format!(
            "**File** `{word}`\n\nPath: `{display_path}` ({size} bytes)"
        ));
    }

    None
}


