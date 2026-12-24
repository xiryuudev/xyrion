//! Gemini function declarations from Xyrion's neutral [`ToolDef`] list.
//!
//! The Live API rejects the whole session (WebSocket close 1007, "Invalid JSON
//! payload") when a declaration contains a schema construct Gemini does not
//! know. The OpenAI schema used by the HTTP profile is more permissive, so every
//! declaration has to be sanitised:
//!
//! | OpenAPI/JSON-Schema construct | Live API |
//! |---|---|
//! | `"type": ["boolean","string"]` (union) | rejected |
//! | `additionalProperties`, `$ref`, `$defs`, `const` | rejected |
//! | `type: "array"` without `items` | rejected ("items: missing field") |
//! | non-schema keys at the parameter root (`tampilkan.target` was one) | rejected |
//! | `anyOf` / `oneOf`, `nullable`, `format`, `default`, `title` | accepted |
//!
//! [`sanitize_schema`] is the single place that knows these rules; it is
//! validated in tests against every builtin tool definition.

use crate::backend::tools::ToolDef;
use crate::config::LiveConfig;
use serde_json::{json, Map, Value};

/// Keys allowed at the root of a parameter object. Anything else (e.g. a stray
/// `target` next to `properties`) makes the server close the socket.
const ALLOWED_ROOT_KEYS: &[&str] = &[
    "type",
    "properties",
    "required",
    "description",
    "items",
    "enum",
    "format",
    "default",
    "nullable",
    "anyOf",
    "oneOf",
    "title",
];

/// Keys dropped anywhere in the tree because Gemini rejects them.
const DROPPED_KEYS: &[&str] = &[
    "additionalProperties",
    "$ref",
    "$defs",
    "$schema",
    "const",
    "examples",
    "patternProperties",
    "unevaluatedProperties",
    "definitions",
];

/// Tools exposed when `[llm.live] tools = "core"`. Ordered as in `builtin_tool_defs`.
pub const CORE_TOOLS: &[&str] = &[
    "bash",
    "baca_file",
    "tulis_file",
    "edit_file",
    "web_search",
    "web_fetch",
    "layar",
    "overlay",
    "tampilkan",
    "catatan",
    "ingat",
    "buat_job",
    "sistem_info",
    "app_kontrol",
    "clipboard",
    "inbox",
];

/// Build `function_declarations` for the Live setup message.
///
/// `cfg.tools == "core"` restricts the exposure to [`CORE_TOOLS`]; the default
/// `"all"` passes every builtin, skill and MCP tool through. Descriptions are
/// trimmed to `cfg.tool_desc_chars` when non-zero.
pub fn declarations(defs: &[ToolDef], cfg: &LiveConfig) -> Vec<Value> {
    let core_only = cfg.tools.eq_ignore_ascii_case("core");
    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for def in defs {
        if core_only && !CORE_TOOLS.contains(&def.name.as_str()) {
            continue;
        }
        // Defensive: duplicate names would make Gemini reject the setup.
        if seen.contains(&def.name.as_str()) {
            continue;
        }
        // Names must be a valid identifier for the model; skills/MCP already are.
        if def.name.is_empty() || def.name.len() > 64 {
            continue;
        }
        seen.push(def.name.as_str());
        out.push(declaration(def, cfg.tool_desc_chars));
    }
    out
}

/// Convert one tool definition into a Gemini `FunctionDeclaration`.
pub fn declaration(def: &ToolDef, desc_chars: usize) -> Value {
    let mut obj = Map::new();
    obj.insert("name".into(), json!(def.name));
    let description = trim_description(&def.description, desc_chars);
    if !description.is_empty() {
        obj.insert("description".into(), json!(description));
    }
    let params = sanitize_schema(&def.parameters, desc_chars, true);
    // A parameterless tool must omit `parameters` entirely (Gemini accepts an
    // object with no properties, but omitting is smaller and equivalent).
    if let Some(params) = params {
        let has_props = params
            .get("properties")
            .and_then(|p| p.as_object())
            .map(|p| !p.is_empty())
            .unwrap_or(false);
        if has_props {
            obj.insert("parameters".into(), params);
        }
    }
    Value::Object(obj)
}

/// Sanitise a JSON schema for the Live API. Returns `None` when nothing usable
/// remains (caller then omits `parameters`).
///
/// `root` selects the strict root-key allowlist; nested objects may carry
/// `properties`/`items`/`required`/`description` as usual.
pub fn sanitize_schema(schema: &Value, desc_chars: usize, root: bool) -> Option<Value> {
    let Value::Object(map) = schema else {
        return None;
    };
    let mut out = Map::new();
    for (key, value) in map {
        if DROPPED_KEYS.contains(&key.as_str()) {
            continue;
        }
        if root && !ALLOWED_ROOT_KEYS.contains(&key.as_str()) {
            continue;
        }
        match key.as_str() {
            // Unions are invalid; keep the first non-null member's type.
            "type" => {
                if let Some(ty) = normalize_type(value) {
                    out.insert("type".into(), json!(ty));
                }
            }
            "description" => {
                let trimmed = trim_description(value.as_str().unwrap_or_default(), desc_chars);
                if !trimmed.is_empty() {
                    out.insert("description".into(), json!(trimmed));
                }
            }
            "properties" => {
                let Some(props) = value.as_object() else {
                    continue;
                };
                let mut cleaned = Map::new();
                for (name, prop) in props {
                    if let Some(sanitised) = sanitize_schema(prop, desc_chars, false) {
                        cleaned.insert(name.clone(), sanitised);
                    }
                }
                out.insert("properties".into(), Value::Object(cleaned));
            }
            "items" => {
                if let Some(sanitised) = sanitize_schema(value, desc_chars, false) {
                    out.insert("items".into(), sanitised);
                }
            }
            "required" => {
                let Some(list) = value.as_array() else {
                    continue;
                };
                let names: Vec<Value> = list
                    .iter()
                    .filter(|v| v.as_str().is_some())
                    .cloned()
                    .collect();
                if !names.is_empty() {
                    out.insert("required".into(), Value::Array(names));
                }
            }
            "enum" => {
                if let Some(list) = value.as_array() {
                    let kept: Vec<Value> = list
                        .iter()
                        .filter(|v| v.is_string() || v.is_number() || v.is_boolean())
                        .cloned()
                        .collect();
                    if !kept.is_empty() {
                        out.insert("enum".into(), Value::Array(kept));
                    }
                }
            }
            // `anyOf`/`oneOf` are accepted by the API; sanitise the members.
            "anyOf" | "oneOf" => {
                let Some(list) = value.as_array() else {
                    continue;
                };
                let members: Vec<Value> = list
                    .iter()
                    .filter_map(|v| sanitize_schema(v, desc_chars, false))
                    .collect();
                if !members.is_empty() {
                    out.insert(key.clone(), Value::Array(members));
                }
            }
            "format" | "title" => {
                if let Some(s) = value.as_str() {
                    out.insert(key.clone(), json!(s));
                }
            }
            "default" => {
                if value.is_string() || value.is_number() || value.is_boolean() {
                    out.insert(key.clone(), value.clone());
                }
            }
            "nullable" => {
                if let Some(b) = value.as_bool() {
                    out.insert(key.clone(), json!(b));
                }
            }
            // Unknown nested keys are dropped: Gemini rejects what it does not
            // recognise and one bad key kills the whole session.
            _ => {}
        }
    }
    // `required` may only name properties that still exist: a name whose
    // property was dropped (unsupported construct) makes the API reject it.
    if let (Some(Value::Array(required)), Some(Value::Object(props))) =
        (out.get("required").cloned(), out.get("properties"))
    {
        let filtered: Vec<Value> = required
            .into_iter()
            .filter(|name| {
                name.as_str()
                    .map(|n| props.contains_key(n))
                    .unwrap_or(false)
            })
            .collect();
        if filtered.is_empty() {
            out.remove("required");
        } else {
            out.insert("required".into(), Value::Array(filtered));
        }
    }
    // `type: "array"` without `items` is rejected; give it a safe item type.
    if out.get("type").and_then(|t| t.as_str()) == Some("array") && !out.contains_key("items") {
        out.insert("items".into(), json!({"type": "string"}));
    }
    // A property object with no type is ambiguous; default to string.
    if !root
        && !out.contains_key("type")
        && !out.contains_key("anyOf")
        && !out.contains_key("oneOf")
    {
        out.insert("type".into(), json!("string"));
    }
    if out.is_empty() {
        return None;
    }
    Some(Value::Object(out))
}

/// Map a schema `type` (possibly a union array) onto a single Gemini type.
fn normalize_type(value: &Value) -> Option<String> {
    let lower = |s: &str| {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "string" | "number" | "integer" | "boolean" | "object" | "array" | "null" => Some(s),
            _ => None,
        }
    };
    match value {
        Value::String(s) => lower(s),
        Value::Array(list) => {
            // Prefer the first non-null member; a union of boolean+string
            // becomes boolean (the tool's primary meaning).
            for item in list {
                if let Some(s) = item.as_str() {
                    if s.eq_ignore_ascii_case("null") {
                        continue;
                    }
                    if let Some(ty) = lower(s) {
                        return Some(ty);
                    }
                }
            }
            Some("string".into())
        }
        _ => None,
    }
}

/// Trim a description to `limit` chars at a word boundary. `limit == 0` keeps
/// the text untouched (minus newlines, which only waste tokens).
pub fn trim_description(text: &str, limit: usize) -> String {
    let flattened = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if limit == 0 || flattened.chars().count() <= limit {
        return flattened;
    }
    let mut cut: String = flattened.chars().take(limit).collect();
    // Prefer cutting at the last sentence/clause boundary near the limit.
    for sep in [". ", "; ", ", ", " "] {
        if let Some(idx) = cut.rfind(sep) {
            if idx > limit / 2 {
                cut.truncate(idx + sep.trim_end().len());
                return format!("{}…", cut.trim_end_matches(sep).trim_end());
            }
        }
    }
    format!("{}…", cut.trim_end())
}

/// Stable fingerprint of the exposed toolset (names + descriptions + schemas).
///
/// Live sessions fix their tools at setup time, so the engine reconnects only
/// when this changes (a new skill, an MCP server coming up, ...).
pub fn fingerprint(decls: &[Value]) -> u64 {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for decl in decls {
        hasher.update(decl.to_string().as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::tools::builtin_tool_defs;

    fn all_defs() -> Vec<ToolDef> {
        builtin_tool_defs()
    }

    #[test]
    fn every_builtin_tool_produces_a_sanitised_declaration() {
        let cfg = LiveConfig::default();
        let decls = declarations(&all_defs(), &cfg);
        assert_eq!(decls.len(), all_defs().len());
        for decl in &decls {
            let obj = decl.as_object().expect("declaration is an object");
            let name = obj.get("name").and_then(|n| n.as_str()).unwrap_or_default();
            assert!(!name.is_empty(), "tool name missing");
            if let Some(params) = obj.get("parameters") {
                assert_root_keys_sane(params, name);
            }
        }
    }

    /// Root keys are limited to the allowlist; no dropped key may survive.
    fn assert_root_keys_sane(params: &Value, name: &str) {
        let obj = params.as_object().expect("parameters object");
        for key in obj.keys() {
            assert!(
                ALLOWED_ROOT_KEYS.contains(&key.as_str()),
                "tool {name}: illegal root key '{key}'"
            );
            assert!(
                !DROPPED_KEYS.contains(&key.as_str()),
                "tool {name}: dropped key '{key}' survived"
            );
        }
        assert_no_dropped_keys(params, name);
    }

    fn assert_no_dropped_keys(value: &Value, name: &str) {
        match value {
            Value::Object(map) => {
                for (key, nested) in map {
                    assert!(
                        !DROPPED_KEYS.contains(&key.as_str()),
                        "tool {name}: dropped key '{key}' survived nested"
                    );
                    assert_no_dropped_keys(nested, name);
                }
            }
            Value::Array(list) => {
                for item in list {
                    assert_no_dropped_keys(item, name);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn tampilkan_target_is_now_a_property() {
        // Regression: `target` used to sit next to `properties`, which made the
        // Live API close the socket and was silently ignored by OpenAI.
        let defs = all_defs();
        let def = defs.iter().find(|d| d.name == "tampilkan").unwrap();
        let props = def.parameters["properties"].as_object().unwrap();
        assert!(props.contains_key("target"), "target must be a property");
        assert!(
            def.parameters.get("target").is_none(),
            "target must not be a root key"
        );
        let decl = declaration(def, 0);
        let params = decl.get("parameters").unwrap();
        assert!(params["properties"].get("target").is_some());
    }

    #[test]
    fn union_types_collapse_to_first_non_null() {
        let schema = json!({
            "type": "object",
            "properties": {
                "notify": {"type": ["boolean", "string"], "description": "x"},
                "id": {"type": ["integer", "string"]},
                "nothing": {"type": ["null"]}
            }
        });
        let out = sanitize_schema(&schema, 0, true).unwrap();
        assert_eq!(out["properties"]["notify"]["type"], "boolean");
        assert_eq!(out["properties"]["id"]["type"], "integer");
        assert_eq!(out["properties"]["nothing"]["type"], "string");
    }

    #[test]
    fn unsupported_constructs_are_dropped() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "x": {"$ref": "#/$defs/X", "type": "string"},
                "y": {"const": "a"},
                "z": {"type": "string", "examples": ["a"]}
            }
        });
        let out = sanitize_schema(&schema, 0, true).unwrap();
        assert!(out.get("additionalProperties").is_none());
        assert!(out["properties"]["x"].get("$ref").is_none());
        assert_eq!(out["properties"]["x"]["type"], "string");
        assert!(out["properties"]["y"].get("const").is_none());
        assert!(out["properties"]["z"].get("examples").is_none());
    }

    #[test]
    fn arrays_always_get_items() {
        let schema = json!({
            "type": "object",
            "properties": {
                "steps": {"type": "array", "items": {"type": "object", "properties": {"a": {"type": "string"}}}},
                "else": {"type": "array"},
                "nested": {"type": "array", "items": {"type": "array"}}
            }
        });
        let out = sanitize_schema(&schema, 0, true).unwrap();
        assert!(out["properties"]["steps"].get("items").is_some());
        assert_eq!(out["properties"]["else"]["items"]["type"], "string");
        assert_eq!(
            out["properties"]["nested"]["items"]["items"]["type"],
            "string"
        );
    }

    #[test]
    fn required_list_keeps_existing_properties_only() {
        let schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a", "b"]
        });
        let out = sanitize_schema(&schema, 0, true).unwrap();
        let required = out["required"].as_array().unwrap();
        assert_eq!(required.len(), 1);
        assert_eq!(required[0], "a");
    }

    #[test]
    fn any_of_is_preserved_and_sanitised() {
        let schema = json!({
            "type": "object",
            "properties": {
                "x": {"anyOf": [{"type": "string", "const": "a"}, {"type": "integer"}]}
            }
        });
        let out = sanitize_schema(&schema, 0, true).unwrap();
        let members = out["properties"]["x"]["anyOf"].as_array().unwrap();
        assert_eq!(members.len(), 2);
        assert!(members[0].get("const").is_none());
        assert_eq!(members[0]["type"], "string");
    }

    #[test]
    fn descriptions_are_trimmed_at_word_boundaries() {
        let long = "Kata ".repeat(200);
        let trimmed = trim_description(&long, 150);
        assert!(trimmed.chars().count() <= 152);
        assert!(trimmed.ends_with('…'));
        // No trimming when the limit is zero.
        let full = trim_description("pendek", 0);
        assert_eq!(full, "pendek");
    }

    #[test]
    fn core_selection_exposes_only_core_tools() {
        let cfg = LiveConfig {
            tools: "core".into(),
            ..LiveConfig::default()
        };
        let decls = declarations(&all_defs(), &cfg);
        assert!(!decls.is_empty());
        for decl in &decls {
            let name = decl["name"].as_str().unwrap();
            assert!(
                CORE_TOOLS.contains(&name),
                "core set leaked non-core tool {name}"
            );
        }
        assert!(decls.len() <= CORE_TOOLS.len());
    }

    #[test]
    fn declarations_are_smaller_with_trimming() {
        let all = LiveConfig {
            tool_desc_chars: 0,
            ..LiveConfig::default()
        };
        let trimmed = LiveConfig {
            tool_desc_chars: 150,
            ..LiveConfig::default()
        };
        let full_bytes = serde_json::to_string(&declarations(&all_defs(), &all))
            .unwrap()
            .len();
        let trimmed_bytes = serde_json::to_string(&declarations(&all_defs(), &trimmed))
            .unwrap()
            .len();
        assert!(
            trimmed_bytes < full_bytes,
            "trimming should shrink the schema ({trimmed_bytes} vs {full_bytes})"
        );
    }

    #[test]
    fn fingerprint_changes_when_toolset_changes() {
        let cfg = LiveConfig::default();
        let base = declarations(&all_defs(), &cfg);
        let same = declarations(&all_defs(), &cfg);
        assert_eq!(fingerprint(&base), fingerprint(&same));
        let core = declarations(
            &all_defs(),
            &LiveConfig {
                tools: "core".into(),
                ..LiveConfig::default()
            },
        );
        assert_ne!(fingerprint(&base), fingerprint(&core));
    }

    #[test]
    fn duplicate_and_invalid_names_are_skipped() {
        let defs = vec![
            ToolDef::new("dup", "a", json!({"type": "object", "properties": {}})),
            ToolDef::new("dup", "b", json!({"type": "object", "properties": {}})),
            ToolDef::new("", "empty", json!({"type": "object", "properties": {}})),
        ];
        let decls = declarations(&defs, &LiveConfig::default());
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0]["name"], "dup");
    }
}
