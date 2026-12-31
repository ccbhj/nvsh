use brush_core::extensions::ShellExtensions;
use brush_core::Shell;
use brush_parser::{Token, TokenizerOptions, tokenize_str_with_options};

use crate::types::PromptTextEdit;

/// Format leading indentation across all lines in the Active Prompt (`textDocument/formatting`).
pub fn format_prompt<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    tab_size: usize,
    insert_spaces: bool,
) -> Vec<PromptTextEdit> {
    let tok_opts = shell.parser_options().tokenizer_options();
    format_prompt_with_options(text, tab_size, insert_spaces, &tok_opts)
}

/// Format leading indentation of a single 0-based `line` in the Active Prompt
/// (`textDocument/onTypeFormatting`).
pub fn on_type_format_prompt<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line: usize,
    _col: usize,
    _ch: &str,
    tab_size: usize,
    insert_spaces: bool,
) -> Vec<PromptTextEdit> {
    let tok_opts = shell.parser_options().tokenizer_options();
    on_type_format_prompt_with_options(text, line, tab_size, insert_spaces, &tok_opts)
}

// ============================================================================
// Coordinate Mapping
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    If,
    Loop,
    Brace,
    Paren,
    Case,
    CaseArm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaseHeaderState {
    None,
    ExpectWord,
    ExpectIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FuncHeaderState {
    None,
    ExpectName,
    ExpectBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeadingCloser {
    Fi,
    Done,
    Esac,
    Else,
    Elif,
    RightBrace,
    RightParen,
}

struct PrefixIndentState {
    frames: Vec<BlockKind>,
    last_line_opened_unclosed: bool,
    last_line_ends_with_cont_op: bool,
}

fn split_prompt_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn leading_whitespace_len(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn make_indent(level: usize, tab_size: usize, insert_spaces: bool) -> String {
    if insert_spaces {
        " ".repeat(level.saturating_mul(tab_size.max(1)))
    } else {
        "\t".repeat(level)
    }
}

fn format_prompt_with_options(
    text: &str,
    tab_size: usize,
    insert_spaces: bool,
    tok_opts: &TokenizerOptions,
) -> Vec<PromptTextEdit> {
    let lines = split_prompt_lines(text);
    let mut edits = Vec::new();

    for (line_idx, cur_line) in lines.iter().enumerate() {
        let Some(level) = compute_line_indent_level(&lines, line_idx, tok_opts) else {
            continue;
        };
        let cur_ws_len = leading_whitespace_len(cur_line);
        let desired = if cur_ws_len == cur_line.len() {
            String::new()
        } else {
            make_indent(level, tab_size, insert_spaces)
        };
        if cur_line[..cur_ws_len] != desired {
            edits.push(PromptTextEdit {
                start_line: line_idx,
                start_col: 0,
                end_line: line_idx,
                end_col: cur_ws_len,
                new_text: desired,
            });
        }
    }

    edits
}

fn on_type_format_prompt_with_options(
    text: &str,
    line: usize,
    tab_size: usize,
    insert_spaces: bool,
    tok_opts: &TokenizerOptions,
) -> Vec<PromptTextEdit> {
    let lines = split_prompt_lines(text);
    if line == 0 || line >= lines.len() {
        return Vec::new();
    }

    let Some(level) = compute_line_indent_level(&lines, line, tok_opts) else {
        return Vec::new();
    };
    let cur_line = lines[line];
    let cur_ws_len = leading_whitespace_len(cur_line);
    let desired = make_indent(level, tab_size, insert_spaces);
    if cur_line[..cur_ws_len] == desired {
        return Vec::new();
    }

    vec![PromptTextEdit {
        start_line: line,
        start_col: 0,
        end_line: line,
        end_col: cur_ws_len,
        new_text: desired,
    }]
}

/// Compute the 0-based indentation level for `lines[line_idx]`, returning `None` when the line
/// begins inside an unterminated quote, heredoc body, or incomplete expansion.
fn compute_line_indent_level(
    lines: &[&str],
    line_idx: usize,
    tok_opts: &TokenizerOptions,
) -> Option<usize> {
    if line_idx == 0 {
        return Some(0);
    }

    let mut prefix_with_nl = lines[..line_idx].join("\n");
    prefix_with_nl.push('\n');

    // Tokenizing the exact prefix ending with `\n` validates quote/heredoc state with brush's real
    // lexer and consumes genuine `\\\n` line continuations without tripping UnterminatedEscape.
    let tokens = match tokenize_str_with_options(&prefix_with_nl, tok_opts) {
        Ok(tokens) => tokens,
        Err(_) => return None,
    };

    let ends_with_backslash_cont = !matches!(
        tokens.last(),
        Some(Token::Operator(op, _)) if op == "\n"
    ) || lines[line_idx - 1].trim() == "\\";

    let mut state = scan_prefix_tokens(&tokens);
    let closing_dedented =
        apply_leading_closer(&mut state.frames, leading_closer_of(lines[line_idx]));

    let mut level = state.frames.len();
    let has_continuation = !state.last_line_opened_unclosed
        && (state.last_line_ends_with_cont_op || ends_with_backslash_cont);
    if has_continuation && !closing_dedented {
        level += 1;
    }

    Some(level)
}

fn is_keyword_boundary(ch: char) -> bool {
    ch.is_ascii_whitespace() || matches!(ch, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '#')
}

fn leading_closer_of(line: &str) -> Option<LeadingCloser> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || trimmed.starts_with(['#', '"', '\'']) {
        return None;
    }
    if trimmed.starts_with(')') {
        return Some(LeadingCloser::RightParen);
    }
    if let Some(rest) = trimmed.strip_prefix('}') {
        return rest
            .chars()
            .next()
            .is_none_or(is_keyword_boundary)
            .then_some(LeadingCloser::RightBrace);
    }

    let word_end = trimmed
        .find(|c: char| is_keyword_boundary(c) || matches!(c, '"' | '\'' | '\\' | '`'))
        .unwrap_or(trimmed.len());
    let word = &trimmed[..word_end];
    let after = trimmed[word_end..].chars().next();
    if !after.is_none_or(is_keyword_boundary) {
        return None;
    }

    match word {
        "fi" => Some(LeadingCloser::Fi),
        "done" => Some(LeadingCloser::Done),
        "esac" => Some(LeadingCloser::Esac),
        "else" => Some(LeadingCloser::Else),
        "elif" => Some(LeadingCloser::Elif),
        _ => None,
    }
}

fn apply_leading_closer(frames: &mut Vec<BlockKind>, closer: Option<LeadingCloser>) -> bool {
    match closer {
        Some(LeadingCloser::Fi | LeadingCloser::Else | LeadingCloser::Elif)
            if frames.last() == Some(&BlockKind::If) =>
        {
            frames.pop();
            true
        }
        Some(LeadingCloser::Done) if frames.last() == Some(&BlockKind::Loop) => {
            frames.pop();
            true
        }
        Some(LeadingCloser::RightBrace) if frames.last() == Some(&BlockKind::Brace) => {
            frames.pop();
            true
        }
        Some(LeadingCloser::RightParen) if frames.last() == Some(&BlockKind::Paren) => {
            frames.pop();
            true
        }
        Some(LeadingCloser::Esac) => {
            let mut dedented = false;
            if frames.last() == Some(&BlockKind::CaseArm) {
                frames.pop();
                dedented = true;
            }
            if frames.last() == Some(&BlockKind::Case) {
                frames.pop();
                dedented = true;
            }
            dedented
        }
        _ => false,
    }
}

fn scan_prefix_tokens(tokens: &[Token]) -> PrefixIndentState {
    let mut frames: Vec<BlockKind> = Vec::new();
    let mut expect_cmd = true;
    let mut case_header = CaseHeaderState::None;
    let mut func_header = FuncHeaderState::None;
    let mut saw_cmd_word_for_func_parens = false;
    let mut awaiting_func_rparen = false;
    let mut arith_paren_depth: usize = 0;

    let mut line_has_tokens = false;
    let mut line_opened_count: usize = 0;
    let mut line_last_token_is_cont_op = false;

    let mut last_line_opened_unclosed = false;
    let mut last_line_ends_with_cont_op = false;

    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        i += 1;

        if matches!(token, Token::Operator(op, _) if op == "\n") {
            if line_has_tokens {
                last_line_opened_unclosed = line_opened_count > 0;
                last_line_ends_with_cont_op = line_last_token_is_cont_op;
                line_has_tokens = false;
                line_opened_count = 0;
                line_last_token_is_cont_op = false;
            }
            expect_cmd = true;
            func_header = FuncHeaderState::None;
            saw_cmd_word_for_func_parens = false;
            awaiting_func_rparen = false;
            continue;
        }

        line_has_tokens = true;
        line_last_token_is_cont_op = false;
        let prev_cmd_word = std::mem::take(&mut saw_cmd_word_for_func_parens);
        let prev_awaiting_rparen = std::mem::take(&mut awaiting_func_rparen);

        // Inside `case ... in` awaiting a pattern arm or `esac`, keywords are pattern words rather
        // than control-flow delimiters, optional leading `(` is part of POSIX pattern syntax, and
        // `)` opens the `CaseArm`.
        if frames.last() == Some(&BlockKind::Case) && case_header == CaseHeaderState::None {
            match token {
                Token::Word(w, _) if w == "esac" => {
                    frames.pop();
                    line_opened_count = line_opened_count.saturating_sub(1);
                    expect_cmd = false;
                }
                Token::Operator(op, _) if op == ")" => {
                    frames.push(BlockKind::CaseArm);
                    line_opened_count += 1;
                    expect_cmd = true;
                }
                Token::Operator(op, _) if op == "|" => {
                    line_last_token_is_cont_op = true;
                }
                _ => {}
            }
            continue;
        }

        match token {
            Token::Operator(op, loc) => {
                let op = op.as_str();
                if matches!(op, "<<" | "<<-") && arith_paren_depth == 0 {
                    // brush-parser emits `[<<, start_tag, body, end_tag]` for every completed
                    // heredoc before any trailing tokens from the redirection line.
                    if matches!(
                        tokens.get(i..i + 3),
                        Some([Token::Word(..), Token::Word(..), Token::Word(..)])
                    ) {
                        i += 3;
                    }
                    expect_cmd = false;
                    continue;
                }

                if op == "(" {
                    if arith_paren_depth > 0 {
                        arith_paren_depth += 1;
                    } else if let Some(Token::Operator(next_op, next_loc)) = tokens.get(i)
                        && next_op == "("
                        && next_loc.start.byte_offset == loc.end.byte_offset
                    {
                        arith_paren_depth = 1;
                        frames.push(BlockKind::Paren);
                        line_opened_count += 1;
                    } else {
                        frames.push(BlockKind::Paren);
                        line_opened_count += 1;
                        awaiting_func_rparen = prev_cmd_word;
                    }
                    func_header = FuncHeaderState::None;
                    case_header = CaseHeaderState::None;
                    expect_cmd = true;
                } else if op == ")" {
                    if arith_paren_depth > 0 {
                        arith_paren_depth -= 1;
                        if arith_paren_depth == 0 && frames.last() == Some(&BlockKind::Paren) {
                            frames.pop();
                            line_opened_count = line_opened_count.saturating_sub(1);
                        }
                    } else {
                        if frames.last() == Some(&BlockKind::Paren) {
                            frames.pop();
                            line_opened_count = line_opened_count.saturating_sub(1);
                        }
                        if prev_awaiting_rparen {
                            func_header = FuncHeaderState::ExpectBody;
                        }
                    }
                    expect_cmd = false;
                } else if matches!(op, ";;" | ";&" | ";;&") {
                    if frames.last() == Some(&BlockKind::CaseArm) {
                        frames.pop();
                        line_opened_count = line_opened_count.saturating_sub(1);
                    }
                    expect_cmd = true;
                    case_header = CaseHeaderState::None;
                    func_header = FuncHeaderState::None;
                } else if matches!(op, "|" | "&&" | "||" | "|&") {
                    line_last_token_is_cont_op = true;
                    expect_cmd = true;
                    case_header = CaseHeaderState::None;
                    func_header = FuncHeaderState::None;
                } else if matches!(op, ";" | "&") {
                    expect_cmd = true;
                    case_header = CaseHeaderState::None;
                    func_header = FuncHeaderState::None;
                } else {
                    expect_cmd = false;
                }
            }
            Token::Word(word, _) => {
                let word = word.as_str();

                if case_header == CaseHeaderState::ExpectWord {
                    case_header = CaseHeaderState::ExpectIn;
                    expect_cmd = false;
                    continue;
                }
                if case_header == CaseHeaderState::ExpectIn {
                    case_header = CaseHeaderState::None;
                    if word == "in" {
                        frames.push(BlockKind::Case);
                        line_opened_count += 1;
                        expect_cmd = true;
                    } else {
                        expect_cmd = false;
                    }
                    continue;
                }

                if func_header == FuncHeaderState::ExpectName {
                    func_header = FuncHeaderState::ExpectBody;
                    saw_cmd_word_for_func_parens = true;
                    expect_cmd = false;
                    continue;
                }
                if func_header == FuncHeaderState::ExpectBody {
                    func_header = FuncHeaderState::None;
                    if word == "{" {
                        frames.push(BlockKind::Brace);
                        line_opened_count += 1;
                        expect_cmd = true;
                        continue;
                    }
                }

                if expect_cmd {
                    match word {
                        "then" => {
                            frames.push(BlockKind::If);
                            line_opened_count += 1;
                            expect_cmd = true;
                        }
                        "elif" => {
                            if frames.last() == Some(&BlockKind::If) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            expect_cmd = true;
                        }
                        "else" => {
                            if frames.last() == Some(&BlockKind::If) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            frames.push(BlockKind::If);
                            line_opened_count += 1;
                            expect_cmd = true;
                        }
                        "fi" => {
                            if frames.last() == Some(&BlockKind::If) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            expect_cmd = false;
                        }
                        "do" => {
                            frames.push(BlockKind::Loop);
                            line_opened_count += 1;
                            expect_cmd = true;
                        }
                        "done" => {
                            if frames.last() == Some(&BlockKind::Loop) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            expect_cmd = false;
                        }
                        "case" => {
                            case_header = CaseHeaderState::ExpectWord;
                            expect_cmd = false;
                        }
                        "esac" => {
                            if frames.last() == Some(&BlockKind::CaseArm) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            if frames.last() == Some(&BlockKind::Case) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            expect_cmd = false;
                        }
                        "{" => {
                            frames.push(BlockKind::Brace);
                            line_opened_count += 1;
                            expect_cmd = true;
                        }
                        "}" => {
                            if frames.last() == Some(&BlockKind::Brace) {
                                frames.pop();
                                line_opened_count = line_opened_count.saturating_sub(1);
                            }
                            expect_cmd = false;
                        }
                        "function" => {
                            func_header = FuncHeaderState::ExpectName;
                            expect_cmd = false;
                        }
                        "if" | "while" | "until" | "!" | "time" | "coproc" => {
                            expect_cmd = true;
                        }
                        "for" | "select" => {
                            expect_cmd = false;
                        }
                        _ => {
                            expect_cmd = false;
                            saw_cmd_word_for_func_parens = !word.contains('=');
                        }
                    }
                }
            }
        }
    }

    if line_has_tokens {
        last_line_opened_unclosed = line_opened_count > 0;
        last_line_ends_with_cont_op = line_last_token_is_cont_op;
    }

    PrefixIndentState {
        frames,
        last_line_opened_unclosed,
        last_line_ends_with_cont_op,
    }
}


