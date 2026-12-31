use anyhow::{Context, Result};
use rmpv::Value;

use crate::types::{
    AnsiColor, AnsiSpan, OutputLine, PromptCompletionItem, PromptDiagnostic, PromptHover,
    PromptLspRequest, PromptLspResponse, PromptSemanticToken, PromptTextEdit, RcFileSpec,
};

pub(super) fn encode_msg(val: &Value) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(128);
    rmpv::encode::write_value(&mut buf, val).context("failed to encode msgpack frame")?;
    Ok(buf)
}

pub(super) fn encode_output_line(line: &OutputLine) -> Value {
    let spans = Value::Array(line.spans.iter().map(encode_ansi_span).collect());
    Value::Array(vec![Value::from(line.text.as_str()), spans])
}

fn encode_ansi_color(color: Option<AnsiColor>) -> Value {
    match color {
        None => Value::Nil,
        Some(AnsiColor::Indexed(idx)) => Value::from(-(i64::from(idx) + 1)),
        Some(AnsiColor::Rgb(r, g, b)) => {
            Value::from(((u64::from(r)) << 16) | ((u64::from(g)) << 8) | u64::from(b))
        }
    }
}

fn encode_ansi_span(span: &AnsiSpan) -> Value {
    Value::Array(vec![
        Value::from(span.start_col as u64),
        Value::from(span.end_col as u64),
        encode_ansi_color(span.fg),
        encode_ansi_color(span.bg),
        Value::from(span.bold),
        Value::from(span.italic),
        Value::from(span.underline),
        Value::from(span.strikethrough),
        Value::from(span.dim),
    ])
}

pub(super) fn decode_rc_files(val: Option<&Value>) -> Vec<RcFileSpec> {
    let Some(items) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let entries = item.as_map()?;
            let mut path: Option<String> = None;
            let mut optional = false;
            for (k, v) in entries {
                match k.as_str() {
                    Some("path") => {
                        if let Some(s) = v.as_str()
                            && !s.is_empty()
                        {
                            path = Some(s.to_string());
                        }
                    }
                    Some("optional") => {
                        if let Some(b) = v.as_bool() {
                            optional = b;
                        }
                    }
                    _ => {}
                }
            }
            Some(RcFileSpec {
                path: path?,
                optional,
            })
        })
        .collect()
}

fn value_to_usize(val: &Value) -> usize {
    val.as_u64()
        .map(|n| n as usize)
        .or_else(|| val.as_i64().map(|n| n.max(0) as usize))
        .unwrap_or(0)
}

fn decode_tab_size(val: Option<&Value>) -> usize {
    val.map(value_to_usize).filter(|&n| n > 0).unwrap_or(2)
}

fn decode_insert_spaces(val: Option<&Value>) -> bool {
    val.and_then(Value::as_bool).unwrap_or(true)
}

pub(super) fn decode_lsp_request(method: &str, payload: &[Value]) -> Option<PromptLspRequest> {
    let text = payload
        .first()
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    match method {
        "complete" => {
            let line = payload.get(1).map(value_to_usize).unwrap_or(0);
            let col = payload.get(2).map(value_to_usize).unwrap_or(0);
            Some(PromptLspRequest::Complete { text, line, col })
        }
        "diagnose" => {
            let cursor_line = payload.get(1).map(value_to_usize).unwrap_or(0);
            let cursor_col = payload.get(2).map(value_to_usize).unwrap_or(0);
            Some(PromptLspRequest::Diagnose {
                text,
                cursor_line,
                cursor_col,
            })
        }
        "hover" => {
            let line = payload.get(1).map(value_to_usize).unwrap_or(0);
            let col = payload.get(2).map(value_to_usize).unwrap_or(0);
            Some(PromptLspRequest::Hover { text, line, col })
        }
        "format" => {
            let tab_size = decode_tab_size(payload.get(1));
            let insert_spaces = decode_insert_spaces(payload.get(2));
            Some(PromptLspRequest::Format {
                text,
                tab_size,
                insert_spaces,
            })
        }
        "on_type_format" => {
            let line = payload.get(1).map(value_to_usize).unwrap_or(0);
            let col = payload.get(2).map(value_to_usize).unwrap_or(0);
            let ch = payload
                .get(3)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tab_size = decode_tab_size(payload.get(4));
            let insert_spaces = decode_insert_spaces(payload.get(5));
            Some(PromptLspRequest::OnTypeFormat {
                text,
                line,
                col,
                ch,
                tab_size,
                insert_spaces,
            })
        }
        "semantic_tokens" => {
            let cursor_line = payload.get(1).and_then(|v| {
                if v.is_nil() {
                    None
                } else {
                    Some(value_to_usize(v))
                }
            });
            let cursor_col = payload.get(2).and_then(|v| {
                if v.is_nil() {
                    None
                } else {
                    Some(value_to_usize(v))
                }
            });
            Some(PromptLspRequest::SemanticTokens {
                text,
                cursor_line,
                cursor_col,
            })
        }
        _ => None,
    }
}

fn encode_completion_item(item: &PromptCompletionItem) -> Value {
    let detail = item
        .detail
        .as_deref()
        .map(Value::from)
        .unwrap_or(Value::Nil);
    Value::Map(vec![
        (Value::from("label"), Value::from(item.label.as_str())),
        (Value::from("kind"), Value::from(item.kind as u64)),
        (Value::from("detail"), detail),
        (
            Value::from("insertText"),
            Value::from(item.insert_text.as_str()),
        ),
        (Value::from("line"), Value::from(item.line as u64)),
        (Value::from("startCol"), Value::from(item.start_col as u64)),
        (Value::from("endCol"), Value::from(item.end_col as u64)),
    ])
}

fn encode_diagnostic(diag: &PromptDiagnostic) -> Value {
    Value::Map(vec![
        (
            Value::from("startLine"),
            Value::from(diag.start_line as u64),
        ),
        (Value::from("startCol"), Value::from(diag.start_col as u64)),
        (Value::from("endLine"), Value::from(diag.end_line as u64)),
        (Value::from("endCol"), Value::from(diag.end_col as u64)),
        (Value::from("severity"), Value::from(diag.severity as u64)),
        (Value::from("message"), Value::from(diag.message.as_str())),
        (Value::from("source"), Value::from(diag.source)),
    ])
}

fn encode_hover(hover: &PromptHover) -> Value {
    Value::Map(vec![
        (
            Value::from("markdown"),
            Value::from(hover.markdown.as_str()),
        ),
        (
            Value::from("startLine"),
            Value::from(hover.start_line as u64),
        ),
        (Value::from("startCol"), Value::from(hover.start_col as u64)),
        (Value::from("endLine"), Value::from(hover.end_line as u64)),
        (Value::from("endCol"), Value::from(hover.end_col as u64)),
    ])
}

fn encode_text_edit(edit: &PromptTextEdit) -> Value {
    Value::Map(vec![
        (
            Value::from("startLine"),
            Value::from(edit.start_line as u64),
        ),
        (Value::from("startCol"), Value::from(edit.start_col as u64)),
        (Value::from("endLine"), Value::from(edit.end_line as u64)),
        (Value::from("endCol"), Value::from(edit.end_col as u64)),
        (Value::from("newText"), Value::from(edit.new_text.as_str())),
    ])
}

fn encode_semantic_token(tok: &PromptSemanticToken) -> Value {
    Value::Array(vec![
        Value::from(tok.line as u64),
        Value::from(tok.start_col as u64),
        Value::from(tok.length as u64),
        Value::from(tok.token_type as u64),
        Value::from(tok.token_modifiers as u64),
    ])
}

pub(super) fn encode_lsp_response(response: &PromptLspResponse) -> (&'static str, Value) {
    match response {
        PromptLspResponse::Completion(items) => (
            "complete",
            Value::Array(items.iter().map(encode_completion_item).collect()),
        ),
        PromptLspResponse::Diagnostics(diags) => (
            "diagnose",
            Value::Array(diags.iter().map(encode_diagnostic).collect()),
        ),
        PromptLspResponse::Hover(opt) => (
            "hover",
            opt.as_ref().map(encode_hover).unwrap_or(Value::Nil),
        ),
        PromptLspResponse::Edits(edits) => (
            "edits",
            Value::Array(edits.iter().map(encode_text_edit).collect()),
        ),
        PromptLspResponse::SemanticTokens(tokens) => (
            "semantic_tokens",
            Value::Array(tokens.iter().map(encode_semantic_token).collect()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rc_files_from_rpc_values() {
        // Backwards-compatible when Lua sends only 2 args, nil, empty table (array or map), or non-array.
        assert!(decode_rc_files(None).is_empty());
        assert!(decode_rc_files(Some(&Value::Nil)).is_empty());
        assert!(decode_rc_files(Some(&Value::Array(vec![]))).is_empty());
        assert!(decode_rc_files(Some(&Value::Map(vec![]))).is_empty());
        assert!(decode_rc_files(Some(&Value::from("invalid"))).is_empty());

        let payload = Value::Array(vec![
            Value::Map(vec![
                (Value::from("path"), Value::from("~/.bashrc")),
                (Value::from("optional"), Value::from(true)),
            ]),
            Value::Map(vec![
                (Value::from("path"), Value::from("/etc/nvshrc")),
                (Value::from("optional"), Value::from(false)),
            ]),
            // Omitted `optional` defaults to false.
            Value::Map(vec![(
                Value::from("path"),
                Value::from("$HOME/.aliases"),
            )]),
            // Non-bool `optional` falls back to default false.
            Value::Map(vec![
                (Value::from("path"), Value::from("~/.env")),
                (Value::from("optional"), Value::from(1u64)),
            ]),
            // Malformed items (missing path, empty path, non-map) are skipped.
            Value::Map(vec![(Value::from("optional"), Value::from(true))]),
            Value::Map(vec![(Value::from("path"), Value::from(""))]),
            Value::from("not-a-map"),
        ]);

        assert_eq!(
            decode_rc_files(Some(&payload)),
            vec![
                RcFileSpec {
                    path: "~/.bashrc".to_string(),
                    optional: true,
                },
                RcFileSpec {
                    path: "/etc/nvshrc".to_string(),
                    optional: false,
                },
                RcFileSpec {
                    path: "$HOME/.aliases".to_string(),
                    optional: false,
                },
                RcFileSpec {
                    path: "~/.env".to_string(),
                    optional: false,
                },
            ]
        );
    }

    #[test]
    fn decodes_and_encodes_lsp_wire_contract() {
        assert_eq!(
            decode_lsp_request(
                "complete",
                &[Value::from("ech"), Value::from(0u64), Value::from(3u64)]
            ),
            Some(PromptLspRequest::Complete {
                text: "ech".to_string(),
                line: 0,
                col: 3,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "diagnose",
                &[Value::from("foo "), Value::from(1u64), Value::from(4u64)]
            ),
            Some(PromptLspRequest::Diagnose {
                text: "foo ".to_string(),
                cursor_line: 1,
                cursor_col: 4,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "hover",
                &[Value::from("cd"), Value::from(0u64), Value::from(1u64)]
            ),
            Some(PromptLspRequest::Hover {
                text: "cd".to_string(),
                line: 0,
                col: 1,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "format",
                &[
                    Value::from("if true; then\necho hi\nfi"),
                    Value::from(4u64),
                    Value::from(false),
                ]
            ),
            Some(PromptLspRequest::Format {
                text: "if true; then\necho hi\nfi".to_string(),
                tab_size: 4,
                insert_spaces: false,
            })
        );
        assert_eq!(
            decode_lsp_request("format", &[Value::from("echo hi")]),
            Some(PromptLspRequest::Format {
                text: "echo hi".to_string(),
                tab_size: 2,
                insert_spaces: true,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "format",
                &[Value::from("echo hi"), Value::from(0u64), Value::from(true)]
            ),
            Some(PromptLspRequest::Format {
                text: "echo hi".to_string(),
                tab_size: 2,
                insert_spaces: true,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "on_type_format",
                &[
                    Value::from("if true; then\n  fi"),
                    Value::from(1u64),
                    Value::from(4u64),
                    Value::from("i"),
                    Value::from(4u64),
                    Value::from(false),
                ]
            ),
            Some(PromptLspRequest::OnTypeFormat {
                text: "if true; then\n  fi".to_string(),
                line: 1,
                col: 4,
                ch: "i".to_string(),
                tab_size: 4,
                insert_spaces: false,
            })
        );
        assert_eq!(
            decode_lsp_request(
                "on_type_format",
                &[
                    Value::from("if true; then\n"),
                    Value::from(1u64),
                    Value::from(0u64),
                    Value::from("\n"),
                ]
            ),
            Some(PromptLspRequest::OnTypeFormat {
                text: "if true; then\n".to_string(),
                line: 1,
                col: 0,
                ch: "\n".to_string(),
                tab_size: 2,
                insert_spaces: true,
            })
        );
        assert_eq!(decode_lsp_request("unknown", &[]), None);

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Completion(vec![
            PromptCompletionItem {
                label: "echo".to_string(),
                kind: 14,
                detail: Some("builtin".to_string()),
                insert_text: "echo".to_string(),
                line: 0,
                start_col: 0,
                end_col: 3,
            },
            PromptCompletionItem {
                label: "file.txt".to_string(),
                kind: 17,
                detail: None,
                insert_text: "file.txt".to_string(),
                line: 0,
                start_col: 4,
                end_col: 8,
            },
        ]));
        assert_eq!(kind, "complete");
        let arr = payload.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        let first_map = arr[0].as_map().unwrap();
        assert!(first_map.contains(&(Value::from("insertText"), Value::from("echo"))));
        assert!(first_map.contains(&(Value::from("startCol"), Value::from(0u64))));
        assert!(first_map.contains(&(Value::from("endCol"), Value::from(3u64))));
        assert!(first_map.contains(&(Value::from("detail"), Value::from("builtin"))));
        let second_map = arr[1].as_map().unwrap();
        assert!(second_map.contains(&(Value::from("detail"), Value::Nil)));

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Diagnostics(vec![
            PromptDiagnostic {
                start_line: 0,
                start_col: 0,
                end_line: 0,
                end_col: 2,
                severity: 1,
                message: "bad".to_string(),
                source: "nvsh",
            },
        ]));
        assert_eq!(kind, "diagnose");
        let diag_map = payload.as_array().unwrap()[0].as_map().unwrap();
        assert!(diag_map.contains(&(Value::from("startLine"), Value::from(0u64))));
        assert!(diag_map.contains(&(Value::from("severity"), Value::from(1u64))));
        assert!(diag_map.contains(&(Value::from("source"), Value::from("nvsh"))));

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Hover(None));
        assert_eq!(kind, "hover");
        assert!(payload.is_nil());

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Hover(Some(PromptHover {
            markdown: "**Builtin** `cd`".to_string(),
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 2,
        })));
        assert_eq!(kind, "hover");
        let hover_map = payload.as_map().unwrap();
        assert!(hover_map.contains(&(Value::from("markdown"), Value::from("**Builtin** `cd`"))));
        assert!(hover_map.contains(&(Value::from("endCol"), Value::from(2u64))));

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Edits(vec![
            PromptTextEdit {
                start_line: 1,
                start_col: 0,
                end_line: 1,
                end_col: 2,
                new_text: "    ".to_string(),
            },
        ]));
        assert_eq!(kind, "edits");
        let edits_arr = payload.as_array().unwrap();
        assert_eq!(edits_arr.len(), 1);
        let edit_map = edits_arr[0].as_map().unwrap();
        assert!(edit_map.contains(&(Value::from("startLine"), Value::from(1u64))));
        assert!(edit_map.contains(&(Value::from("startCol"), Value::from(0u64))));
        assert!(edit_map.contains(&(Value::from("endLine"), Value::from(1u64))));
        assert!(edit_map.contains(&(Value::from("endCol"), Value::from(2u64))));
        assert!(edit_map.contains(&(Value::from("newText"), Value::from("    "))));

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::Edits(Vec::new()));
        assert_eq!(kind, "edits");
        assert!(payload.as_array().unwrap().is_empty());

        assert_eq!(
            decode_lsp_request(
                "semantic_tokens",
                &[Value::from("echo hi"), Value::from(0u64), Value::from(5u64)]
            ),
            Some(PromptLspRequest::SemanticTokens {
                text: "echo hi".to_string(),
                cursor_line: Some(0),
                cursor_col: Some(5),
            })
        );
        assert_eq!(
            decode_lsp_request(
                "semantic_tokens",
                &[Value::from("echo hi"), Value::Nil, Value::Nil]
            ),
            Some(PromptLspRequest::SemanticTokens {
                text: "echo hi".to_string(),
                cursor_line: None,
                cursor_col: None,
            })
        );

        let (kind, payload) = encode_lsp_response(&PromptLspResponse::SemanticTokens(vec![
            PromptSemanticToken {
                line: 0,
                start_col: 0,
                length: 4,
                token_type: 1,
                token_modifiers: 1,
            },
        ]));
        assert_eq!(kind, "semantic_tokens");
        assert_eq!(
            payload,
            Value::Array(vec![Value::Array(vec![
                Value::from(0u64),
                Value::from(0u64),
                Value::from(4u64),
                Value::from(1u64),
                Value::from(1u64),
            ])])
        );
    }


    #[test]
    fn encode_ansi_span_distinguishes_indexed_rgb_and_none() {
        let line = OutputLine {
            text: "ab".to_string(),
            spans: vec![
                AnsiSpan {
                    start_col: 0,
                    end_col: 1,
                    fg: Some(AnsiColor::Indexed(4)),
                    bg: Some(AnsiColor::Indexed(0)),
                    bold: true,
                    dim: false,
                    italic: false,
                    underline: false,
                    strikethrough: false,
                },
                AnsiSpan {
                    start_col: 1,
                    end_col: 2,
                    fg: Some(AnsiColor::Rgb(0, 0, 0)),
                    bg: None,
                    bold: false,
                    dim: true,
                    italic: false,
                    underline: false,
                    strikethrough: true,
                },
            ],
        };
        let encoded = encode_output_line(&line);
        let spans = encoded.as_array().unwrap()[1].as_array().unwrap();
        assert_eq!(spans[0].as_array().unwrap()[2].as_i64(), Some(-5));
        assert_eq!(spans[0].as_array().unwrap()[3].as_i64(), Some(-1));
        assert_eq!(spans[0].as_array().unwrap()[7].as_bool(), Some(false));
        assert_eq!(spans[0].as_array().unwrap()[8].as_bool(), Some(false));
        assert_eq!(spans[1].as_array().unwrap()[2].as_u64(), Some(0));
        assert!(spans[1].as_array().unwrap()[3].is_nil());
        assert_eq!(spans[1].as_array().unwrap()[7].as_bool(), Some(true));
        assert_eq!(spans[1].as_array().unwrap()[8].as_bool(), Some(true));
    }

}
