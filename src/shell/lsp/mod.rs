mod complete;
mod diagnose;
mod format;
mod hover;
mod semantic_tokens;

use std::path::PathBuf;

use brush_core::extensions::ShellExtensions;
use brush_core::Shell;

use crate::types::{PromptLspRequest, PromptLspResponse};

pub use complete::complete_prompt;
pub use diagnose::diagnose_prompt;
pub use format::{format_prompt, on_type_format_prompt};
pub use hover::hover_prompt;
pub use semantic_tokens::semantic_tokens_prompt;

// LSP 3.17 CompletionItemKind constants.
pub const KIND_TEXT: u32 = 1;
pub const KIND_FUNCTION: u32 = 3;
pub const KIND_VARIABLE: u32 = 6;
pub const KIND_MODULE: u32 = 9;
pub const KIND_VALUE: u32 = 12;
pub const KIND_KEYWORD: u32 = 14;
pub const KIND_FILE: u32 = 17;
pub const KIND_FOLDER: u32 = 19;

// LSP 3.17 DiagnosticSeverity constants.
pub const SEVERITY_ERROR: u32 = 1;
pub const SEVERITY_WARNING: u32 = 2;

pub(super) const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "case", "esac", "for", "select", "while", "until", "do",
    "done", "in", "function", "time", "{", "}", "!", "[[", "]]", "coproc",
];

/// Build an empty LSP response matching the variant of `request`.
pub fn empty_response(request: &PromptLspRequest) -> PromptLspResponse {
    match request {
        PromptLspRequest::Complete { .. } => PromptLspResponse::Completion(Vec::new()),
        PromptLspRequest::Diagnose { .. } => PromptLspResponse::Diagnostics(Vec::new()),
        PromptLspRequest::Hover { .. } => PromptLspResponse::Hover(None),
        PromptLspRequest::Format { .. } | PromptLspRequest::OnTypeFormat { .. } => {
            PromptLspResponse::Edits(Vec::new())
        }
        PromptLspRequest::SemanticTokens { .. } => PromptLspResponse::SemanticTokens(Vec::new()),
    }
}

/// Dispatch an Active Prompt LSP query against a live `brush-core` shell session.
pub async fn handle_lsp_request<SE: ShellExtensions>(
    shell: &mut Shell<SE>,
    request: PromptLspRequest,
) -> PromptLspResponse {
    match request {
        PromptLspRequest::Complete { text, line, col } => {
            PromptLspResponse::Completion(complete_prompt(shell, &text, line, col).await)
        }
        PromptLspRequest::Diagnose {
            text,
            cursor_line,
            cursor_col,
        } => PromptLspResponse::Diagnostics(diagnose_prompt(
            shell,
            &text,
            cursor_line,
            cursor_col,
        )),
        PromptLspRequest::Hover { text, line, col } => {
            PromptLspResponse::Hover(hover_prompt(shell, &text, line, col))
        }
        PromptLspRequest::Format {
            text,
            tab_size,
            insert_spaces,
        } => PromptLspResponse::Edits(format_prompt(shell, &text, tab_size, insert_spaces)),
        PromptLspRequest::OnTypeFormat {
            text,
            line,
            col,
            ch,
            tab_size,
            insert_spaces,
        } => PromptLspResponse::Edits(on_type_format_prompt(
            shell,
            &text,
            line,
            col,
            &ch,
            tab_size,
            insert_spaces,
        )),
        PromptLspRequest::SemanticTokens {
            text,
            cursor_line,
            cursor_col,
        } => PromptLspResponse::SemanticTokens(semantic_tokens_prompt(
            shell,
            &text,
            cursor_line,
            cursor_col,
        )),
    }
}


pub(super) struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts }
    }

    fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    fn line_start(&self, line: usize) -> Option<usize> {
        self.line_starts.get(line).copied()
    }

    fn line_str<'a>(&self, text: &'a str, line: usize) -> Option<&'a str> {
        let start = *self.line_starts.get(line)?;
        let raw_end = self
            .line_starts
            .get(line + 1)
            .map(|next| next.saturating_sub(1))
            .unwrap_or(text.len());
        let slice = text.get(start..raw_end)?;
        Some(slice.strip_suffix('\r').unwrap_or(slice))
    }

    fn line_col_to_byte(&self, text: &str, line: usize, col: usize) -> usize {
        if self.line_starts.is_empty() {
            return 0;
        }
        let clamped_line = line.min(self.line_count().saturating_sub(1));
        let start = self.line_starts[clamped_line];
        let line_str = self.line_str(text, clamped_line).unwrap_or("");
        let clamped_col = floor_char_boundary(line_str, col.min(line_str.len()));
        start + clamped_col
    }

    fn byte_to_line_col(&self, text: &str, byte_offset: usize) -> (usize, usize) {
        let clamped = floor_char_boundary(text, byte_offset.min(text.len()));
        let line = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        let start = self.line_starts[line];
        let max_col = self.line_str(text, line).map_or(0, str::len);
        let col = (clamped - start).min(max_col);
        (line, col)
    }
}

pub(super) fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub(super) fn prev_char_boundary(s: &str, idx: usize) -> Option<usize> {
    if idx == 0 {
        return None;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    Some(i)
}

pub(super) fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

pub(super) fn single_line_replacement_span(
    text: &str,
    line_index: &LineIndex,
    start_byte: usize,
    end_byte: usize,
) -> (usize, usize, usize) {
    let (start_line, start_col) = line_index.byte_to_line_col(text, start_byte);
    let (end_line, end_col) = line_index.byte_to_line_col(text, end_byte);
    if start_line == end_line {
        (start_line, start_col.min(end_col), end_col)
    } else {
        (end_line, 0, end_col)
    }
}

// ============================================================================
// Completion Helpers
// ============================================================================

pub(super) fn resolve_shell_path<SE: ShellExtensions>(shell: &Shell<SE>, raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = shell.env_str("HOME")
    {
        return PathBuf::from(home.as_ref());
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = shell.env_str("HOME")
    {
        return PathBuf::from(home.as_ref()).join(rest);
    }
    shell.absolute_path(raw)
}

pub(super) fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

pub(super) fn markdown_fence(content: &str) -> &'static str {
    if content.contains("```") {
        "````"
    } else {
        "```"
    }
}

// ============================================================================
// Formatting / Indentation Helpers (brush-parser token-based)
// ============================================================================

#[cfg(test)]
mod tests;
