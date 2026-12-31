use std::collections::HashSet;
use std::io::BufReader;
use std::path::Path;

use brush_core::extensions::ShellExtensions;
use brush_core::Shell;
use brush_parser::ast::{
    AndOrList, Command, CommandPrefixOrSuffixItem, CompoundCommand, CompoundList, Pipeline,
    Program, SimpleCommand,
};
use brush_parser::{ParseError, Parser};

use crate::types::PromptDiagnostic;

use super::{
    LineIndex, floor_char_boundary, next_char_boundary, resolve_shell_path, SEVERITY_ERROR,
    SEVERITY_WARNING,
};

const DIAGNOSTIC_SOURCE: &str = "nvsh";

/// Diagnose syntax errors and unknown commands in the Active Prompt.
pub fn diagnose_prompt<SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    cursor_line: usize,
    cursor_col: usize,
) -> Vec<PromptDiagnostic> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let line_index = LineIndex::new(text);
    let parse_result =
        Parser::new(BufReader::new(text.as_bytes()), &shell.parser_options()).parse_program();

    let program = match parse_result {
        Ok(program) => {
            if crate::shell::plan::ends_with_unescaped_backslash(text) {
                return Vec::new();
            }
            program
        }
        Err(ParseError::ParsingAtEndOfInput) => return Vec::new(),
        Err(ParseError::Tokenizing { inner, .. }) if inner.is_incomplete() => return Vec::new(),
        Err(ParseError::ParsingNear(pos)) => {
            let (start_line, start_col, end_line, end_col) =
                error_span_from_byte(text, &line_index, pos.byte_offset);
            return vec![PromptDiagnostic {
                start_line,
                start_col,
                end_line,
                end_col,
                severity: SEVERITY_ERROR,
                message: format!("syntax error near line {} col {}", pos.line, pos.column),
                source: DIAGNOSTIC_SOURCE,
            }];
        }
        Err(ParseError::Tokenizing { inner, position }) => {
            let byte_offset = position.as_ref().map_or(0, |p| p.byte_offset);
            let (start_line, start_col, end_line, end_col) =
                error_span_from_byte(text, &line_index, byte_offset);
            return vec![PromptDiagnostic {
                start_line,
                start_col,
                end_line,
                end_col,
                severity: SEVERITY_ERROR,
                message: inner.to_string(),
                source: DIAGNOSTIC_SOURCE,
            }];
        }
        Err(err) => {
            let (start_line, start_col, end_line, end_col) =
                error_span_from_byte(text, &line_index, 0);
            return vec![PromptDiagnostic {
                start_line,
                start_col,
                end_line,
                end_col,
                severity: SEVERITY_ERROR,
                message: err.to_string(),
                source: DIAGNOSTIC_SOURCE,
            }];
        }
    };

    let mut diagnostics = Vec::new();
    let mut local_funcs: HashSet<&str> = HashSet::new();
    collect_unknown_commands_in_program(
        shell,
        text,
        &line_index,
        &program,
        cursor_line,
        cursor_col,
        &mut local_funcs,
        &mut diagnostics,
    );
    diagnostics
}


fn error_span_from_byte(
    text: &str,
    line_index: &LineIndex,
    byte_offset: usize,
) -> (usize, usize, usize, usize) {
    let clamped = floor_char_boundary(text, byte_offset.min(text.len()));
    let (start_line, start_col) = line_index.byte_to_line_col(text, clamped);
    let line_str = line_index.line_str(text, start_line).unwrap_or("");

    let end_col = if start_col < line_str.len() {
        let rest = &line_str[start_col..];
        let token_len = rest
            .find(|c: char| c.is_whitespace())
            .unwrap_or(rest.len());
        if token_len > 0 {
            start_col + token_len
        } else {
            next_char_boundary(line_str, start_col)
        }
    } else {
        start_col
    };

    (start_line, start_col, start_line, end_col)
}

pub(super) fn is_dynamic_command_word(word: &str) -> bool {
    word.is_empty()
        || word.chars().any(|c| {
            matches!(
                c,
                '$' | '`' | '*' | '?' | '[' | '(' | '{' | '\'' | '"' | '\\'
            )
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(super) fn command_exists_in_shell<SE: ShellExtensions>(
    shell: &Shell<SE>,
    name: &str,
    local_funcs: &HashSet<&str>,
) -> bool {
    if shell.is_keyword(name)
        || shell.aliases().contains_key(name)
        || shell.funcs().get(name).is_some()
        || local_funcs.contains(name)
        || crate::shell::plan::is_job_spec_token(name)
        || crate::shell::history_ext::is_history_expansion_command(name)
        || shell
            .builtins()
            .get(name)
            .is_some_and(|reg| reg.is_enabled())
    {
        return true;
    }

    if name.contains('/') {
        let resolved = resolve_shell_path(shell, name);
        return is_executable_file(&resolved);
    }

    shell.find_first_executable_in_path(name).is_some()
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_program<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    program: &'a Program,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    for complete_cmd in &program.complete_commands {
        collect_unknown_commands_in_compound_list(
            shell,
            text,
            line_index,
            complete_cmd,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_compound_list<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    list: &'a CompoundList,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    for item in &list.0 {
        collect_unknown_commands_in_and_or(
            shell,
            text,
            line_index,
            &item.0,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_and_or<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    and_or: &'a AndOrList,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    for (_, pipeline) in and_or.iter() {
        collect_unknown_commands_in_pipeline(
            shell,
            text,
            line_index,
            pipeline,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_pipeline<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    pipeline: &'a Pipeline,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    for cmd in &pipeline.seq {
        collect_unknown_commands_in_command(
            shell,
            text,
            line_index,
            cmd,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_command<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    cmd: &'a Command,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    match cmd {
        Command::Simple(simple) => collect_unknown_commands_in_simple(
            shell,
            text,
            line_index,
            simple,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        Command::Compound(compound, _) => collect_unknown_commands_in_compound(
            shell,
            text,
            line_index,
            compound,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        Command::Function(func_def) => {
            local_funcs.insert(func_def.fname.value.as_str());
            collect_unknown_commands_in_compound(
                shell,
                text,
                line_index,
                &func_def.body.0,
                cursor_line,
                cursor_col,
                local_funcs,
                diagnostics,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_compound<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    compound: &'a CompoundCommand,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    match compound {
        CompoundCommand::BraceGroup(g) => collect_unknown_commands_in_compound_list(
            shell,
            text,
            line_index,
            &g.list,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        CompoundCommand::Subshell(s) => collect_unknown_commands_in_compound_list(
            shell,
            text,
            line_index,
            &s.list,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        CompoundCommand::ForClause(f) => collect_unknown_commands_in_compound_list(
            shell,
            text,
            line_index,
            &f.body.list,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        CompoundCommand::ArithmeticForClause(f) => collect_unknown_commands_in_compound_list(
            shell,
            text,
            line_index,
            &f.body.list,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        CompoundCommand::CaseClause(c) => {
            for item in &c.cases {
                if let Some(cmd_list) = &item.cmd {
                    collect_unknown_commands_in_compound_list(
                        shell,
                        text,
                        line_index,
                        cmd_list,
                        cursor_line,
                        cursor_col,
                        local_funcs,
                        diagnostics,
                    );
                }
            }
        }
        CompoundCommand::IfClause(if_cmd) => {
            collect_unknown_commands_in_compound_list(
                shell,
                text,
                line_index,
                &if_cmd.condition,
                cursor_line,
                cursor_col,
                local_funcs,
                diagnostics,
            );
            collect_unknown_commands_in_compound_list(
                shell,
                text,
                line_index,
                &if_cmd.then,
                cursor_line,
                cursor_col,
                local_funcs,
                diagnostics,
            );
            if let Some(elses) = &if_cmd.elses {
                for else_clause in elses {
                    if let Some(cond) = &else_clause.condition {
                        collect_unknown_commands_in_compound_list(
                            shell,
                            text,
                            line_index,
                            cond,
                            cursor_line,
                            cursor_col,
                            local_funcs,
                            diagnostics,
                        );
                    }
                    collect_unknown_commands_in_compound_list(
                        shell,
                        text,
                        line_index,
                        &else_clause.body,
                        cursor_line,
                        cursor_col,
                        local_funcs,
                        diagnostics,
                    );
                }
            }
        }
        CompoundCommand::WhileClause(w) | CompoundCommand::UntilClause(w) => {
            collect_unknown_commands_in_compound_list(
                shell,
                text,
                line_index,
                &w.0,
                cursor_line,
                cursor_col,
                local_funcs,
                diagnostics,
            );
            collect_unknown_commands_in_compound_list(
                shell,
                text,
                line_index,
                &w.1.list,
                cursor_line,
                cursor_col,
                local_funcs,
                diagnostics,
            );
        }
        CompoundCommand::Coprocess(c) => collect_unknown_commands_in_command(
            shell,
            text,
            line_index,
            &c.body,
            cursor_line,
            cursor_col,
            local_funcs,
            diagnostics,
        ),
        CompoundCommand::Arithmetic(_) | CompoundCommand::ExtendedTest(_) => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_unknown_commands_in_simple<'a, SE: ShellExtensions>(
    shell: &Shell<SE>,
    text: &str,
    line_index: &LineIndex,
    simple: &'a SimpleCommand,
    cursor_line: usize,
    cursor_col: usize,
    local_funcs: &mut HashSet<&'a str>,
    diagnostics: &mut Vec<PromptDiagnostic>,
) {
    if let Some(word) = &simple.word_or_name {
        let name = word.value.as_str();
        if !is_dynamic_command_word(name)
            && let Some(loc) = &word.loc
        {
            let (start_line, start_col) = line_index.byte_to_line_col(text, loc.start.byte_offset);
            let (end_line, end_col) = line_index.byte_to_line_col(text, loc.end.byte_offset);

            let cursor_on_word = (cursor_line, cursor_col) >= (start_line, start_col)
                && (cursor_line, cursor_col) <= (end_line, end_col);

            if !cursor_on_word && !command_exists_in_shell(shell, name, local_funcs) {
                diagnostics.push(PromptDiagnostic {
                    start_line,
                    start_col,
                    end_line,
                    end_col,
                    severity: SEVERITY_WARNING,
                    message: format!("command not found: {name}"),
                    source: DIAGNOSTIC_SOURCE,
                });
            }
        }
    }

    for items in [
        simple.prefix.as_ref().map(|p| p.0.as_slice()),
        simple.suffix.as_ref().map(|s| s.0.as_slice()),
    ]
    .into_iter()
    .flatten()
    {
        for item in items {
            if let CommandPrefixOrSuffixItem::ProcessSubstitution(_, subshell) = item {
                collect_unknown_commands_in_compound_list(
                    shell,
                    text,
                    line_index,
                    &subshell.list,
                    cursor_line,
                    cursor_col,
                    local_funcs,
                    diagnostics,
                );
            }
        }
    }
}

// ============================================================================
// Hover Helpers
// ============================================================================


