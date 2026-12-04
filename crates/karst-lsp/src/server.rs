//! Synchronous JSON-RPC 2.0 LSP server over stdio.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use karst_catalog_gravitino::{parse_json, JsonValue};

use crate::analysis::{
    call_hierarchy_incoming_calls, call_hierarchy_outgoing_calls, code_actions, code_lenses,
    complete_at, compute_diagnostics, document_highlights, document_links, document_symbols,
    find_references, folding_ranges, format_document, goto_definition, hover_at, inlay_hints,
    linked_editing_ranges, prepare_call_hierarchy, prepare_rename, rename_symbol, selection_ranges,
    semantic_tokens_full, signature_help, workspace_symbols, SEMANTIC_TOKEN_TYPES,
};
use crate::protocol::{
    json_arr, json_bool, json_int, json_obj, json_str, jsonrpc_error, jsonrpc_notification,
    jsonrpc_response, read_lsp_message, uri_to_path, write_lsp_message,
};

#[derive(Debug, Default)]
pub struct LspServer {
    workspace_root: Option<PathBuf>,
    open_docs: BTreeMap<String, String>,
    shutdown_requested: bool,
    exit_requested: bool,
}

impl LspServer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn should_exit(&self) -> bool {
        self.exit_requested
    }

    #[must_use]
    pub const fn shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    pub fn run_stdio(
        &mut self,
        reader: &mut dyn BufRead,
        writer: &mut dyn Write,
    ) -> io::Result<()> {
        while let Some(raw) = read_lsp_message(reader)? {
            for outbound in self.handle_message(&raw) {
                write_lsp_message(writer, &outbound)?;
            }
            if self.exit_requested {
                break;
            }
        }
        Ok(())
    }

    pub fn handle_message(&mut self, raw_json: &str) -> Vec<String> {
        let Ok(msg) = parse_json(raw_json) else {
            return vec![jsonrpc_error(JsonValue::Null, -32700, "Parse error")];
        };

        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(JsonValue::as_str) else {
            return Vec::new();
        };
        let params = msg.get("params");

        match method {
            "initialize" => {
                if let Some(p) = params {
                    if let Some(root_uri) = p.get("rootUri").and_then(JsonValue::as_str) {
                        self.workspace_root = uri_to_path(root_uri);
                    } else if let Some(root_path) = p.get("rootPath").and_then(JsonValue::as_str) {
                        self.workspace_root = Some(PathBuf::from(root_path));
                    }
                }
                let capabilities = json_obj(vec![
                    ("textDocumentSync", json_int(1)),
                    ("hoverProvider", json_bool(true)),
                    ("definitionProvider", json_bool(true)),
                    ("referencesProvider", json_bool(true)),
                    (
                        "renameProvider",
                        json_obj(vec![("prepareProvider", json_bool(true))]),
                    ),
                    ("documentFormattingProvider", json_bool(true)),
                    ("codeActionProvider", json_bool(true)),
                    ("documentSymbolProvider", json_bool(true)),
                    ("workspaceSymbolProvider", json_bool(true)),
                    ("foldingRangeProvider", json_bool(true)),
                    ("inlayHintProvider", json_bool(true)),
                    ("documentHighlightProvider", json_bool(true)),
                    ("selectionRangeProvider", json_bool(true)),
                    ("callHierarchyProvider", json_bool(true)),
                    ("linkedEditingRangeProvider", json_bool(true)),
                    (
                        "documentLinkProvider",
                        json_obj(vec![("resolveProvider", json_bool(false))]),
                    ),
                    (
                        "codeLensProvider",
                        json_obj(vec![("resolveProvider", json_bool(false))]),
                    ),
                    (
                        "semanticTokensProvider",
                        json_obj(vec![
                            (
                                "legend",
                                json_obj(vec![
                                    (
                                        "tokenTypes",
                                        json_arr(
                                            SEMANTIC_TOKEN_TYPES
                                                .iter()
                                                .copied()
                                                .map(json_str)
                                                .collect(),
                                        ),
                                    ),
                                    ("tokenModifiers", json_arr(Vec::new())),
                                ]),
                            ),
                            ("full", json_bool(true)),
                        ]),
                    ),
                    (
                        "completionProvider",
                        json_obj(vec![(
                            "triggerCharacters",
                            json_arr(vec![json_str("@"), json_str(".")]),
                        )]),
                    ),
                    (
                        "signatureHelpProvider",
                        json_obj(vec![(
                            "triggerCharacters",
                            json_arr(vec![json_str("("), json_str(",")]),
                        )]),
                    ),
                ]);
                let result = json_obj(vec![
                    ("capabilities", capabilities),
                    (
                        "serverInfo",
                        json_obj(vec![
                            ("name", json_str("karst-lsp")),
                            ("version", json_str(env!("CARGO_PKG_VERSION"))),
                        ]),
                    ),
                ]);
                id.map_or_else(Vec::new, |req_id| vec![jsonrpc_response(req_id, result)])
            }
            "initialized" | "$/cancelRequest" => Vec::new(),
            "shutdown" => {
                self.shutdown_requested = true;
                id.map_or_else(Vec::new, |req_id| {
                    vec![jsonrpc_response(req_id, JsonValue::Null)]
                })
            }
            "exit" => {
                self.exit_requested = true;
                Vec::new()
            }
            "textDocument/didOpen" => {
                let Some(td) = params.and_then(|p| p.get("textDocument")) else {
                    return Vec::new();
                };
                let Some(uri) = td.get("uri").and_then(JsonValue::as_str) else {
                    return Vec::new();
                };
                let text = td
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let uri_owned = uri.to_string();
                self.open_docs.insert(uri_owned.clone(), text.clone());
                vec![self.publish_diagnostics_notif(&uri_owned, &text)]
            }
            "textDocument/didChange" => {
                let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                else {
                    return Vec::new();
                };
                let Some(text) = params
                    .and_then(|p| p.get("contentChanges"))
                    .and_then(JsonValue::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|c| c.get("text"))
                    .and_then(JsonValue::as_str)
                else {
                    return Vec::new();
                };
                let uri_owned = uri.to_string();
                let text_owned = text.to_string();
                self.open_docs.insert(uri_owned.clone(), text_owned.clone());
                vec![self.publish_diagnostics_notif(&uri_owned, &text_owned)]
            }
            "textDocument/didSave" => {
                let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                else {
                    return Vec::new();
                };
                if let Some(text) = params
                    .and_then(|p| p.get("text"))
                    .and_then(JsonValue::as_str)
                {
                    self.open_docs.insert(uri.to_string(), text.to_string());
                }
                if let Some(text) = self.open_docs.get(uri).cloned() {
                    vec![self.publish_diagnostics_notif(uri, &text)]
                } else {
                    Vec::new()
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                {
                    self.open_docs.remove(uri);
                    return vec![jsonrpc_notification(
                        "textDocument/publishDiagnostics",
                        json_obj(vec![
                            ("uri", json_str(uri)),
                            ("diagnostics", json_arr(Vec::new())),
                        ]),
                    )];
                }
                Vec::new()
            }
            "textDocument/formatting" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let result = self
                    .open_docs
                    .get(uri)
                    .and_then(|src| format_document(src))
                    .map_or(JsonValue::Null, json_arr);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/codeAction" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let actions = self
                    .open_docs
                    .get(uri)
                    .map(|src| {
                        code_actions(uri, src, self.workspace_root.as_deref(), &self.open_docs)
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(actions))]
            }
            "textDocument/hover" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let result = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| {
                        hover_at(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/definition" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let result = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| {
                        goto_definition(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/references" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let include_decl = params
                    .and_then(|p| p.get("context"))
                    .and_then(|c| c.get("includeDeclaration"))
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(true);
                let locs = self
                    .open_docs
                    .get(&uri)
                    .map(|src| {
                        find_references(
                            &uri,
                            src,
                            line,
                            character,
                            include_decl,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(locs))]
            }
            "textDocument/prepareRename" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let result = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| {
                        prepare_rename(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/rename" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let new_name = params
                    .and_then(|p| p.get("newName"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let result = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| {
                        rename_symbol(
                            &uri,
                            src,
                            line,
                            character,
                            new_name,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/completion" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let items = self
                    .open_docs
                    .get(&uri)
                    .map(|src| {
                        complete_at(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(items))]
            }
            "textDocument/documentSymbol" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str)
                else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let result = self
                    .open_docs
                    .get(uri)
                    .map_or_else(|| json_arr(Vec::new()), |src| document_symbols(src));
                vec![jsonrpc_response(req_id, result)]
            }
            "workspace/symbol" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let query = params
                    .and_then(|p| p.get("query"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let syms =
                    workspace_symbols(query, self.workspace_root.as_deref(), &self.open_docs);
                vec![jsonrpc_response(req_id, json_arr(syms))]
            }
            "textDocument/semanticTokens/full" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let result = uri
                    .and_then(|u| self.open_docs.get(u))
                    .map(|src| semantic_tokens_full(src))
                    .unwrap_or_else(|| json_obj(vec![("data", json_arr(Vec::new()))]));
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/signatureHelp" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let result = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| {
                        signature_help(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, result)]
            }
            "textDocument/foldingRange" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let ranges = uri
                    .and_then(|u| self.open_docs.get(u))
                    .map(|src| folding_ranges(src))
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(ranges))]
            }
            "textDocument/inlayHint" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let start_line = params
                    .and_then(|p| p.get("range"))
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line"))
                    .and_then(JsonValue::as_i64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let end_line = params
                    .and_then(|p| p.get("range"))
                    .and_then(|r| r.get("end"))
                    .and_then(|e| e.get("line"))
                    .and_then(JsonValue::as_i64)
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(u32::MAX);
                let hints = uri
                    .and_then(|u| self.open_docs.get(u).map(|src| (u, src)))
                    .map(|(u, src)| {
                        inlay_hints(
                            u,
                            src,
                            start_line,
                            end_line,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(hints))]
            }
            "textDocument/documentHighlight" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let highlights = self
                    .open_docs
                    .get(&uri)
                    .map(|src| document_highlights(src, line, character))
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(highlights))]
            }
            "textDocument/selectionRange" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let mut positions: Vec<(u32, u32)> = Vec::new();
                if let Some(pos_arr) = params
                    .and_then(|p| p.get("positions"))
                    .and_then(JsonValue::as_array)
                {
                    for p in pos_arr {
                        let line = p
                            .get("line")
                            .and_then(JsonValue::as_i64)
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(0);
                        let ch = p
                            .get("character")
                            .and_then(JsonValue::as_i64)
                            .and_then(|v| u32::try_from(v).ok())
                            .unwrap_or(0);
                        positions.push((line, ch));
                    }
                }
                let ranges = uri
                    .and_then(|u| self.open_docs.get(u))
                    .map(|src| selection_ranges(src, &positions))
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(ranges))]
            }
            "textDocument/codeLens" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let lenses = uri
                    .and_then(|u| self.open_docs.get(u).map(|src| (u, src)))
                    .map(|(u, src)| {
                        code_lenses(u, src, self.workspace_root.as_deref(), &self.open_docs)
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(lenses))]
            }
            "textDocument/prepareCallHierarchy" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, json_arr(Vec::new()))];
                };
                let items = self
                    .open_docs
                    .get(&uri)
                    .map(|src| {
                        prepare_call_hierarchy(
                            &uri,
                            src,
                            line,
                            character,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(items))]
            }
            "callHierarchy/incomingCalls" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let calls = params
                    .and_then(|p| p.get("item"))
                    .map(|item| {
                        call_hierarchy_incoming_calls(
                            item,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(calls))]
            }
            "callHierarchy/outgoingCalls" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let calls = params
                    .and_then(|p| p.get("item"))
                    .map(|item| {
                        call_hierarchy_outgoing_calls(
                            item,
                            self.workspace_root.as_deref(),
                            &self.open_docs,
                        )
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(calls))]
            }
            "textDocument/documentLink" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let uri = params
                    .and_then(|p| p.get("textDocument"))
                    .and_then(|td| td.get("uri"))
                    .and_then(JsonValue::as_str);
                let links = uri
                    .and_then(|u| self.open_docs.get(u).map(|src| (u, src)))
                    .map(|(u, src)| {
                        document_links(u, src, self.workspace_root.as_deref(), &self.open_docs)
                    })
                    .unwrap_or_default();
                vec![jsonrpc_response(req_id, json_arr(links))]
            }
            "textDocument/linkedEditingRange" => {
                let Some(req_id) = id else {
                    return Vec::new();
                };
                let Some((uri, line, character)) = extract_text_pos(params) else {
                    return vec![jsonrpc_response(req_id, JsonValue::Null)];
                };
                let linked = self
                    .open_docs
                    .get(&uri)
                    .and_then(|src| linked_editing_ranges(src, line, character))
                    .unwrap_or(JsonValue::Null);
                vec![jsonrpc_response(req_id, linked)]
            }
            other => id.map_or_else(Vec::new, |req_id| {
                vec![jsonrpc_error(
                    req_id,
                    -32601,
                    &format!("Method not found: {other}"),
                )]
            }),
        }
    }

    fn publish_diagnostics_notif(&self, uri: &str, text: &str) -> String {
        let diags = compute_diagnostics(uri, text, self.workspace_root.as_deref(), &self.open_docs);
        jsonrpc_notification(
            "textDocument/publishDiagnostics",
            json_obj(vec![
                ("uri", json_str(uri)),
                ("diagnostics", json_arr(diags)),
            ]),
        )
    }
}

fn extract_text_pos(params: Option<&JsonValue>) -> Option<(String, u32, u32)> {
    let p = params?;
    let uri = p.get("textDocument")?.get("uri")?.as_str()?.to_string();
    let pos = p.get("position")?;
    let line = pos.get("line")?.as_i64()? as u32;
    let character = pos.get("character")?.as_i64()? as u32;
    Some((uri, line, character))
}
