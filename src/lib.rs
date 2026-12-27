//! JSON parser plugin - full-parse mode.
//!
//! Handles `.json`, `.jsonc`, `.json5` files.
//! Parses source with tree-sitter-json directly.
//!
//! Array-item identity heuristic: when an array element is an object that
//! contains a pair with key "id", "name", or "key", that value is used as the
//! node label instead of the positional index.  This produces stable diffs for
//! configuration arrays whose items are commonly reordered or inserted.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct JsonParser;

const TRIVIA: &[&str] = &["comment"];

const SEMANTIC_TYPES: &[&str] = &[
    "document", "object", "pair", "array", "string", "number", "true", "false", "null",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

/// Strip surrounding quotes from a string literal text.
fn unquote(s: &str) -> &str {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Try to extract the text of the value in a `pair` node whose key matches
/// one of the given names.  Returns `None` if the pair key doesn't match.
fn pair_value_if_key(node: &CstNode, keys: &[&str]) -> Option<String> {
    // tree-sitter-json: pair → string (key), ":", value
    let mut children = node.children.iter();
    let key_node = children.next()?;
    let raw_key = key_node.text_or_empty();
    let key = unquote(raw_key);
    if !keys.contains(&key) {
        return None;
    }
    // Skip colon (unnamed) — value is the next named child
    let value_node = children.next()?;
    let raw = value_node.text_or_empty();
    Some(unquote(raw).to_string())
}

/// Scan the direct `pair` children of an `object` node and return the value
/// of the first pair whose key is "id", "name", or "key".
fn identity_label_from_object(object_node: &CstNode) -> Option<String> {
    const ID_KEYS: &[&str] = &["id", "name", "key"];
    for child in &object_node.children {
        if child.node_type == "pair" {
            if let Some(v) = pair_value_if_key(child, ID_KEYS) {
                return Some(v);
            }
        }
    }
    None
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return unquote(node.text_or_empty()).to_string();
    }
    match node.node_type.as_str() {
        "pair" => {
            // Key is the first child (a string node)
            if let Some(key_node) = node.children.first() {
                let raw = key_node.text_or_empty();
                return unquote(raw).to_string();
            }
        }
        "object" => {
            // If the object has an identity key, surface it as the label
            if let Some(label) = identity_label_from_object(node) {
                return label;
            }
        }
        _ => {}
    }
    node.node_type.clone()
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    array_index: Option<usize>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    if TRIVIA.contains(&node.node_type.as_str()) {
        return None;
    }

    if !is_semantic(&node.node_type) {
        return None;
    }

    let children: Vec<SemanticNode> = node
        .children
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            // Track array-item index for objects directly inside arrays
            let idx = if node.node_type == "array" {
                Some(i)
            } else {
                None
            };
            convert(c, &format!("{}.{}", id_prefix, i), idx, memo)
        })
        .collect();

    let hash = structural_hash_with_memo(node, memo);

    // Compute label — for objects that are direct array items, apply the
    // identity heuristic; fall back to positional index.
    let label = if node.node_type == "object" {
        if let Some(identity) = identity_label_from_object(node) {
            identity
        } else if let Some(idx) = array_index {
            format!("[{}]", idx)
        } else {
            label_for(node)
        }
    } else {
        label_for(node)
    };

    let builder = SemanticNodeBuilder::new(
        id_prefix,
        &node.node_type,
        label,
        node.start_line,
        node.start_col,
        node.end_line,
        node.end_col,
        hash,
    )
    .children(children);

    Some(builder.build())
}

fn node_to_cst(node: tree_sitter::Node<'_>, source: &[u8]) -> CstNode {
    // A MISSING node is a token tree-sitter invented to finish the parse, never source
    // content: it must not become a value (`[1, 2,]` would otherwise gain an empty number).
    let children: Vec<CstNode> = (0..node.named_child_count())
        .filter_map(|i| node.named_child(i))
        .filter(|child| !child.is_missing())
        .map(|child| node_to_cst(child, source))
        .collect();

    let text = if children.is_empty() {
        Some(node.utf8_text(source).unwrap_or("").to_owned())
    } else {
        None
    };

    CstNode {
        node_type: node.kind().to_string(),
        named: node.is_named(),
        text,
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
        children,
    }
}

/// Where tree-sitter's recovery lost part of the input, as (label, start_line, start_col,
/// end_line, end_col): a token it had to insert (`{"a": 1` ends with a MISSING `}`), or an
/// ERROR node holding anything but stray commas (`[1 true]` skips the `1`). A stray comma
/// loses nothing, so JSONC trailing commas (`[1, 2,]`) keep their semantic tree.
type SyntaxError = (String, u32, u32, u32, u32);

fn first_content_loss(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<SyntaxError> {
    let at = |label: String| {
        let (start, end) = (node.start_position(), node.end_position());
        Some((
            label,
            start.row as u32,
            start.column as u32,
            end.row as u32,
            end.column as u32,
        ))
    };
    if node.is_missing() && !is_trailing_comma_filler(node) {
        return at(format!("missing {}", node.kind()));
    }
    if node.is_error() && !only_stray_commas(node, source) {
        return at("unparsed JSON".to_string());
    }
    if !node.has_error() {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    children
        .into_iter()
        .find_map(|child| first_content_loss(child, source))
}

/// The value tree-sitter invents after a trailing comma in an array (`[1, 2,]` recovers as
/// `[1, 2, MISSING number]`): a MISSING node between a `,` and the closing `]`. It stands
/// for nothing in the source, so it is neither content nor a loss.
fn is_trailing_comma_filler(node: tree_sitter::Node<'_>) -> bool {
    let kind_of = |n: Option<tree_sitter::Node<'_>>| n.map(|n| n.kind());
    node.is_missing()
        && node.is_named()
        && kind_of(node.prev_sibling()) == Some(",")
        && kind_of(node.next_sibling()) == Some("]")
}

/// An ERROR node whose tokens are all `,` (comments aside).
fn only_stray_commas(node: tree_sitter::Node<'_>, source: &[u8]) -> bool {
    let mut cursor = node.walk();
    let children: Vec<_> = node.children(&mut cursor).collect();
    if children.is_empty() {
        let text = node.utf8_text(source).unwrap_or("");
        return text.trim().chars().all(|c| c == ',');
    }
    children.into_iter().all(|child| {
        TRIVIA.contains(&child.kind())
            || (!child.is_missing() && child.kind() == "," && child.child_count() == 0)
            || (child.is_error() && only_stray_commas(child, source))
    })
}

/// The first comma or `\\u` escape that no JSON dialect allows. The syntax tree has no trace of
/// either, so without this `[1,,2]` -> `[1,2]` would read as formatting. One comma after the last
/// item is fine: JSONC and JSON5 have it.
fn first_invalid_token(source: &str) -> Option<SyntaxError> {
    let bytes = source.as_bytes();
    let (mut row, mut line_start) = (0u32, 0usize);
    let mut depth = 0usize;
    // Whether the last token ended a value, so that a comma can follow.
    let mut after_value = false;
    let mut i = 0;
    while i < bytes.len() {
        let mut end = i + 1;
        match bytes[i] {
            b'\n' => {
                row += 1;
                line_start = end;
            }
            b' ' | b'\t' | b'\r' => {}
            b'"' => {
                while end < bytes.len() && !matches!(bytes[end], b'"' | b'\n') {
                    if bytes[end] != b'\\' {
                        end += 1;
                        continue;
                    }
                    if bytes.get(end + 1) == Some(&b'u') {
                        let digits = bytes[end + 2..]
                            .iter()
                            .take(4)
                            .take_while(|b| b.is_ascii_hexdigit())
                            .count();
                        if digits < 4 {
                            let col = (end - line_start) as u32;
                            let label = "invalid Unicode escape".to_string();
                            return Some((label, row, col, row, col + 2 + digits as u32));
                        }
                    }
                    end += if bytes.get(end + 1) == Some(&b'\n') { 1 } else { 2 };
                }
                end += usize::from(bytes.get(end) == Some(&b'"'));
                after_value = true;
            }
            b'/' if bytes.get(end) == Some(&b'/') => {
                while end < bytes.len() && bytes[end] != b'\n' {
                    end += 1;
                }
            }
            b'/' if bytes.get(end) == Some(&b'*') => {
                end += 1;
                while end < bytes.len() && !bytes[..end].ends_with(b"*/") || end < i + 4 {
                    if bytes.get(end) == Some(&b'\n') {
                        row += 1;
                        line_start = end + 1;
                    }
                    end += 1;
                }
            }
            b',' => {
                if depth == 0 || !after_value {
                    let col = (i - line_start) as u32;
                    return Some(("unexpected comma".to_string(), row, col, row, col + 1));
                }
                after_value = false;
            }
            b'[' | b'{' => {
                depth += 1;
                after_value = false;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                after_value = true;
            }
            b':' => after_value = false,
            _ => after_value = true,
        }
        i = end.min(bytes.len());
    }
    None
}

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "JSON semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

fn parse_source(source: &str) -> Result<(CstNode, Option<SyntaxError>), String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_json::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load JSON grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("JSON syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    let root = tree.root_node();
    Ok((
        node_to_cst(root, source.as_bytes()),
        first_content_loss(root, source.as_bytes()).or_else(|| first_invalid_token(source)),
    ))
}

fn process_impl(source: &str) -> String {
    let (root, syntax_error) = match parse_source(source) {
        Ok(parsed) => parsed,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let mut sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    // Input whose recovery lost content must reach the host as a parse error (its explicit
    // source fallback), never as a clean tree of a different value: report it as an ERROR
    // node, the same convention as the other parser plugins (cmake-parser#6).
    if let Some((label, start_line, start_col, end_line, end_col)) = syntax_error {
        let id = format!("{}.{}", sem.id, sem.children.len());
        sem.children.push(
            SemanticNodeBuilder::new(
                id, "ERROR", label, start_line, start_col, end_line, end_col, "",
            )
            .build(),
        );
    }
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for JsonParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "json".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".json") || lower.ends_with(".jsonc") || lower.ends_with(".json5") {
            return "json".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "{\n  \"name\": \"my-app\",\n  \"version\": \"1.0.0\",\n  \"main\": \"index.js\"\n}\n".to_string(),
            new: "{\n  \"name\": \"my-app\",\n  \"version\": \"2.0.0\",\n  \"main\": \"dist/index.js\",\n  \"scripts\": {\n    \"build\": \"tsc\",\n    \"start\": \"node dist/index.js\"\n  },\n  \"engines\": {\n    \"node\": \">=18\"\n  }\n}\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["json".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(JsonParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        JsonParser::process(source.to_string(), "json".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        JsonParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("data.json", "", "json"),
            ("example.json", "", "json"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "json",
        language_ids: ["json"],
        samples: [
            &JsonParser::example("json".to_string()).old,
            &JsonParser::example("json".to_string()).new,
        ],
        exported_grammar_id: JsonParser::grammar_id,
        exported_language_ids: JsonParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!JsonParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = JsonParser::grammar_id();
        let ids = JsonParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_json() {
        assert_eq!(
            JsonParser::detect_language("config.json".to_string(), "".to_string()),
            "json"
        );
    }

    #[test]
    fn detect_language_jsonc() {
        assert_eq!(
            JsonParser::detect_language("settings.jsonc".to_string(), "".to_string()),
            "json"
        );
    }

    #[test]
    fn detect_language_json5() {
        assert_eq!(
            JsonParser::detect_language("data.json5".to_string(), "".to_string()),
            "json"
        );
    }

    #[test]
    fn detect_language_unknown() {
        let r = JsonParser::detect_language("main.rs".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn unquote_strips_double_quotes() {
        assert_eq!(unquote(r#""hello""#), "hello");
    }

    #[test]
    fn unquote_no_quotes_unchanged() {
        assert_eq!(unquote("hello"), "hello");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    fn number_labels(source: &str) -> (Vec<String>, bool) {
        fn walk(node: &serde_json::Value, labels: &mut Vec<String>, error: &mut bool) {
            match node["node_type"].as_str() {
                Some("number") => labels.push(node["label"].as_str().unwrap_or("").to_string()),
                Some("ERROR") => *error = true,
                _ => {}
            }
            for child in node["children"].as_array().into_iter().flatten() {
                walk(child, labels, error);
            }
        }
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        let (mut labels, mut error) = (Vec::new(), false);
        walk(&tree, &mut labels, &mut error);
        (labels, error)
    }

    #[test]
    fn exponents_with_an_explicit_plus_sign_are_whole_numbers() {
        // json-parser#6: RFC 8259 exponents take an optional `+` or `-`. The grammar took only
        // `-`, so `1e+22` split into ERROR + `22` and `1e+22` -> `2e+22` read as unchanged.
        for (source, label) in [
            ("[1e+22]", "1e+22"),
            ("[2E+2]", "2E+2"),
            ("[-1.5e+3]", "-1.5e+3"),
            ("[1e22]", "1e22"),
            ("[1e-2]", "1e-2"),
        ] {
            assert_eq!(
                number_labels(source),
                (vec![label.to_string()], false),
                "{source}"
            );
        }
        let old: serde_json::Value = serde_json::from_str(&process_impl("[1e+22]")).unwrap();
        let new: serde_json::Value = serde_json::from_str(&process_impl("[2e+22]")).unwrap();
        assert_ne!(old["structural_hash"], new["structural_hash"]);
        // Malformed numbers (`1e+`) are reported as parse errors (json-parser#7).
    }

    fn error_location(source: &str) -> Option<(u64, u64)> {
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        tree["children"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|child| {
                (child["node_type"] == "ERROR").then(|| {
                    (
                        child["position"]["start_line"].as_u64().unwrap(),
                        child["position"]["start_col"].as_u64().unwrap(),
                    )
                })
            })
    }

    #[test]
    fn input_that_loses_content_reaches_the_host_as_a_parse_error() {
        // json-parser#7: recovery dropped what it could not parse, so `[1 true]` became
        // `[true]` and an unterminated object an empty document, both with no diagnostic.
        for invalid in [
            "[1 true]",
            "{\"a\": 1,",
            "{\"a\": 1",
            "[1, 2",
            "{\"a\" 1}",
            "{a: 1}",
            "[1e+]",
            "[tru]",
            "{\"a\": }",
            "[\"abc",
            "{\"a\": [1, {\"b\": 2}}",
        ] {
            assert!(
                error_location(invalid).is_some(),
                "{invalid:?} was accepted"
            );
            assert_eq!(process_impl(invalid), process_impl(invalid), "{invalid:?}");
        }
        // The lost `"b" 2` member is reported where recovery started skipping: its comma.
        assert_eq!(error_location("{\"a\": 1,\n  \"b\" 2}"), Some((0, 7)));
    }

    #[test]
    fn a_comma_or_escape_that_no_dialect_allows_is_a_parse_error() {
        for (invalid, at) in [
            ("[1,,2]", (0, 3)),
            ("[1,,]", (0, 3)),
            ("[,1]", (0, 1)),
            ("[,]", (0, 1)),
            ("[\"\"],", (0, 4)),
            ("{\"a\": 1,\n /* é\n */ , \"b\": 2}", (2, 4)),
            ("{\"a\": 1,,,}", (0, 8)),
            ("[\"\\u00A\"]", (0, 2)),
            ("[\"é\\uqqqq\"]", (0, 4)),
        ] {
            assert_eq!(error_location(invalid), Some(at), "{invalid:?}");
        }
        for clean in [
            "[\"a,,b\", \"\\\\u\", \"\\u00e9\"]",
            "[1 // a,,b\n, 2 /* ,, */ , 3 /**/]",
            "[[], {}, \"\", ]",
        ] {
            assert_eq!(error_location(clean), None, "{clean:?} was rejected");
        }
        for partial in ["[\"a\\", "[\"\\u", "/*", "/* é", "/", "\"", "[\"a\n,"] {
            process_impl(partial);
        }
    }

    #[test]
    fn valid_json_and_stray_commas_stay_clean_trees() {
        // A stray comma loses nothing, so JSONC trailing commas keep a semantic diff.
        for clean in [
            "{\"a\": [1, true, null, \"x\"], \"b\": {\"c\": -1.5e+3}}",
            "[]",
            "",
            "// settings\n{\"a\": 1 /* inline */}\n",
            "[1, 2,]",
            "{\"a\": 1,}",
        ] {
            assert_eq!(error_location(clean), None, "{clean:?} was rejected");
        }
        // The value tree-sitter invents after `[1, 2,` is not a third element.
        assert_eq!(
            number_labels("[1, 2,]"),
            (vec!["1".into(), "2".into()], false)
        );
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    fn root_hash(source: &str) -> String {
        let tree: serde_json::Value = serde_json::from_str(&process_impl(source)).unwrap();
        assert!(tree.get("error").is_none(), "{tree}");
        tree["structural_hash"].as_str().unwrap().to_string()
    }

    #[test]
    fn long_string_suffix_changes_root_hash() {
        for length in [4095, 4096, 4097, 4200, 16384] {
            for prefix in ["a".repeat(length), "é🦀".repeat(length)] {
                let old = format!(r#"{{"nested":{{"value":"{prefix}x"}}}}"#);
                let new = format!(r#"{{"nested":{{"value":"{prefix}y"}}}}"#);
                assert_ne!(root_hash(&old), root_hash(&new), "prefix length {length}");
                assert_eq!(process_impl(&old), process_impl(&old));
            }
        }
    }

    #[test]
    fn long_key_suffix_changes_root_hash() {
        let prefix = "键".repeat(4200);
        let old = format!(r#"{{"{prefix}x":1}}"#);
        let new = format!(r#"{{"{prefix}y":1}}"#);
        assert_ne!(root_hash(&old), root_hash(&new));
    }

    #[test]
    fn long_string_leaf_keeps_complete_utf8_source() {
        let payload = format!("{}suffix", "é🦀".repeat(4200));
        let source = format!(r#"{{"value":"{payload}"}}"#);
        let (root, _) = parse_source(&source).unwrap();
        fn find<'a>(node: &'a CstNode, payload: &str) -> Option<&'a CstNode> {
            if node.text.as_deref() == Some(payload) {
                return Some(node);
            }
            node.children.iter().find_map(|child| find(child, payload))
        }
        let leaf = find(&root, &payload).expect("complete string_content leaf");
        assert_eq!(leaf.end_col - leaf.start_col, payload.len() as u32);
        assert_eq!(
            &source[leaf.start_col as usize..leaf.end_col as usize],
            payload
        );
    }

    #[test]
    fn unchanged_long_string_keeps_hash_across_spacing() {
        let payload = "é🦀".repeat(4200);
        let compact = format!(r#"{{"value":"{payload}"}}"#);
        let spaced = format!("{{\n  \"value\": \"{payload}\"\n}}\n");
        assert_eq!(root_hash(&compact), root_hash(&spaced));
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        let balanced = format!("{}{}", "[".repeat(5_000), "]".repeat(5_000));
        let message = error_of(&process_impl(&balanced)).expect("error envelope");
        assert!(message.contains("nests"), "{message}");
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
