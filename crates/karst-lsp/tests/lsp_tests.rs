use std::fs;
use std::io::{BufReader, Cursor};
use std::path::PathBuf;

use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_lsp::protocol::{
    lsp_pos_to_offset, offset_to_lsp_pos, path_to_uri, read_lsp_message, write_lsp_message,
};
use karst_lsp::LspServer;

fn frame(msg: &str) -> String {
    format!("Content-Length: {}\r\n\r\n{}", msg.len(), msg)
}

#[test]
fn utf16_position_mapping_handles_multibyte_characters() {
    // Line 0: "SELECT '😀', x" (emoji 😀 is 4 UTF-8 bytes, 2 UTF-16 code units)
    // Line 1: "FROM t"
    let src = "SELECT '😀', x\nFROM t";
    let x_byte = src.find('x').unwrap() as u32;
    let (line, col) = offset_to_lsp_pos(src, x_byte);
    assert_eq!(line, 0);
    // S(1) E(2) L(3) E(4) C(5) T(6) ' '(7) '(8) 😀(10) '(11) ,(12) ' '(13) => x starts at 13
    assert_eq!(col, 13);
    assert_eq!(lsp_pos_to_offset(src, 0, 13), x_byte as usize);

    let from_byte = src.find("FROM").unwrap() as u32;
    assert_eq!(offset_to_lsp_pos(src, from_byte), (1, 0));
    assert_eq!(lsp_pos_to_offset(src, 1, 0), from_byte as usize);
}

#[test]
fn lsp_lifecycle_diagnostics_and_formatting_over_stdio() {
    let broken_doc = "SELECT FROM;";
    let clean_doc = "select a,b from tbl;";

    let mut input_stream = String::new();
    input_stream.push_str(&frame(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    ));
    input_stream.push_str(&frame(
        r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
    ));
    input_stream.push_str(&frame(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"file:///tmp/test_model.sql","languageId":"sql","version":1,"text":"{}"}}}}}}"#,
        broken_doc
    )));
    input_stream.push_str(&frame(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didChange","params":{{"textDocument":{{"uri":"file:///tmp/test_model.sql","version":2}},"contentChanges":[{{"text":"{}"}}]}}}}"#,
        clean_doc
    )));
    input_stream.push_str(&frame(
        r#"{"jsonrpc":"2.0","id":2,"method":"textDocument/formatting","params":{"textDocument":{"uri":"file:///tmp/test_model.sql"},"options":{"tabSize":2,"insertSpaces":true}}}"#,
    ));
    input_stream.push_str(&frame(
        r#"{"jsonrpc":"2.0","id":3,"method":"shutdown","params":null}"#,
    ));
    input_stream.push_str(&frame(r#"{"jsonrpc":"2.0","method":"exit","params":null}"#));

    let mut reader = BufReader::new(Cursor::new(input_stream.into_bytes()));
    let mut output_bytes = Vec::new();
    let mut srv = LspServer::new();
    srv.run_stdio(&mut reader, &mut output_bytes).unwrap();
    assert!(srv.shutdown_requested());
    assert!(srv.should_exit());

    let mut out_reader = BufReader::new(Cursor::new(output_bytes));
    let mut messages = Vec::new();
    while let Some(raw) = read_lsp_message(&mut out_reader).unwrap() {
        messages.push(parse_json(&raw).unwrap());
    }
    assert_eq!(messages.len(), 5);

    // 1. Initialize response
    assert_eq!(messages[0].get("id").and_then(JsonValue::as_i64), Some(1));
    assert_eq!(
        messages[0]
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("hoverProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // 2. didOpen publishes non-empty parse diagnostics
    assert_eq!(
        messages[1].get("method").and_then(JsonValue::as_str),
        Some("textDocument/publishDiagnostics")
    );
    let open_diags = messages[1]
        .get("params")
        .and_then(|p| p.get("diagnostics"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(!open_diags.is_empty());

    // 3. didChange with valid SQL clears diagnostics
    let change_diags = messages[2]
        .get("params")
        .and_then(|p| p.get("diagnostics"))
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(change_diags.is_empty());

    // 4. formatting returns formatted TextEdit
    let edits = messages[3]
        .get("result")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(edits.len(), 1);
    let new_text = edits[0].get("newText").and_then(JsonValue::as_str).unwrap();
    assert!(new_text.contains("SELECT"));
    assert!(new_text.contains("FROM tbl;"));

    // 5. shutdown response
    assert_eq!(messages[4].get("id").and_then(JsonValue::as_i64), Some(3));
}

#[test]
fn lsp_hover_definition_and_completion_against_lakehouse_project() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let gold_path = root.join("models/gold_orders_mv.sql");
    let gold_uri = path_to_uri(&gold_path);
    let gold_src = fs::read_to_string(&gold_path).unwrap();

    let mut srv = LspServer::new();
    let mut dummy_buf = Vec::new();
    write_lsp_message(&mut dummy_buf, "{}").unwrap();

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(silver_src).to_json_string()
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{gold_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(gold_src).to_json_string()
    ));

    // 1. Go-to-definition on @safe_div (line 35, character 4) -> examples/lakehouse/macros/math.sql
    let def_macro_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":10,"method":"textDocument/definition","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":35,"character":4}}}}}}"#
    ));
    let def_macro_json = parse_json(&def_macro_out[0]).unwrap();
    let macro_target_uri = def_macro_json
        .get("result")
        .and_then(|r| r.get("uri"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(macro_target_uri.ends_with("examples/lakehouse/macros/math.sql"));

    // 2. Hover on `avg_item_price` (line 35, character 41) -> DOUBLE + lineage
    let hover_col_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":11,"method":"textDocument/hover","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":35,"character":41}}}}}}"#
    ));
    let hover_col_json = parse_json(&hover_col_out[0]).unwrap();
    let hover_col_val = hover_col_json
        .get("result")
        .and_then(|r| r.get("contents"))
        .and_then(|c| c.get("value"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(hover_col_val.contains("DOUBLE"));
    assert!(hover_col_val.contains("net_revenue"));

    // 3. Go-to-definition on upstream model reference `lakehouse.silver.orders` in gold_orders_mv.sql (line 19, character 22)
    let def_model_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":12,"method":"textDocument/definition","params":{{"textDocument":{{"uri":"{gold_uri}"}},"position":{{"line":19,"character":22}}}}}}"#
    ));
    let def_model_json = parse_json(&def_model_out[0]).unwrap();
    let model_target_uri = def_model_json
        .get("result")
        .and_then(|r| r.get("uri"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert_eq!(model_target_uri, silver_uri);

    // 4. Completion at `@sa` (line 35, character 5 in silver_orders.sql) -> returns `@safe_div`
    let comp_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":13,"method":"textDocument/completion","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":35,"character":5}}}}}}"#
    ));
    let comp_json = parse_json(&comp_out[0]).unwrap();
    let labels: Vec<&str> = comp_json
        .get("result")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .filter_map(|item| item.get("label").and_then(JsonValue::as_str))
        .collect();
    assert!(labels.contains(&"@safe_div"));
}

#[test]
fn lsp_document_symbols_lists_models_ctes_macros_and_audits() {
    let doc_src = "\
MACRO safe_div(num, den) AS CASE WHEN @den = 0 THEN NULL ELSE @num / @den END;

AUDIT (
  name positive_revenue
);
SELECT * FROM @this_model WHERE rev < 0;

MODEL (
  name lakehouse.silver.orders,
  kind FULL
);
WITH deduped AS (
  SELECT id, rev FROM lakehouse.bronze.orders_raw
)
SELECT id, rev FROM deduped;
";
    let uri = "file:///tmp/karst_symbols_test.sql";
    let mut srv = LspServer::new();

    let init_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    );
    let init_json = parse_json(&init_out[0]).unwrap();
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("documentSymbolProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(doc_src.to_string()).to_json_string()
    ));

    let sym_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentSymbol","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
    ));
    let sym_json = parse_json(&sym_out[0]).unwrap();
    let symbols = sym_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("documentSymbol result array");

    let names: Vec<&str> = symbols
        .iter()
        .filter_map(|s| s.get("name").and_then(JsonValue::as_str))
        .collect();
    assert!(names.contains(&"@safe_div"), "missing macro: {names:?}");
    assert!(
        names.contains(&"positive_revenue"),
        "missing audit: {names:?}"
    );
    assert!(
        names.contains(&"lakehouse.silver.orders"),
        "missing model: {names:?}"
    );

    let model_sym = symbols
        .iter()
        .find(|s| s.get("name").and_then(JsonValue::as_str) == Some("lakehouse.silver.orders"))
        .expect("model symbol");
    let children = model_sym
        .get("children")
        .and_then(JsonValue::as_array)
        .expect("model symbol children");
    let child_names: Vec<&str> = children
        .iter()
        .filter_map(|c| c.get("name").and_then(JsonValue::as_str))
        .collect();
    assert!(
        child_names.contains(&"deduped"),
        "missing CTE child symbol: {child_names:?}"
    );
}

#[test]
fn lsp_references_finds_macro_and_model_usages_across_project() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let math_path = root.join("macros/math.sql");
    let math_uri = path_to_uri(&math_path);
    let math_src = fs::read_to_string(&math_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).unwrap();
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("referencesProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(silver_src).to_json_string()
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(math_src).to_json_string()
    ));

    // 1. Macro references from `MACRO safe_div` declaration (line 1, col 8) including declaration
    let macro_refs_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":20,"method":"textDocument/references","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":8}},"context":{{"includeDeclaration":true}}}}}}"#
    ));
    let macro_refs_json = parse_json(&macro_refs_out[0]).unwrap();
    let macro_uris: Vec<&str> = macro_refs_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("macro references array")
        .iter()
        .filter_map(|loc| loc.get("uri").and_then(JsonValue::as_str))
        .collect();
    assert!(
        macro_uris.iter().any(|u| u.ends_with("macros/math.sql")),
        "missing macro declaration URI in {macro_uris:?}"
    );
    assert!(
        macro_uris
            .iter()
            .any(|u| u.ends_with("models/silver_orders.sql")),
        "missing macro call site URI in {macro_uris:?}"
    );

    // 2. Model references from `name lakehouse.silver.orders` (line 2, col 10) excluding declaration
    let model_refs_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":21,"method":"textDocument/references","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":2,"character":10}},"context":{{"includeDeclaration":false}}}}}}"#
    ));
    let model_refs_json = parse_json(&model_refs_out[0]).unwrap();
    let model_uris: Vec<&str> = model_refs_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("model references array")
        .iter()
        .filter_map(|loc| loc.get("uri").and_then(JsonValue::as_str))
        .collect();
    assert!(
        model_uris
            .iter()
            .any(|u| u.ends_with("models/gold_orders_mv.sql")),
        "missing gold MV consumer URI in {model_uris:?}"
    );
    assert!(
        !model_uris
            .iter()
            .any(|u| u.ends_with("models/silver_orders.sql")),
        "declaration should be excluded when includeDeclaration=false: {model_uris:?}"
    );
}

#[test]
fn lsp_prepare_rename_and_rename_updates_macro_and_model_across_files() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let math_path = root.join("macros/math.sql");
    let math_uri = path_to_uri(&math_path);
    let math_src = fs::read_to_string(&math_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).unwrap();
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("renameProvider"))
            .and_then(|rp| rp.get("prepareProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(silver_src).to_json_string()
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(math_src).to_json_string()
    ));

    // 1. `prepareRename` on `@safe_div` call site in silver_orders.sql (line 35, col 4)
    let prep_user = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":30,"method":"textDocument/prepareRename","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":35,"character":4}}}}}}"#
    ));
    let prep_user_json = parse_json(&prep_user[0]).unwrap();
    assert_eq!(
        prep_user_json
            .get("result")
            .and_then(|r| r.get("placeholder"))
            .and_then(JsonValue::as_str),
        Some("safe_div")
    );

    // 2. `prepareRename` on built-in `@start_ts` in silver_orders.sql (line 28, col 21) -> null
    let prep_builtin = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":31,"method":"textDocument/prepareRename","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":28,"character":21}}}}}}"#
    ));
    let prep_builtin_json = parse_json(&prep_builtin[0]).unwrap();
    assert_eq!(prep_builtin_json.get("result"), Some(&JsonValue::Null));

    // 3. `textDocument/rename` `safe_div` -> `safe_divide` updates macros/math.sql & models/silver_orders.sql
    let ren_macro = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":32,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":8}},"newName":"safe_divide"}}}}"#
    ));
    let ren_macro_json = parse_json(&ren_macro[0]).unwrap();
    let changes = ren_macro_json
        .get("result")
        .and_then(|r| r.get("changes"))
        .and_then(JsonValue::as_object)
        .expect("macro rename WorkspaceEdit changes map");
    let math_edits = changes
        .get(&math_uri)
        .and_then(JsonValue::as_array)
        .expect("math.sql edits");
    assert_eq!(
        math_edits[0].get("newText").and_then(JsonValue::as_str),
        Some("safe_divide")
    );
    let silver_edits = changes
        .get(&silver_uri)
        .and_then(JsonValue::as_array)
        .expect("silver_orders.sql edits");
    assert_eq!(
        silver_edits[0].get("newText").and_then(JsonValue::as_str),
        Some("@safe_divide")
    );

    // 4. `textDocument/rename` model `lakehouse.silver.orders` -> `lakehouse.silver.orders_v2`
    let gold_uri = path_to_uri(&root.join("models/gold_orders_mv.sql"));
    let ren_model = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":33,"method":"textDocument/rename","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":2,"character":10}},"newName":"lakehouse.silver.orders_v2"}}}}"#
    ));
    let ren_model_json = parse_json(&ren_model[0]).unwrap();
    let m_changes = ren_model_json
        .get("result")
        .and_then(|r| r.get("changes"))
        .and_then(JsonValue::as_object)
        .expect("model rename WorkspaceEdit changes map");
    assert!(m_changes.contains_key(&silver_uri));
    assert!(m_changes.contains_key(&gold_uri));
}

#[test]
fn lsp_workspace_symbol_searches_models_macros_and_audits() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).unwrap();
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("workspaceSymbolProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    // Query "" across disk project without opening any file first
    let all_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":40,"method":"workspace/symbol","params":{"query":""}}"#,
    );
    let all_json = parse_json(&all_out[0]).unwrap();
    let all_names: Vec<&str> = all_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("workspace/symbol array")
        .iter()
        .filter_map(|s| s.get("name").and_then(JsonValue::as_str))
        .collect();
    assert!(
        all_names.contains(&"lakehouse.silver.orders"),
        "missing silver model: {all_names:?}"
    );
    assert!(
        all_names.contains(&"internal.gold.orders_daily_mv"),
        "missing gold MV model: {all_names:?}"
    );
    assert!(
        all_names.contains(&"@safe_div"),
        "missing @safe_div macro: {all_names:?}"
    );
    assert!(
        all_names.contains(&"positive_revenue"),
        "missing positive_revenue audit: {all_names:?}"
    );

    // Filtered query "orders"
    let filtered_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":41,"method":"workspace/symbol","params":{"query":"orders"}}"#,
    );
    let filtered_json = parse_json(&filtered_out[0]).unwrap();
    let filtered_names: Vec<&str> = filtered_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("filtered workspace/symbol array")
        .iter()
        .filter_map(|s| s.get("name").and_then(JsonValue::as_str))
        .collect();
    assert!(filtered_names.contains(&"lakehouse.silver.orders"));
    assert!(filtered_names.contains(&"internal.gold.orders_daily_mv"));
    assert!(!filtered_names.contains(&"@safe_div"));
}

#[test]
fn lsp_code_actions_offers_select_star_expansion_and_formatting() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let tmp_uri = path_to_uri(&root.join("models/tmp_star_4p.sql"));
    let star_src = "MODEL (\n  name lakehouse.gold.tmp_star_4p,\n  kind FULL\n);\nselect * from lakehouse.silver.orders;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).unwrap();
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("codeActionProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{tmp_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(star_src.to_string()).to_json_string()
    ));

    let ca_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":50,"method":"textDocument/codeAction","params":{{"textDocument":{{"uri":"{tmp_uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":4,"character":39}}}},"context":{{"diagnostics":[]}}}}}}"#
    ));
    let ca_json = parse_json(&ca_out[0]).unwrap();
    let actions = ca_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("codeAction array");

    let expand_action = actions
        .iter()
        .find(|a| {
            a.get("title").and_then(JsonValue::as_str)
                == Some("Expand SELECT * to explicit columns")
        })
        .expect("Expand SELECT * code action");
    let edits = expand_action
        .get("edit")
        .and_then(|e| e.get("changes"))
        .and_then(|c| c.get(&tmp_uri))
        .and_then(JsonValue::as_array)
        .expect("expand text edits");
    let new_text = edits[0]
        .get("newText")
        .and_then(JsonValue::as_str)
        .expect("newText");
    assert!(
        new_text.contains("order_id"),
        "missing order_id: {new_text}"
    );
    assert!(
        new_text.contains("avg_item_price"),
        "missing avg_item_price: {new_text}"
    );
    assert!(
        !new_text.contains('*'),
        "SELECT * should be fully expanded: {new_text}"
    );

    assert!(
        actions.iter().any(|a| {
            a.get("title").and_then(JsonValue::as_str) == Some("Format SQL with Karst")
        }),
        "missing Format SQL code action in {actions:?}"
    );
}

#[test]
fn lsp_semantic_tokens_full_classifies_comments_hints_macros_and_keywords() {
    let uri = "file:///semantic.sql";
    let src = "-- comment\nSELECT /*+ BROADCAST */ @safe_div(a, 1), 'hi' FROM t;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    );
    let init_resp = parse_json(&init_out[0]).expect("parse initialize response");
    let token_types = init_resp
        .get("result")
        .and_then(|r| r.get("capabilities"))
        .and_then(|c| c.get("semanticTokensProvider"))
        .and_then(|p| p.get("legend"))
        .and_then(|l| l.get("tokenTypes"))
        .and_then(JsonValue::as_array)
        .expect("semanticTokensProvider.legend.tokenTypes must be an array");
    assert_eq!(token_types.len(), 7);
    assert_eq!(token_types[0].as_str(), Some("keyword"));
    assert_eq!(token_types[1].as_str(), Some("macro"));
    assert_eq!(token_types[2].as_str(), Some("decorator"));
    assert_eq!(token_types[3].as_str(), Some("comment"));
    assert_eq!(token_types[4].as_str(), Some("string"));
    assert_eq!(token_types[5].as_str(), Some("number"));
    assert_eq!(token_types[6].as_str(), Some("variable"));

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(src.to_string()).to_json_string()
    ));

    let sem_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/semanticTokens/full","params":{{"textDocument":{{"uri":"{uri}"}}}}}}"#
    ));
    let sem_resp = parse_json(&sem_out[0]).expect("parse semanticTokens/full response");
    let data = sem_resp
        .get("result")
        .and_then(|r| r.get("data"))
        .and_then(JsonValue::as_array)
        .expect("semanticTokens/full result.data must be an array");
    assert!(data.len().is_multiple_of(5));
    assert!(!data.is_empty());

    let types: Vec<i64> = data
        .as_chunks::<5>()
        .0
        .iter()
        .map(|chunk| chunk[3].as_i64().expect("token type integer"))
        .collect();
    assert!(types.contains(&3), "expected comment (3) in {types:?}");
    assert!(types.contains(&0), "expected keyword (0) in {types:?}");
    assert!(
        types.contains(&2),
        "expected decorator/hint (2) in {types:?}"
    );
    assert!(types.contains(&1), "expected macro (1) in {types:?}");
    assert!(types.contains(&5), "expected number (5) in {types:?}");
    assert!(types.contains(&4), "expected string (4) in {types:?}");
}

#[test]
fn lsp_signature_help_resolves_project_macros_builtins_and_doris_functions() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);
    let doc_uri = path_to_uri(&root.join("models/sig_test.sql"));
    let src = "SELECT @safe_div(a, b), @if(x, 1, 2), DATE_TRUNC(ts, 'day') FROM t;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    let trigger_chars = init_json
        .get("result")
        .and_then(|r| r.get("capabilities"))
        .and_then(|c| c.get("signatureHelpProvider"))
        .and_then(|s| s.get("triggerCharacters"))
        .and_then(JsonValue::as_array)
        .expect("signatureHelpProvider.triggerCharacters");
    let chars: Vec<&str> = trigger_chars.iter().filter_map(JsonValue::as_str).collect();
    assert!(chars.contains(&"(") && chars.contains(&","));

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{doc_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(src.to_string()).to_json_string()
    ));

    // 1. Project macro `@safe_div(a` -> activeParameter 0
    let col_a = src.find("(a,").unwrap() + 2;
    let out1 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/signatureHelp","params":{{"textDocument":{{"uri":"{doc_uri}"}},"position":{{"line":0,"character":{col_a}}}}}}}"#
    ));
    let r1 = parse_json(&out1[0]).unwrap();
    let res1 = r1.get("result").unwrap();
    assert_eq!(
        res1.get("activeParameter").and_then(JsonValue::as_i64),
        Some(0)
    );
    let sig1 = &res1
        .get("signatures")
        .and_then(JsonValue::as_array)
        .unwrap()[0];
    assert_eq!(
        sig1.get("label").and_then(JsonValue::as_str),
        Some("@safe_div(num, den)")
    );
    assert_eq!(
        sig1.get("parameters")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(2)
    );

    // 2. Project macro `@safe_div(a, b` -> activeParameter 1
    let col_b = src.find(", b)").unwrap() + 3;
    let out2 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/signatureHelp","params":{{"textDocument":{{"uri":"{doc_uri}"}},"position":{{"line":0,"character":{col_b}}}}}}}"#
    ));
    let r2 = parse_json(&out2[0]).unwrap();
    assert_eq!(
        r2.get("result")
            .and_then(|r| r.get("activeParameter"))
            .and_then(JsonValue::as_i64),
        Some(1)
    );

    // 3. Builtin macro `@if(x, 1, 2)` inside 3rd arg -> activeParameter 2
    let col_if = src.find("1, 2)").unwrap() + 4;
    let out3 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/signatureHelp","params":{{"textDocument":{{"uri":"{doc_uri}"}},"position":{{"line":0,"character":{col_if}}}}}}}"#
    ));
    let r3 = parse_json(&out3[0]).unwrap();
    let res3 = r3.get("result").unwrap();
    assert_eq!(
        res3.get("activeParameter").and_then(JsonValue::as_i64),
        Some(2)
    );
    assert_eq!(
        res3.get("signatures")
            .and_then(JsonValue::as_array)
            .unwrap()[0]
            .get("label")
            .and_then(JsonValue::as_str),
        Some("@if(cond, then_expr, else_expr)")
    );

    // 4. Builtin SQL function `DATE_TRUNC(ts, 'day')` inside 2nd arg -> activeParameter 1
    let col_dt = src.find("ts, 'day'").unwrap() + 5;
    let out4 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":5,"method":"textDocument/signatureHelp","params":{{"textDocument":{{"uri":"{doc_uri}"}},"position":{{"line":0,"character":{col_dt}}}}}}}"#
    ));
    let r4 = parse_json(&out4[0]).unwrap();
    let res4 = r4.get("result").unwrap();
    assert_eq!(
        res4.get("activeParameter").and_then(JsonValue::as_i64),
        Some(1)
    );
    assert_eq!(
        res4.get("signatures")
            .and_then(JsonValue::as_array)
            .unwrap()[0]
            .get("label")
            .and_then(JsonValue::as_str),
        Some("DATE_TRUNC(datetime, unit)")
    );
}

#[test]
fn lsp_folding_ranges_and_inlay_hints_cover_models_comments_and_macros() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);
    let doc_uri = path_to_uri(&root.join("models/fold_inlay_4s.sql"));
    let src = "\
-- comment line 1
-- comment line 2
MODEL (
  name lakehouse.gold.fold_inlay_4s,
  kind VIEW
);
SELECT
  @safe_div(revenue, qty) AS avg_rev,
  @if(@env = 'prod', 1, 0) AS is_prod
FROM t;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    let caps = init_json
        .get("result")
        .and_then(|r| r.get("capabilities"))
        .expect("capabilities object");
    assert_eq!(
        caps.get("foldingRangeProvider")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        caps.get("inlayHintProvider").and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{doc_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(src.to_string()).to_json_string()
    ));

    let fold_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/foldingRange","params":{{"textDocument":{{"uri":"{doc_uri}"}}}}}}"#
    ));
    let fold_json = parse_json(&fold_out[0]).unwrap();
    let folds = fold_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("foldingRange array");
    assert!(
        folds.iter().any(|f| {
            f.get("startLine").and_then(JsonValue::as_i64) == Some(0)
                && f.get("endLine").and_then(JsonValue::as_i64) == Some(1)
                && f.get("kind").and_then(JsonValue::as_str) == Some("comment")
        }),
        "expected comment fold 0..1 in {folds:?}"
    );
    assert!(
        folds.iter().any(|f| {
            f.get("startLine").and_then(JsonValue::as_i64) == Some(2)
                && f.get("endLine").and_then(JsonValue::as_i64).unwrap_or(0) >= 5
        }),
        "expected MODEL fold starting at line 2 in {folds:?}"
    );

    let hint_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/inlayHint","params":{{"textDocument":{{"uri":"{doc_uri}"}},"range":{{"start":{{"line":0,"character":0}},"end":{{"line":20,"character":0}}}}}}}}"#
    ));
    let hint_json = parse_json(&hint_out[0]).unwrap();
    let hints = hint_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("inlayHint array");
    let labels: Vec<&str> = hints
        .iter()
        .filter_map(|h| h.get("label").and_then(JsonValue::as_str))
        .collect();
    for expected in ["num:", "den:", "cond:", "then_expr:", "else_expr:"] {
        assert!(
            labels.contains(&expected),
            "expected inlay hint `{expected}` in {labels:?}"
        );
    }
    assert!(hints
        .iter()
        .all(|h| h.get("kind").and_then(JsonValue::as_i64) == Some(2)));
}

#[test]
fn lsp_document_highlight_matches_macros_ctes_and_columns() {
    let uri = "file:///highlight_4t.sql";
    let src = "MACRO dbl(x) AS @x * 2;\nWITH base AS (SELECT id, @dbl(id) AS d FROM src)\nSELECT id, d, @dbl(d) FROM base;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    );
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("documentHighlightProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(src.to_string()).to_json_string()
    ));

    // 1. Macro `@dbl` on line 1 -> 1 Write (`MACRO dbl`) + 2 Reads (`@dbl`)
    let line1 = src.lines().nth(1).unwrap();
    let col_dbl = line1.find("@dbl").unwrap() + 1;
    let out1 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentHighlight","params":{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":1,"character":{col_dbl}}}}}}}"#
    ));
    let r1 = parse_json(&out1[0]).unwrap();
    let hl1 = r1
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("macro highlights");
    assert_eq!(hl1.len(), 3, "expected 3 highlights for @dbl: {hl1:?}");
    assert_eq!(
        hl1.iter()
            .filter(|h| h.get("kind").and_then(JsonValue::as_i64) == Some(3))
            .count(),
        1
    );
    assert_eq!(
        hl1.iter()
            .filter(|h| h.get("kind").and_then(JsonValue::as_i64) == Some(2))
            .count(),
        2
    );

    // 2. CTE `base` on line 1 -> 1 Write (`WITH base AS (`) + 1 Read (`FROM base`)
    let col_base = line1.find("base").unwrap() + 1;
    let out2 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/documentHighlight","params":{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":1,"character":{col_base}}}}}}}"#
    ));
    let r2 = parse_json(&out2[0]).unwrap();
    let hl2 = r2
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("base highlights");
    assert_eq!(hl2.len(), 2, "expected 2 highlights for base: {hl2:?}");
    assert_eq!(hl2[0].get("kind").and_then(JsonValue::as_i64), Some(3));
    assert_eq!(hl2[1].get("kind").and_then(JsonValue::as_i64), Some(2));

    // 3. Keyword `SELECT` -> empty highlights
    let out3 = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/documentHighlight","params":{{"textDocument":{{"uri":"{uri}"}},"position":{{"line":2,"character":2}}}}}}"#
    ));
    let r3 = parse_json(&out3[0]).unwrap();
    let hl3 = r3
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("keyword highlights");
    assert!(hl3.is_empty());
}

#[test]
fn lsp_selection_range_expands_from_token_to_parens_cte_model_and_document() {
    let uri = "file:///selrange_4u.sql";
    let src = "MODEL (\n  name lakehouse.gold.sel_4u,\n  kind VIEW\n);\nWITH cte AS (\n  SELECT (a + b) AS total FROM src\n)\nSELECT total FROM cte;";

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    );
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("selectionRangeProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(src.to_string()).to_json_string()
    ));

    // Line 5 is `  SELECT (a + b) AS total FROM src`, char 10 is `a`
    let line5 = src.lines().nth(5).unwrap();
    let col_a = line5.find("(a").unwrap() + 1;
    let out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/selectionRange","params":{{"textDocument":{{"uri":"{uri}"}},"positions":[{{"line":5,"character":{col_a}}}]}}}}"#
    ));
    let resp = parse_json(&out[0]).unwrap();
    let arr = resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("selectionRange result array");
    assert_eq!(arr.len(), 1);

    let mut cur = Some(&arr[0]);
    let mut depth = 0usize;
    let mut prev_span_width: Option<i64> = None;
    while let Some(node) = cur {
        let range = node.get("range").expect("selection range node.range");
        let start = range.get("start").expect("range.start");
        let end = range.get("end").expect("range.end");
        let sl = start.get("line").and_then(JsonValue::as_i64).unwrap();
        let sc = start.get("character").and_then(JsonValue::as_i64).unwrap();
        let el = end.get("line").and_then(JsonValue::as_i64).unwrap();
        let ec = end.get("character").and_then(JsonValue::as_i64).unwrap();
        let width = (el - sl) * 1000 + (ec - sc);
        if let Some(prev) = prev_span_width {
            assert!(
                width > prev,
                "expected parent width {width} > child width {prev}"
            );
        }
        prev_span_width = Some(width);
        depth += 1;
        cur = node.get("parent");
    }
    assert!(
        depth >= 4,
        "expected >= 4 nested selection ranges (token -> paren -> CTE/query -> doc), got {depth}"
    );
}

#[test]
fn lsp_code_lens_annotates_models_macros_and_audits_with_reference_counts() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let math_path = root.join("macros/math.sql");
    let math_uri = path_to_uri(&math_path);
    let math_src = fs::read_to_string(&math_path).unwrap();

    let audit_path = root.join("audits/positive_revenue.sql");
    let audit_uri = path_to_uri(&audit_path);
    let audit_src = fs::read_to_string(&audit_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("codeLensProvider"))
            .is_some(),
        "expected codeLensProvider capability: {init_json:?}"
    );

    for (u, s) in [
        (&silver_uri, &silver_src),
        (&math_uri, &math_src),
        (&audit_uri, &audit_src),
    ] {
        srv.handle_message(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{u}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(s.clone()).to_json_string()
        ));
    }

    // 1. Model codeLens on `models/silver_orders.sql`
    let model_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/codeLens","params":{{"textDocument":{{"uri":"{silver_uri}"}}}}}}"#
    ));
    let model_resp = parse_json(&model_out[0]).unwrap();
    let model_lenses = model_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("model codeLens array");
    assert_eq!(model_lenses.len(), 1);
    let model_title = model_lenses[0]
        .get("command")
        .and_then(|c| c.get("title"))
        .and_then(JsonValue::as_str)
        .expect("model lens title");
    assert!(model_title.starts_with("Model ("), "got {model_title}");
    assert!(model_title.contains("1 reference"), "got {model_title}");
    assert!(model_title.contains("columns"), "got {model_title}");
    assert!(model_lenses[0].get("range").is_some());

    // 2. Macro codeLens on `macros/math.sql`
    let macro_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/codeLens","params":{{"textDocument":{{"uri":"{math_uri}"}}}}}}"#
    ));
    let macro_resp = parse_json(&macro_out[0]).unwrap();
    let macro_lenses = macro_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("macro codeLens array");
    assert_eq!(macro_lenses.len(), 1);
    let macro_title = macro_lenses[0]
        .get("command")
        .and_then(|c| c.get("title"))
        .and_then(JsonValue::as_str)
        .expect("macro lens title");
    assert!(macro_title.starts_with("Macro"), "got {macro_title}");
    assert!(macro_title.contains("1 reference"), "got {macro_title}");

    // 3. Audit codeLens on `audits/positive_revenue.sql`
    let audit_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/codeLens","params":{{"textDocument":{{"uri":"{audit_uri}"}}}}}}"#
    ));
    let audit_resp = parse_json(&audit_out[0]).unwrap();
    let audit_lenses = audit_resp
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("audit codeLens array");
    assert_eq!(audit_lenses.len(), 1);
    let audit_title = audit_lenses[0]
        .get("command")
        .and_then(|c| c.get("title"))
        .and_then(JsonValue::as_str)
        .expect("audit lens title");
    assert!(audit_title.starts_with("Audit"), "got {audit_title}");
    assert!(audit_title.contains("reference"), "got {audit_title}");
}

#[test]
fn lsp_call_hierarchy_traces_model_and_macro_incoming_and_outgoing_calls() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let math_path = root.join("macros/math.sql");
    let math_uri = path_to_uri(&math_path);
    let math_src = fs::read_to_string(&math_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("callHierarchyProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(silver_src).to_json_string()
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(math_src).to_json_string()
    ));

    // 1. Prepare call hierarchy on `lakehouse.silver.orders` (line 2, col 10)
    let prep_model_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/prepareCallHierarchy","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":2,"character":10}}}}}}"#
    ));
    let prep_model_json = parse_json(&prep_model_out[0]).unwrap();
    let model_items = prep_model_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("prepareCallHierarchy items");
    assert_eq!(model_items.len(), 1);
    assert_eq!(
        model_items[0].get("name").and_then(JsonValue::as_str),
        Some("prod_ml.lakehouse.silver.orders")
    );
    assert_eq!(
        model_items[0].get("kind").and_then(JsonValue::as_i64),
        Some(5)
    );

    // 2. Incoming calls to `silver.orders` -> `gold.orders_daily_mv`
    let item_str = model_items[0].to_json_string();
    let inc_model_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"callHierarchy/incomingCalls","params":{{"item":{item_str}}}}}"#
    ));
    let inc_model_json = parse_json(&inc_model_out[0]).unwrap();
    let inc_calls = inc_model_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("incomingCalls array");
    assert!(
        inc_calls.iter().any(|c| {
            c.get("from")
                .and_then(|f| f.get("name"))
                .and_then(JsonValue::as_str)
                == Some("prod_ml.internal.gold.orders_daily_mv")
                && c.get("fromRanges")
                    .and_then(JsonValue::as_array)
                    .is_some_and(|r| !r.is_empty())
        }),
        "expected gold.orders_daily_mv incoming call: {inc_calls:?}"
    );

    // 3. Outgoing calls from `silver.orders` -> includes macro `safe_div` (kind 12)
    let out_model_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"callHierarchy/outgoingCalls","params":{{"item":{item_str}}}}}"#
    ));
    let out_model_json = parse_json(&out_model_out[0]).unwrap();
    let out_calls = out_model_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("outgoingCalls array");
    assert!(
        out_calls.iter().any(|c| {
            c.get("to")
                .and_then(|t| t.get("name"))
                .and_then(JsonValue::as_str)
                == Some("safe_div")
                && c.get("to")
                    .and_then(|t| t.get("kind"))
                    .and_then(JsonValue::as_i64)
                    == Some(12)
        }),
        "expected safe_div outgoing call: {out_calls:?}"
    );

    // 4. Prepare call hierarchy on `MACRO safe_div` (line 1, col 8) + incomingCalls
    let prep_mac_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":5,"method":"textDocument/prepareCallHierarchy","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":8}}}}}}"#
    ));
    let prep_mac_json = parse_json(&prep_mac_out[0]).unwrap();
    let mac_items = prep_mac_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("macro prepareCallHierarchy items");
    assert_eq!(mac_items.len(), 1);
    assert_eq!(
        mac_items[0].get("name").and_then(JsonValue::as_str),
        Some("safe_div")
    );
    let mac_item_str = mac_items[0].to_json_string();
    let inc_mac_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":6,"method":"callHierarchy/incomingCalls","params":{{"item":{mac_item_str}}}}}"#
    ));
    let inc_mac_json = parse_json(&inc_mac_out[0]).unwrap();
    let inc_mac_calls = inc_mac_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("macro incomingCalls array");
    assert!(
        inc_mac_calls.iter().any(|c| {
            c.get("from")
                .and_then(|f| f.get("name"))
                .and_then(JsonValue::as_str)
                == Some("prod_ml.lakehouse.silver.orders")
        }),
        "expected silver.orders macro caller: {inc_mac_calls:?}"
    );
}

#[test]
fn lsp_document_links_resolve_models_macros_and_seed_files() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let root_uri = path_to_uri(&root);

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let gold_path = root.join("models/gold_orders_mv.sql");
    let gold_uri = path_to_uri(&gold_path);
    let gold_src = fs::read_to_string(&gold_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{root_uri}","capabilities":{{}}}}}}"#
    ));
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("documentLinkProvider"))
            .is_some(),
        "expected documentLinkProvider capability: {init_json:?}"
    );

    for (u, s) in [(&silver_uri, &silver_src), (&gold_uri, &gold_src)] {
        srv.handle_message(&format!(
            r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{u}","languageId":"sql","version":1,"text":{}}}}}}}"#,
            JsonValue::String(s.clone()).to_json_string()
        ));
    }

    // 1. silver_orders.sql links `@safe_div` -> `macros/math.sql`
    let silver_links_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentLink","params":{{"textDocument":{{"uri":"{silver_uri}"}}}}}}"#
    ));
    let silver_links_json = parse_json(&silver_links_out[0]).unwrap();
    let silver_links = silver_links_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("silver links array");
    assert!(
        silver_links.iter().any(|l| {
            l.get("target")
                .and_then(JsonValue::as_str)
                .is_some_and(|t| t.ends_with("macros/math.sql"))
        }),
        "expected macro link to macros/math.sql: {silver_links:?}"
    );

    // 2. gold_orders_mv.sql links `FROM lakehouse.silver.orders` -> `models/silver_orders.sql`
    let gold_links_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/documentLink","params":{{"textDocument":{{"uri":"{gold_uri}"}}}}}}"#
    ));
    let gold_links_json = parse_json(&gold_links_out[0]).unwrap();
    let gold_links = gold_links_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("gold links array");
    assert!(
        gold_links.iter().any(|l| {
            l.get("target")
                .and_then(JsonValue::as_str)
                .is_some_and(|t| t.ends_with("models/silver_orders.sql"))
        }),
        "expected model link to models/silver_orders.sql: {gold_links:?}"
    );

    // 3. Seed model links `path 'seeds/country_codes.csv'` -> CSV file URI
    let seed_tmp =
        std::env::temp_dir().join(format!("karst_lsp_doclink_seed_{}", std::process::id()));
    let _ = fs::remove_dir_all(&seed_tmp);
    fs::create_dir_all(seed_tmp.join("models")).unwrap();
    fs::create_dir_all(seed_tmp.join("seeds")).unwrap();
    fs::write(
        seed_tmp.join("karst.toml"),
        "[project]\nname = \"seed_proj\"\ndefault_env = \"dev\"\n[defaults]\nmetalake = \"prod_ml\"\ncatalog = \"lakehouse\"\n[paths]\nmodels = \"models\"\nmacros = \"macros\"\naudits = \"audits\"\n",
    )
    .unwrap();
    fs::write(
        seed_tmp.join("seeds/country_codes.csv"),
        "code,name\nUS,USA\n",
    )
    .unwrap();
    let seed_model_path = seed_tmp.join("models/countries.sql");
    let seed_src = "MODEL (\n  name lakehouse.raw.country_codes,\n  kind SEED,\n  path 'seeds/country_codes.csv'\n);\n";
    fs::write(&seed_model_path, seed_src).unwrap();

    let seed_canon = fs::canonicalize(&seed_tmp).unwrap();
    let seed_root_uri = path_to_uri(&seed_canon);
    let seed_model_uri = path_to_uri(&fs::canonicalize(&seed_model_path).unwrap());

    let mut srv2 = LspServer::new();
    srv2.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"rootUri":"{seed_root_uri}","capabilities":{{}}}}}}"#
    ));
    srv2.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{seed_model_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(seed_src.to_string()).to_json_string()
    ));
    let seed_links_out = srv2.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/documentLink","params":{{"textDocument":{{"uri":"{seed_model_uri}"}}}}}}"#
    ));
    let seed_links_json = parse_json(&seed_links_out[0]).unwrap();
    let seed_links = seed_links_json
        .get("result")
        .and_then(JsonValue::as_array)
        .expect("seed links array");
    assert!(
        seed_links.iter().any(|l| {
            l.get("target")
                .and_then(JsonValue::as_str)
                .is_some_and(|t| t.ends_with("seeds/country_codes.csv"))
        }),
        "expected seed CSV document link: {seed_links:?}"
    );
    let _ = fs::remove_dir_all(&seed_tmp);
}

#[test]
fn lsp_linked_editing_range_links_macro_params_and_local_ctes() {
    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse"),
    )
    .unwrap();
    let math_path = root.join("macros/math.sql");
    let math_uri = path_to_uri(&math_path);
    let math_src = fs::read_to_string(&math_path).unwrap();

    let silver_path = root.join("models/silver_orders.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let mut srv = LspServer::new();
    let init_out = srv.handle_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#,
    );
    let init_json = parse_json(&init_out[0]).expect("parse initialize");
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("capabilities"))
            .and_then(|c| c.get("linkedEditingRangeProvider"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );

    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{math_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(math_src.clone()).to_json_string()
    ));
    srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{{"textDocument":{{"uri":"{silver_uri}","languageId":"sql","version":1,"text":{}}}}}}}"#,
        JsonValue::String(silver_src.clone()).to_json_string()
    ));

    // 1. Macro parameter `den` in `MACRO safe_div(num, den)` (line 1, on `den`) -> 3 ranges (decl + 2x @den without `@`)
    let math_line1 = math_src.lines().nth(1).unwrap();
    let col_den = math_line1.find("den").unwrap() + 1;
    let mac_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"textDocument/linkedEditingRange","params":{{"textDocument":{{"uri":"{math_uri}"}},"position":{{"line":1,"character":{col_den}}}}}}}"#
    ));
    let mac_json = parse_json(&mac_out[0]).unwrap();
    let mac_res = mac_json
        .get("result")
        .expect("macro linkedEditingRange result");
    let mac_ranges = mac_res
        .get("ranges")
        .and_then(JsonValue::as_array)
        .expect("macro ranges array");
    assert_eq!(
        mac_ranges.len(),
        4,
        "expected 4 ranges for `den`: {mac_ranges:?}"
    );
    assert_eq!(
        mac_res.get("wordPattern").and_then(JsonValue::as_str),
        Some("[A-Za-z_][A-Za-z0-9_]*")
    );

    // 2. Local CTE `deduped` in `silver_orders.sql` (line 20, `WITH deduped AS (`) -> 2 ranges
    let dedup_line = silver_src.lines().nth(20).unwrap();
    let col_dedup = dedup_line.find("deduped").unwrap() + 1;
    let cte_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":3,"method":"textDocument/linkedEditingRange","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":20,"character":{col_dedup}}}}}}}"#
    ));
    let cte_json = parse_json(&cte_out[0]).unwrap();
    let cte_ranges = cte_json
        .get("result")
        .and_then(|r| r.get("ranges"))
        .and_then(JsonValue::as_array)
        .expect("CTE ranges array");
    assert_eq!(
        cte_ranges.len(),
        2,
        "expected 2 ranges for `deduped`: {cte_ranges:?}"
    );

    // 3. Regular SQL keyword (`SELECT` on line 31) -> null
    let kw_out = srv.handle_message(&format!(
        r#"{{"jsonrpc":"2.0","id":4,"method":"textDocument/linkedEditingRange","params":{{"textDocument":{{"uri":"{silver_uri}"}},"position":{{"line":31,"character":2}}}}}}"#
    ));
    let kw_json = parse_json(&kw_out[0]).unwrap();
    assert_eq!(kw_json.get("result"), Some(&JsonValue::Null));
}

#[test]
fn lsp_multitenant_template_var_hover_catalog_hover_goto_def_and_completion() {
    use karst_lsp::analysis::{complete_at, goto_definition, hover_at};

    let root = fs::canonicalize(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant"),
    )
    .unwrap();
    let silver_path = root.join("models/silver_patients.sql");
    let silver_uri = path_to_uri(&silver_path);
    let silver_src = fs::read_to_string(&silver_path).unwrap();

    let gold_path = root.join("models/gold_patient_summary.sql");
    let gold_uri = path_to_uri(&gold_path);
    let gold_src = fs::read_to_string(&gold_path).unwrap();

    let mut open_docs = std::collections::BTreeMap::new();
    open_docs.insert(silver_uri.clone(), silver_src.clone());
    open_docs.insert(gold_uri.clone(), gold_src.clone());

    // 1. Hover on `${TENANT_SLUG}` and `${TENANT_BUCKETS}` in `silver_patients.sql`
    let slug_line_idx = silver_src
        .lines()
        .position(|l| l.contains("${TENANT_SLUG}"))
        .unwrap() as u32;
    let slug_line = silver_src.lines().nth(slug_line_idx as usize).unwrap();
    let slug_col = (slug_line.find("${TENANT_SLUG}").unwrap() + 3) as u32;
    let slug_hover = hover_at(
        &silver_uri,
        &silver_src,
        slug_line_idx,
        slug_col,
        Some(&root),
        &open_docs,
    )
    .expect("hover on TENANT_SLUG");
    let slug_md = slug_hover
        .get("contents")
        .and_then(|c| c.get("value"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(slug_md.contains("TENANT_SLUG"), "got {slug_md}");
    assert!(slug_md.contains("demo"), "got {slug_md}");

    let bkt_line_idx = silver_src
        .lines()
        .position(|l| l.contains("${TENANT_BUCKETS}"))
        .unwrap() as u32;
    let bkt_line = silver_src.lines().nth(bkt_line_idx as usize).unwrap();
    let bkt_col = (bkt_line.find("${TENANT_BUCKETS}").unwrap() + 4) as u32;
    let bkt_hover = hover_at(
        &silver_uri,
        &silver_src,
        bkt_line_idx,
        bkt_col,
        Some(&root),
        &open_docs,
    )
    .expect("hover on TENANT_BUCKETS");
    let bkt_md = bkt_hover
        .get("contents")
        .and_then(|c| c.get("value"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(bkt_md.contains('8'), "got {bkt_md}");
    assert!(bkt_md.contains("prod"), "got {bkt_md}");
    assert!(bkt_md.contains("32"), "got {bkt_md}");

    // 2. Hover on `azra_lake.tenant_${TENANT_SLUG}.patients` in `gold_patient_summary.sql`
    let ice_line_idx = gold_src
        .lines()
        .position(|l| l.contains("azra_lake.tenant_${TENANT_SLUG}.patients"))
        .unwrap() as u32;
    let ice_line = gold_src.lines().nth(ice_line_idx as usize).unwrap();
    let ice_col = (ice_line.find("patients").unwrap() + 1) as u32;
    let ice_hover = hover_at(
        &gold_uri,
        &gold_src,
        ice_line_idx,
        ice_col,
        Some(&root),
        &open_docs,
    )
    .expect("hover on Iceberg catalog table");
    let ice_md = ice_hover
        .get("contents")
        .and_then(|c| c.get("value"))
        .and_then(JsonValue::as_str)
        .unwrap();
    assert!(ice_md.contains("iceberg"), "got {ice_md}");
    assert!(ice_md.contains("patient_id"), "got {ice_md}");

    // 3. Goto definition on `internal.tenant_${TENANT_SLUG}.silver_patients` in `gold_patient_summary.sql`
    let ref_line_idx = gold_src
        .lines()
        .position(|l| l.contains("FROM internal.tenant_${TENANT_SLUG}.silver_patients"))
        .unwrap() as u32;
    let ref_line = gold_src.lines().nth(ref_line_idx as usize).unwrap();
    let ref_col = (ref_line.find("silver_patients").unwrap() + 2) as u32;
    let def_loc = goto_definition(
        &gold_uri,
        &gold_src,
        ref_line_idx,
        ref_col,
        Some(&root),
        &open_docs,
    )
    .expect("goto definition on templated model");
    assert_eq!(
        def_loc.get("uri").and_then(JsonValue::as_str),
        Some(silver_uri.as_str())
    );

    // 4. Completion at `tenant_${` returns `[vars]`
    let comp_src = format!("{gold_src}\n-- FROM tenant_${{");
    let last_line_idx = (comp_src.lines().count() - 1) as u32;
    let last_line_len = comp_src.lines().last().unwrap().len() as u32;
    let comp_items = complete_at(
        &gold_uri,
        &comp_src,
        last_line_idx,
        last_line_len,
        Some(&root),
        &open_docs,
    );
    let labels: Vec<&str> = comp_items
        .iter()
        .filter_map(|it| it.get("label").and_then(JsonValue::as_str))
        .collect();
    assert!(labels.contains(&"${TENANT_SLUG}"), "got {labels:?}");
    assert!(labels.contains(&"${TENANT_BUCKETS}"), "got {labels:?}");
}
