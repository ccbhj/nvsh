use std::collections::HashSet;

use brush_core::extensions::ShellExtensions;
use brush_core::Shell;

use crate::types::PromptSemanticToken;

use super::diagnose::{command_exists_in_shell, is_dynamic_command_word};
use super::{LineIndex, SHELL_KEYWORDS};

// LSP legend indices — must stay 1-to-1 with `SEMANTIC_TOKEN_TYPES` in `lua/nvsh/lsp.lua`.
pub const TOK_KEYWORD: u32 = 0;
pub const TOK_FUNCTION: u32 = 1;
pub const TOK_OPERATOR: u32 = 2;
pub const TOK_VARIABLE: u32 = 3;
pub const TOK_STRING: u32 = 4;
pub const TOK_COMMENT: u32 = 5;
pub const TOK_PARAMETER: u32 = 6;
pub const TOK_NUMBER: u32 = 7;

// LSP legend modifier bitmask — must stay 1-to-1 with `SEMANTIC_TOKEN_MODIFIERS` in `lua/nvsh/lsp.lua`.
pub const MOD_DEFAULT_LIBRARY: u32 = 1 << 0;
pub const MOD_UNKNOWN: u32 = 1 << 1;

struct HeredocPending {
    delim: String,
    strip_tabs: bool,
    quoted: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CasePhase {
    WaitIn,
    Pattern,
    Body,
}

fn parse_heredoc_delim(bytes: &[u8], text: &str, start: usize) -> Option<(String, bool, usize)> {
    let mut i = start;
    let mut delim = String::new();
    let mut quoted = false;
    while i < bytes.len() {
        let ch = text[i..].chars().next()?;
        let ch_len = ch.len_utf8();
        match ch {
            '\\' => {
                quoted = true;
                i += ch_len;
                if i < bytes.len() {
                    let next = text[i..].chars().next()?;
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
                    let next = text[i..].chars().next()?;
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
                    let next = text[i..].chars().next()?;
                    i += next.len_utf8();
                    if next == '"' {
                        break;
                    }
                    if next == '\\' && i < bytes.len() {
                        let esc = text[i..].chars().next()?;
                        if matches!(esc, '"' | '\\' | '$' | '`') {
                            delim.push(esc);
                            i += esc.len_utf8();
                            continue;
                        }
                    }
                    delim.push(next);
                }
            }
            c if c.is_ascii_whitespace() || match_operator(bytes, i).is_some() => break,
            _ => {
                delim.push(ch);
                i += ch_len;
            }
        }
    }
    if delim.is_empty() {
        None
    } else {
        Some((delim, quoted, i))
    }
}

fn scan_heredoc_bodies(
    bytes: &[u8],
    text: &str,
    mut i: usize,
    specs: &[HeredocPending],
    line_index: &LineIndex,
    tokens: &mut Vec<PromptSemanticToken>,
) -> usize {
    let len = bytes.len();
    for spec in specs {
        while i < len {
            let line_start = i;
            let mut line_end = i;
            while line_end < len && bytes[line_end] != b'\n' && bytes[line_end] != b'\r' {
                line_end += 1;
            }
            let line = &text[line_start..line_end];
            let candidate = if spec.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line
            };
            let is_end = candidate == spec.delim;
            if is_end {
                let lead_tabs = line.len() - candidate.len();
                push_multiline_span(
                    tokens,
                    text,
                    line_index,
                    line_start + lead_tabs,
                    line_end,
                    TOK_KEYWORD,
                    0,
                );
            } else if spec.quoted {
                push_multiline_span(tokens, text, line_index, line_start, line_end, TOK_STRING, 0);
            } else {
                let mut seg_start = line_start;
                let mut j = line_start;
                while j < line_end {
                    if bytes[j] == b'\\' && j + 1 < line_end {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'$'
                        && let Some(var_end) = scan_dollar_var(bytes, j)
                    {
                        let var_end = var_end.min(line_end);
                        if j > seg_start {
                            push_multiline_span(
                                tokens,
                                text,
                                line_index,
                                seg_start,
                                j,
                                TOK_STRING,
                                0,
                            );
                        }
                        push_multiline_span(tokens, text, line_index, j, var_end, TOK_VARIABLE, 0);
                        j = var_end;
                        seg_start = j;
                        continue;
                    }
                    j += 1;
                }
                if line_end > seg_start {
                    push_multiline_span(
                        tokens,
                        text,
                        line_index,
                        seg_start,
                        line_end,
                        TOK_STRING,
                        0,
                    );
                }
            }
            i = line_end;
            if i < len && bytes[i] == b'\r' {
                i += 1;
            }
            if i < len && bytes[i] == b'\n' {
                i += 1;
            }
            if is_end {
                break;
            }
        }
    }
    i
}

/// Compute LSP semantic tokens over the **Active Prompt** using a resilient single-pass scanner
/// that never fails on incomplete quotes, trailing backslashes, or partial input.
pub fn semantic_tokens_prompt<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    cursor_line: Option<usize>,
    cursor_col: Option<usize>,
) -> Vec<PromptSemanticToken> {
    if text.is_empty() {
        return Vec::new();
    }

    let line_index = LineIndex::new(text);
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut local_funcs: HashSet<&str> = HashSet::new();
    let mut pending_heredocs: Vec<HeredocPending> = Vec::new();
    let mut case_stack: Vec<CasePhase> = Vec::new();

    let mut i = 0usize;
    let mut cmd_pos = true;
    let mut expect_redir_target = false;
    let mut expect_heredoc_delim: Option<bool> = None;
    let mut expect_func_name = false;
    let mut expect_in_keyword = false;
    let mut in_test_bracket = false;

    while i < len {
        let b = bytes[i];

        // Spaces and tabs
        if b == b' ' || b == b'\t' || b == b'\r' {
            i += 1;
            continue;
        }

        // Line continuation backslash + newline
        if b == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                i,
                i + 1,
                TOK_OPERATOR,
                0,
            );
            i += 2;
            continue;
        }

        // Newline resets command position (unless inside a `case` pattern list) and consumes heredocs.
        if b == b'\n' {
            i += 1;
            if !pending_heredocs.is_empty() {
                let specs = std::mem::take(&mut pending_heredocs);
                i = scan_heredoc_bodies(bytes, text, i, &specs, &line_index, &mut tokens);
            }
            let in_case_pattern = case_stack.last() == Some(&CasePhase::Pattern);
            cmd_pos = !in_case_pattern;
            expect_redir_target = false;
            expect_heredoc_delim = None;
            expect_func_name = false;
            expect_in_keyword = false;
            in_test_bracket = false;
            continue;
        }

        // Comment at token boundary
        if b == b'#' {
            let mut end = i;
            while end < len && bytes[end] != b'\n' && bytes[end] != b'\r' {
                end += 1;
            }
            push_multiline_span(&mut tokens, text, &line_index, i, end, TOK_COMMENT, 0);
            i = end;
            continue;
        }

        // Heredoc delimiter right after `<<` or `<<-` (preserves `cmd_pos`).
        if let Some(strip_tabs) = expect_heredoc_delim {
            expect_heredoc_delim = None;
            expect_redir_target = false;
            if let Some((delim, quoted, end)) = parse_heredoc_delim(bytes, text, i) {
                push_multiline_span(&mut tokens, text, &line_index, i, end, TOK_STRING, 0);
                pending_heredocs.push(HeredocPending {
                    delim,
                    strip_tabs,
                    quoted,
                });
                i = end;
                continue;
            }
        }

        // Optional fd prefix attached to a redirection operator (e.g. `2>&1`, `2>/dev/null`).
        if b.is_ascii_digit() {
            let mut j = i;
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Some(op) = match_operator(bytes, j)
                && is_redir_op(op)
            {
                let op_end = j + op.len();
                push_multiline_span(&mut tokens, text, &line_index, i, op_end, TOK_OPERATOR, 0);
                if matches!(op, "<<" | "<<-") {
                    expect_heredoc_delim = Some(op == "<<-");
                }
                expect_redir_target = true;
                i = op_end;
                continue;
            }
        }

        // Operators and redirections
        if let Some(op) = match_operator(bytes, i) {
            let op_end = i + op.len();
            push_multiline_span(&mut tokens, text, &line_index, i, op_end, TOK_OPERATOR, 0);
            if is_redir_op(op) {
                if matches!(op, "<<" | "<<-") {
                    expect_heredoc_delim = Some(op == "<<-");
                }
                expect_redir_target = true;
            } else if matches!(op, ";;" | ";&" | ";;&") && case_stack.last() == Some(&CasePhase::Body)
            {
                if let Some(top) = case_stack.last_mut() {
                    *top = CasePhase::Pattern;
                }
                cmd_pos = false;
                expect_redir_target = false;
                expect_func_name = false;
                expect_in_keyword = false;
                in_test_bracket = false;
            } else if op == ")" && case_stack.last() == Some(&CasePhase::Pattern) {
                if let Some(top) = case_stack.last_mut() {
                    *top = CasePhase::Body;
                }
                cmd_pos = true;
                expect_redir_target = false;
                expect_func_name = false;
                expect_in_keyword = false;
                in_test_bracket = false;
            } else if op == "(" && case_stack.last() == Some(&CasePhase::Pattern) {
                // Optional leading `(` in POSIX case pattern list.
            } else if is_cmd_sep_op(op) && case_stack.last() != Some(&CasePhase::Pattern) {
                cmd_pos = true;
                expect_redir_target = false;
                expect_func_name = false;
                expect_in_keyword = false;
                in_test_bracket = false;
            }
            i = op_end;
            continue;
        }

        // Check command-position assignment `NAME=value` or `NAME+=value`.
        if cmd_pos
            && !expect_redir_target
            && !expect_func_name
            && let Some((name_end, op_end)) = match_assignment_prefix(bytes, i)
        {
            push_multiline_span(&mut tokens, text, &line_index, i, name_end, TOK_VARIABLE, 0);
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                name_end,
                op_end,
                TOK_OPERATOR,
                0,
            );
            i = scan_word_value(bytes, op_end, text, &line_index, &mut tokens);
            continue;
        }

        // Quoted/expanded standalone word start
        if b == b'\'' || b == b'"' || (b == b'$' && i + 1 < len && bytes[i + 1] == b'\'') {
            let was_redir = expect_redir_target;
            if was_redir {
                expect_redir_target = false;
            } else if cmd_pos {
                cmd_pos = false;
            }
            i = scan_word_value(bytes, i, text, &line_index, &mut tokens);
            continue;
        }

        // General unquoted word (may still contain embedded quotes or `$VAR`).
        // Check `has_special` before `word_end == word_start` so leading `$HOME` / `${USER}` /
        // `$MY_CMD` are scanned as variables instead of dropped or flagged unknown.
        let word_start = i;
        let (word_end, has_special) = scan_word_extent(bytes, i);
        if has_special {
            let was_redir = expect_redir_target;
            if was_redir {
                expect_redir_target = false;
            } else if cmd_pos {
                cmd_pos = false;
            }
            i = scan_word_value(bytes, word_start, text, &line_index, &mut tokens);
            continue;
        }
        if word_end == word_start {
            i += 1;
            continue;
        }

        let word = &text[word_start..word_end];

        // Redirection target consumes only `expect_redir_target`, preserving `cmd_pos`.
        if expect_redir_target {
            expect_redir_target = false;
            classify_arg_word(word, word_start, word_end, text, &line_index, &mut tokens);
            i = word_end;
            continue;
        }

        // `case` arm pattern words must not be classified as unknown commands.
        if case_stack.last() == Some(&CasePhase::Pattern) {
            if word == "esac" {
                push_multiline_span(
                    &mut tokens,
                    text,
                    &line_index,
                    word_start,
                    word_end,
                    TOK_KEYWORD,
                    0,
                );
                case_stack.pop();
            }
            cmd_pos = false;
            i = word_end;
            continue;
        }

        // Function name after `function` keyword.
        if expect_func_name {
            local_funcs.insert(word);
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_FUNCTION,
                0,
            );
            expect_func_name = false;
            cmd_pos = true;
            i = word_end;
            continue;
        }

        // `foo()` function definition syntax in command position.
        if cmd_pos && is_valid_ident(word) && followed_by_empty_parens(bytes, word_end) {
            local_funcs.insert(word);
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_FUNCTION,
                0,
            );
            cmd_pos = false;
            i = word_end;
            continue;
        }

        // `in` keyword inside `for`/`select`/`case` headers.
        if expect_in_keyword && word == "in" {
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_KEYWORD,
                0,
            );
            if case_stack.last() == Some(&CasePhase::WaitIn)
                && let Some(top) = case_stack.last_mut()
            {
                *top = CasePhase::Pattern;
            }
            expect_in_keyword = false;
            cmd_pos = false;
            i = word_end;
            continue;
        }

        // `]]` closing a `[[` test command.
        if in_test_bracket && word == "]]" {
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_KEYWORD,
                0,
            );
            in_test_bracket = false;
            cmd_pos = false;
            i = word_end;
            continue;
        }

        // Keywords in command position.
        if cmd_pos && SHELL_KEYWORDS.contains(&word) {
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_KEYWORD,
                0,
            );
            match word {
                "function" => {
                    expect_func_name = true;
                    cmd_pos = false;
                }
                "case" => {
                    case_stack.push(CasePhase::WaitIn);
                    expect_in_keyword = true;
                    cmd_pos = false;
                }
                "esac" => {
                    if !case_stack.is_empty() {
                        case_stack.pop();
                    }
                    cmd_pos = false;
                }
                "for" | "select" => {
                    expect_in_keyword = true;
                    cmd_pos = false;
                }
                "[[" => {
                    in_test_bracket = true;
                    cmd_pos = false;
                }
                "if" | "then" | "else" | "elif" | "do" | "while" | "until" | "!" | "{" | "time"
                | "coproc" => {
                    cmd_pos = true;
                }
                _ => {
                    cmd_pos = false;
                }
            }
            i = word_end;
            continue;
        }

        // Command word in command position.
        if cmd_pos && !is_dynamic_command_word(word) {
            cmd_pos = false;
            let is_builtin_or_alias = shell.aliases().contains_key(word)
                || shell
                    .builtins()
                    .get(word)
                    .is_some_and(|reg| reg.is_enabled());
            let modifier = if is_builtin_or_alias {
                MOD_DEFAULT_LIBRARY
            } else if cursor_on_word(
                &line_index,
                text,
                word_start,
                word_end,
                cursor_line,
                cursor_col,
            ) || command_exists_in_shell(shell, word, &local_funcs)
            {
                0
            } else {
                MOD_UNKNOWN
            };
            push_multiline_span(
                &mut tokens,
                text,
                &line_index,
                word_start,
                word_end,
                TOK_FUNCTION,
                modifier,
            );
            i = word_end;
            continue;
        }

        cmd_pos = false;
        classify_arg_word(word, word_start, word_end, text, &line_index, &mut tokens);
        i = word_end;
    }

    finalize_tokens(tokens, text, &line_index)
}

fn cursor_on_word(
    line_index: &LineIndex,
    text: &str,
    word_start: usize,
    word_end: usize,
    cursor_line: Option<usize>,
    cursor_col: Option<usize>,
) -> bool {
    let (Some(cl), Some(cc)) = (cursor_line, cursor_col) else {
        return false;
    };
    let (sl, sc) = line_index.byte_to_line_col(text, word_start);
    let (el, ec) = line_index.byte_to_line_col(text, word_end);
    sl == el && cl == sl && cc >= sc && cc <= ec
}

fn classify_arg_word(
    word: &str,
    start: usize,
    end: usize,
    text: &str,
    line_index: &LineIndex,
    tokens: &mut Vec<PromptSemanticToken>,
) {
    if word.starts_with('-') && word.len() > 1 {
        push_multiline_span(tokens, text, line_index, start, end, TOK_PARAMETER, 0);
    } else if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
        push_multiline_span(tokens, text, line_index, start, end, TOK_NUMBER, 0);
    }
}

fn match_operator(bytes: &[u8], i: usize) -> Option<&'static str> {
    let rest = bytes.get(i..)?;
    if rest.starts_with(b"<<<") {
        Some("<<<")
    } else if rest.starts_with(b"<<-") {
        Some("<<-")
    } else if rest.starts_with(b";;&") {
        Some(";;&")
    } else if rest.starts_with(b"&&") {
        Some("&&")
    } else if rest.starts_with(b"||") {
        Some("||")
    } else if rest.starts_with(b"|&") {
        Some("|&")
    } else if rest.starts_with(b";;") {
        Some(";;")
    } else if rest.starts_with(b";&") {
        Some(";&")
    } else if rest.starts_with(b"<<") {
        Some("<<")
    } else if rest.starts_with(b">>") {
        Some(">>")
    } else if rest.starts_with(b">|") {
        Some(">|")
    } else if rest.starts_with(b"<&") {
        Some("<&")
    } else if rest.starts_with(b">&") {
        Some(">&")
    } else if rest.starts_with(b"<>") {
        Some("<>")
    } else {
        match rest.first()? {
            b'|' => Some("|"),
            b';' => Some(";"),
            b'&' => Some("&"),
            b'<' => Some("<"),
            b'>' => Some(">"),
            b'(' => Some("("),
            b')' => Some(")"),
            _ => None,
        }
    }
}

fn is_redir_op(op: &str) -> bool {
    matches!(
        op,
        "<<<" | "<<-" | "<<" | ">>" | ">|" | "<&" | ">&" | "<>" | "<" | ">"
    )
}

fn is_cmd_sep_op(op: &str) -> bool {
    matches!(
        op,
        "&&" | "||" | "|&" | ";;&" | ";;" | ";&" | "|" | ";" | "&" | "("
    )
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_valid_ident(word: &str) -> bool {
    let bytes = word.as_bytes();
    !bytes.is_empty()
        && is_ident_start(bytes[0])
        && bytes[1..].iter().all(|&b| is_ident_char(b))
}

fn followed_by_empty_parens(bytes: &[u8], i: usize) -> bool {
    let mut j = i;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'(' {
        return false;
    }
    j += 1;
    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
        j += 1;
    }
    j < bytes.len() && bytes[j] == b')'
}

fn match_assignment_prefix(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return None;
    }
    let mut j = start + 1;
    while j < bytes.len() && is_ident_char(bytes[j]) {
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b'=' {
        Some((j, j + 1))
    } else if j + 1 < bytes.len() && bytes[j] == b'+' && bytes[j + 1] == b'=' {
        Some((j, j + 2))
    } else {
        None
    }
}

fn scan_word_extent(bytes: &[u8], start: usize) -> (usize, bool) {
    let mut i = start;
    let mut has_special = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || match_operator(bytes, i).is_some()
        {
            break;
        }
        if b == b'\'' || b == b'"' || b == b'$' || b == b'\\' {
            has_special = true;
            break;
        }
        i += 1;
    }
    (i, has_special)
}

fn scan_word_value(
    bytes: &[u8],
    start: usize,
    text: &str,
    line_index: &LineIndex,
    tokens: &mut Vec<PromptSemanticToken>,
) -> usize {
    let mut i = start;
    // Highlight leading `--flag=` as parameter when followed by quote/var (e.g. `--msg="hi $USER"`).
    if i < bytes.len() && bytes[i] == b'-' {
        let mut j = i;
        while j < bytes.len() {
            let b = bytes[j];
            if b == b'=' {
                push_multiline_span(tokens, text, line_index, i, j + 1, TOK_PARAMETER, 0);
                i = j + 1;
                break;
            }
            if b == b' '
                || b == b'\t'
                || b == b'\r'
                || b == b'\n'
                || b == b'\''
                || b == b'"'
                || b == b'$'
                || match_operator(bytes, j).is_some()
            {
                break;
            }
            j += 1;
        }
    }

    while i < bytes.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' || match_operator(bytes, i).is_some()
        {
            break;
        }

        if b == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                break;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        // ANSI-C quoting `$'...'`
        if b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
            let q_start = i;
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_multiline_span(tokens, text, line_index, q_start, i, TOK_STRING, 0);
            continue;
        }

        // Single-quoted `'...'`
        if b == b'\'' {
            let q_start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_multiline_span(tokens, text, line_index, q_start, i, TOK_STRING, 0);
            continue;
        }

        // Double-quoted `"..."` with inline `$VAR` / `${VAR}` highlighting
        if b == b'"' {
            let mut seg_start = i;
            i += 1;
            while i < bytes.len() {
                let db = bytes[i];
                if db == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if db == b'$'
                    && let Some(var_end) = scan_dollar_var(bytes, i)
                {
                    if i > seg_start {
                        push_multiline_span(
                            tokens,
                            text,
                            line_index,
                            seg_start,
                            i,
                            TOK_STRING,
                            0,
                        );
                    }
                    push_multiline_span(
                        tokens,
                        text,
                        line_index,
                        i,
                        var_end,
                        TOK_VARIABLE,
                        0,
                    );
                    i = var_end;
                    seg_start = i;
                    continue;
                }
                if db == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if i > seg_start {
                push_multiline_span(tokens, text, line_index, seg_start, i, TOK_STRING, 0);
            }
            continue;
        }

        // Unquoted `$VAR` / `${VAR}` / special parameter
        if b == b'$' {
            if let Some(var_end) = scan_dollar_var(bytes, i) {
                push_multiline_span(tokens, text, line_index, i, var_end, TOK_VARIABLE, 0);
                i = var_end;
                continue;
            }
            i += 1;
            continue;
        }

        // Plain unquoted fragment (e.g. `123` in `COUNT=123`)
        let frag_start = i;
        while i < bytes.len() {
            let fb = bytes[i];
            if fb == b' '
                || fb == b'\t'
                || fb == b'\r'
                || fb == b'\n'
                || fb == b'\''
                || fb == b'"'
                || fb == b'$'
                || fb == b'\\'
                || match_operator(bytes, i).is_some()
            {
                break;
            }
            i += 1;
        }
        if i == frag_start {
            i += 1;
        } else if start == frag_start
            && (i == bytes.len()
                || matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n')
                || match_operator(bytes, i).is_some())
            && bytes[frag_start..i].iter().all(|c| c.is_ascii_digit())
        {
            push_multiline_span(tokens, text, line_index, frag_start, i, TOK_NUMBER, 0);
        }
    }

    i
}

fn scan_dollar_var(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let next = *bytes.get(start + 1)?;
    if next == b'{' {
        let mut depth = 1usize;
        let mut j = start + 2;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if j + 1 < bytes.len() => j += 2,
                b'{' => {
                    depth += 1;
                    j += 1;
                }
                b'}' => {
                    depth -= 1;
                    j += 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => j += 1,
            }
        }
        return Some(j);
    }
    if is_ident_start(next) {
        let mut j = start + 2;
        while j < bytes.len() && is_ident_char(bytes[j]) {
            j += 1;
        }
        return Some(j);
    }
    if matches!(
        next,
        b'0'..=b'9' | b'?' | b'@' | b'*' | b'#' | b'$' | b'!' | b'-'
    ) {
        return Some(start + 2);
    }
    None
}

fn push_multiline_span(
    tokens: &mut Vec<PromptSemanticToken>,
    text: &str,
    line_index: &LineIndex,
    start_byte: usize,
    end_byte: usize,
    token_type: u32,
    token_modifiers: u32,
) {
    let start_byte = start_byte.min(text.len());
    let end_byte = end_byte.min(text.len());
    if end_byte <= start_byte {
        return;
    }

    let (start_line, _) = line_index.byte_to_line_col(text, start_byte);
    let (end_line, _) = line_index.byte_to_line_col(text, end_byte);

    for line in start_line..=end_line {
        let Some(line_start) = line_index.line_start(line) else {
            break;
        };
        let Some(line_str) = line_index.line_str(text, line) else {
            break;
        };
        let line_end = line_start + line_str.len();
        let seg_start = start_byte.max(line_start);
        let seg_end = end_byte.min(line_end);
        if seg_end <= seg_start {
            continue;
        }
        let col_start = seg_start - line_start;
        let col_end = seg_end - line_start;
        if col_end <= line_str.len()
            && line_str.is_char_boundary(col_start)
            && line_str.is_char_boundary(col_end)
        {
            tokens.push(PromptSemanticToken {
                line,
                start_col: col_start,
                length: col_end - col_start,
                token_type,
                token_modifiers,
            });
        }
    }
}

fn finalize_tokens(
    mut tokens: Vec<PromptSemanticToken>,
    text: &str,
    line_index: &LineIndex,
) -> Vec<PromptSemanticToken> {
    tokens.sort_by_key(|t| (t.line, t.start_col, t.length));
    let mut out: Vec<PromptSemanticToken> = Vec::with_capacity(tokens.len());
    for tok in tokens {
        if tok.length == 0 {
            continue;
        }
        let Some(line_str) = line_index.line_str(text, tok.line) else {
            continue;
        };
        let Some(end_col) = tok.start_col.checked_add(tok.length) else {
            continue;
        };
        if end_col > line_str.len()
            || !line_str.is_char_boundary(tok.start_col)
            || !line_str.is_char_boundary(end_col)
        {
            continue;
        }
        if let Some(prev) = out.last()
            && prev.line == tok.line
            && tok.start_col < prev.start_col + prev.length
        {
            continue;
        }
        out.push(tok);
    }
    out
}
