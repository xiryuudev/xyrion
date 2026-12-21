//! Q3: secret redaction for logs and Activity summaries.
//!
//! Two entry points:
//! - [`redact_secrets`] redacts secrets embedded in free-form text (log lines,
//!   tool errors, bash commands, URLs, config snippets).
//! - [`redact_json`] recursively redacts a [`serde_json::Value`] (Activity /
//!   event payloads): values under secret-looking keys become `"***"`, and every
//!   other string still goes through [`redact_secrets`] so secrets embedded in
//!   messages/errors are caught too.
//!
//! No regex crate is used: the scanner works on bytes, but only ever matches
//! ASCII patterns at ASCII byte positions (which are always UTF-8 char
//! boundaries in valid `&str` input); non-ASCII bytes terminate value spans and
//! are copied verbatim, so multi-byte text never panics or gets corrupted.
//!
//! The replacement marker is always [`REDACTED`] (`***`). Structure (key,
//! `=`/`:`, quotes, scheme words such as `Bearer`/`Basic`) is preserved so
//! redacted logs stay readable. Redaction is idempotent.

use serde_json::Value;

/// Replacement marker for redacted secret material.
pub const REDACTED: &str = "***";

/// Already-masked values (e.g. the UI's `••••••` password mask or our own
/// `***`) must be preserved verbatim so redacting an already-redacted Activity
/// detail never rewrites `••••••` to `***` or nests markers.
fn is_masked(value: &str) -> bool {
    let t = value.trim();
    if t.is_empty() {
        return false;
    }
    if t == REDACTED {
        return true;
    }
    if t.chars()
        .all(|c| matches!(c, '*' | '•' | '●' | '·' | '▪' | '■'))
    {
        return true;
    }
    // "Bearer ***" / "Basic ***": scheme + mask already applied.
    if let Some((scheme, rest)) = t.split_once(' ') {
        if !scheme.is_empty()
            && matches!(
                scheme.to_ascii_lowercase().as_str(),
                "bearer" | "basic" | "token"
            )
            && is_masked(rest)
        {
            return true;
        }
    }
    false
}

/// Key/identifier names that indicate the *value* is a secret. Used both for
/// free-form `key=value` / `key: value` matching and for JSON object keys.
///
/// Deliberately conservative to avoid redacting ordinary words and paths:
/// `hotkey=`, `monkey=`, `max_tokens=`, `tokenizer=`, `passwordless=` and
/// `wake_threshold=` are **not** sensitive.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "bearer"
    ) {
        return true;
    }
    // camelCase / concatenated variants: apiKey, openaiApiKey, api_key, api-key.
    if lower.ends_with("apikey") || lower.ends_with("api_key") || lower.ends_with("api-key") {
        return true;
    }
    let segs: Vec<&str> = lower
        .split(|c| c == '_' || c == '-' || c == '.')
        .filter(|s| !s.is_empty())
        .collect();
    for (idx, seg) in segs.iter().enumerate() {
        match *seg {
            "token" | "password" | "passwd" | "passphrase" | "secret" | "credential"
            | "credentials" | "authorization" | "bearer" => return true,
            // Bare `key` is too broad (`key=value` appears in normal config);
            // only compound `<something>_key` names that are secret-ish.
            "key" if idx > 0 => {
                let prev = segs[idx - 1];
                if matches!(
                    prev,
                    "api"
                        | "secret"
                        | "access"
                        | "private"
                        | "auth"
                        | "signing"
                        | "encryption"
                        | "client"
                        | "session"
                        | "master"
                        | "license"
                        | "webhook"
                        | "ssh"
                ) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Redact secrets from free-form text. See the module docs for the patterns.
pub fn redact_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut i = 0;
    while i < len {
        if let Some((end, replacement)) = match_at(input, i) {
            debug_assert!(end > i && end <= len);
            debug_assert!(input.is_char_boundary(end));
            out.push_str(&replacement);
            i = end;
            continue;
        }
        // Copy one whole UTF-8 scalar; never split a multi-byte character.
        let ch = input[i..].chars().next().unwrap_or('\u{fffd}');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Recursively redact a JSON value: strings under sensitive keys become `***`
/// (preserving an auth scheme word when present), other strings go through
/// [`redact_secrets`], arrays/objects are walked recursively.
pub fn redact_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let redacted = if is_sensitive_key(k) {
                    redact_value_for_key(k, v)
                } else {
                    redact_json(v)
                };
                out.insert(k.clone(), redacted);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::String(s) => Value::String(redact_secrets(s)),
        other => other.clone(),
    }
}

fn redact_value_for_key(key: &str, value: &Value) -> Value {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || is_masked(trimmed) {
                return value.clone();
            }
            // Authorization / bearer-like keys: keep the scheme word readable.
            let lower = key.to_ascii_lowercase();
            if lower.contains("authorization") || lower.contains("bearer") {
                if let Some(scheme) = scheme_word(trimmed) {
                    return Value::String(format!("{scheme} {REDACTED}"));
                }
            }
            Value::String(REDACTED.to_string())
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_json).collect()),
        Value::Object(_) => redact_json(value),
        other => other.clone(),
    }
}

// ───────────────────────────── scanner internals ─────────────────────────────

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_value_char(b: u8) -> bool {
    // Printable ASCII that can appear inside an unquoted secret (base64, URL
    // query values, JWT, key ids). Anything else (whitespace, separators,
    // quotes, brackets, non-ASCII) ends the value span.
    if !b.is_ascii_graphic() {
        return false;
    }
    !matches!(
        b,
        b',' | b';'
            | b'&'
            | b'|'
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'"'
            | b'\''
            | b'<'
            | b'>'
            | b'`'
            | b'\\'
            | b'?'
            | b'#'
    )
}

fn is_token_tail_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Try to match any redaction pattern at byte offset `i`.
fn match_at(input: &str, i: usize) -> Option<(usize, String)> {
    if let Some(hit) = match_key_value(input, i) {
        return Some(hit);
    }
    match_token_shape(input, i)
}

/// Match `key<sep>value` where `key` is a sensitive identifier. Returns the
/// end byte offset and the full replacement for `input[i..end]`.
fn match_key_value(input: &str, i: usize) -> Option<(usize, String)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    // Word boundary: previous byte must not be alphanumeric or `_` (a `-` is
    // allowed so `-token=...` / `--token` work; `foo-token=...` is matched from
    // `f` anyway).
    if i > 0 {
        let prev = bytes[i - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    let mut p = i;
    let mut pre = String::new();
    // Optional CLI flag prefix `--` (only when followed by an alnum).
    if p + 2 < len
        && bytes[p] == b'-'
        && bytes[p + 1] == b'-'
        && bytes[p + 2].is_ascii_alphanumeric()
    {
        pre.push_str("--");
        p += 2;
    }
    // Optional opening quote directly before the key (JSON: `"api_key": ...`).
    let mut open_quote: Option<u8> = None;
    if p < len && (bytes[p] == b'"' || bytes[p] == b'\'') {
        if p + 1 < len && (bytes[p + 1].is_ascii_alphanumeric() || bytes[p + 1] == b'_') {
            open_quote = Some(bytes[p]);
            pre.push(bytes[p] as char);
            p += 1;
        } else {
            return None;
        }
    }
    let ident_start = p;
    while p < len && is_ident_char(bytes[p]) {
        p += 1;
    }
    if p == ident_start {
        return None;
    }
    let ident = &input[ident_start..p];
    if !is_sensitive_key(ident) {
        return None;
    }
    pre.push_str(ident);
    if let Some(q) = open_quote {
        if p < len && bytes[p] == q {
            pre.push(q as char);
            p += 1;
        } else {
            return None;
        }
    }
    // Whitespace between key and separator (`api_key = value`).
    let ws_start = p;
    while p < len && (bytes[p] == b' ' || bytes[p] == b'\t') {
        p += 1;
    }
    let ws_before = &input[ws_start..p];
    if p >= len {
        return None;
    }
    let sep = if bytes[p] == b'=' {
        pre.push_str(ws_before);
        pre.push('=');
        p += 1;
        SepKind::Eq
    } else if bytes[p] == b':' {
        pre.push_str(ws_before);
        pre.push(':');
        p += 1;
        SepKind::Colon
    } else if !ws_before.is_empty() {
        // Whitespace-separated value: `--token abc123`, `Bearer eyJ...`.
        pre.push_str(ws_before);
        SepKind::Ws
    } else {
        return None;
    };
    // Whitespace after `=` / `:`.
    let ws2_start = p;
    while p < len && (bytes[p] == b' ' || bytes[p] == b'\t') {
        p += 1;
    }
    pre.push_str(&input[ws2_start..p]);
    if p >= len {
        return None;
    }
    let (end, value_repl) = match_value(input, p, &sep, ident)?;
    if end <= p {
        return None;
    }
    pre.push_str(&value_repl);
    Some((end, pre))
}

/// Redact the value region starting at byte offset `p`. `sep` tells whether the
/// value follows `=`/`:` (always redacted) or only whitespace (redacted only
/// when it looks secret-like, to keep prose readable).
fn match_value(input: &str, p: usize, sep: &SepKind, ident: &str) -> Option<(usize, String)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let b = bytes[p];

    // 1. Scheme-prefixed credentials: `Authorization: Bearer <token>`,
    //    `Basic <base64>`, `token: Bearer ...` — keep the scheme word.
    if b.is_ascii_alphabetic() {
        let mut e = p;
        while e < len && bytes[e].is_ascii_alphabetic() {
            e += 1;
        }
        let word = &input[p..e];
        if is_scheme_word(word) {
            let mut k = e;
            while k < len && (bytes[k] == b' ' || bytes[k] == b'\t') {
                k += 1;
            }
            if k > e {
                if let Some((tok_end, tok_quoted, tok)) = read_value_token(input, k) {
                    if !tok.is_empty() {
                        if tok == REDACTED {
                            // Already redacted: consume the whole value unchanged
                            // so a second pass is a no-op (`Bearer ***`).
                            return Some((tok_end, input[p..tok_end].to_string()));
                        }
                        let mut repl = String::new();
                        repl.push_str(&input[p..k]); // scheme + spaces
                        if tok_quoted {
                            let q = bytes[k] as char;
                            repl.push(q);
                            repl.push_str(REDACTED);
                            if tok_end > k + 1 + tok.len() && bytes[tok_end - 1] == bytes[k] {
                                repl.push(q);
                            }
                        } else {
                            repl.push_str(REDACTED);
                        }
                        return Some((tok_end, repl));
                    }
                }
            }
        }
    }

    // 2. Quoted value (`"..."` or `'...'`).
    if b == b'"' || b == b'\'' {
        let q = b;
        let mut j = p + 1;
        let mut closed = false;
        while j < len {
            let c = bytes[j];
            if c == b'\\' {
                // Skip the escape and one whole UTF-8 scalar.
                if j + 1 < len {
                    let next = input[j + 1..].chars().next().unwrap_or('\u{fffd}');
                    j += 1 + next.len_utf8();
                } else {
                    j += 1;
                }
                continue;
            }
            if c == q {
                closed = true;
                break;
            }
            if c == b'\n' || c == b'\r' {
                break;
            }
            let ch = input[j..].chars().next().unwrap_or('\u{fffd}');
            j += ch.len_utf8();
        }
        if closed {
            let inner = &input[p + 1..j];
            if inner.trim().is_empty() || is_masked(inner.trim()) {
                return None;
            }
            let mut repl = String::new();
            repl.push(q as char);
            repl.push_str(REDACTED);
            repl.push(q as char);
            return Some((j + 1, repl));
        }
        // Unterminated quote: redact to end of line so a broken log line
        // doesn't leak the rest of the secret.
        let mut line_end = p + 1;
        while line_end < len && bytes[line_end] != b'\n' && bytes[line_end] != b'\r' {
            line_end += 1;
        }
        let inner = &input[p + 1..line_end];
        if inner.trim().is_empty() || is_masked(inner.trim()) {
            return None;
        }
        let mut repl = String::new();
        repl.push(q as char);
        repl.push_str(REDACTED);
        return Some((line_end, repl));
    }

    // 3. Unquoted value.
    let (end, quoted, token) = read_value_token(input, p)?;
    debug_assert!(!quoted);
    if token.is_empty() || is_masked(token) {
        return None;
    }
    match sep {
        SepKind::Eq | SepKind::Colon => {
            if matches!(token, "null" | "true" | "false" | "none" | "None" | "nil") {
                return None;
            }
        }
        SepKind::Ws => {
            // Whitespace-separated values are only treated as secrets when they
            // look like one; ordinary prose ("token expired", "password
            // policy", "Bearer authentication") must stay readable.
            if !is_secret_like(token) {
                return None;
            }
        }
    }
    let _ = ident;
    Some((end, REDACTED.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SepKind {
    Eq,
    Colon,
    Ws,
}

fn is_scheme_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "token" | "digest" | "negotiate"
    )
}

fn scheme_word(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut e = 0;
    while e < bytes.len() && bytes[e].is_ascii_alphabetic() {
        e += 1;
    }
    if e == 0 {
        return None;
    }
    let word = &value[..e];
    if !is_scheme_word(word) {
        return None;
    }
    let mut k = e;
    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
        k += 1;
    }
    if k == e || k >= bytes.len() {
        return None;
    }
    Some(word.to_string())
}

/// Read a value token starting at `p`. Returns `(end, quoted, token_text)`.
/// For quoted tokens, `end` is past the closing quote when present.
fn read_value_token(input: &str, p: usize) -> Option<(usize, bool, &str)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if p >= len {
        return None;
    }
    let b = bytes[p];
    if b == b'"' || b == b'\'' {
        let q = b;
        let mut j = p + 1;
        let mut closed = false;
        while j < len {
            let c = bytes[j];
            if c == b'\\' {
                if j + 1 < len {
                    let next = input[j + 1..].chars().next().unwrap_or('\u{fffd}');
                    j += 1 + next.len_utf8();
                } else {
                    j += 1;
                }
                continue;
            }
            if c == q {
                closed = true;
                break;
            }
            if c == b'\n' || c == b'\r' {
                break;
            }
            let ch = input[j..].chars().next().unwrap_or('\u{fffd}');
            j += ch.len_utf8();
        }
        let token = &input[p + 1..j];
        let end = if closed { j + 1 } else { j };
        return Some((end, true, token));
    }
    let mut j = p;
    while j < len && is_value_char(bytes[j]) {
        j += 1;
    }
    Some((j, false, &input[p..j]))
}

/// Heuristic for an unquoted whitespace-separated value: is it secret-like?
/// - Known token shapes (`sk-`, `ghp_`, `xoxb-`, `AKIA`, `ok_live_`, ...);
/// - >= 8 chars containing a digit or a symbol typical of tokens (`_ - . / + =`);
/// - or >= 24 alphanumeric chars (long opaque token).
fn is_secret_like(token: &str) -> bool {
    if token.is_empty() || token == REDACTED {
        return false;
    }
    if matches_token_shape(token) {
        return true;
    }
    if token.len() >= 24 {
        return true;
    }
    if token.len() >= 8
        && token
            .bytes()
            .any(|b| b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'+' | b'='))
    {
        return true;
    }
    false
}

fn match_token_shape(input: &str, i: usize) -> Option<(usize, String)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if i > 0 {
        let prev = bytes[i - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    let rest = &input[i..];
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-", 8),
        ("ghp_", 8),
        ("gho_", 8),
        ("ghu_", 8),
        ("ghs_", 8),
        ("ghr_", 8),
        ("github_pat_", 10),
        ("xoxb-", 8),
        ("xoxp-", 8),
        ("xoxa-", 8),
        ("xoxr-", 8),
        ("xoxs-", 8),
        ("ok_live_", 8),
        ("ok_test_", 8),
    ];
    for (prefix, min_tail) in PREFIXES {
        if rest.starts_with(prefix) {
            let start = i + prefix.len();
            let mut j = start;
            while j < len && is_token_tail_char(bytes[j]) {
                j += 1;
            }
            if j - start >= *min_tail {
                return Some((j, REDACTED.to_string()));
            }
        }
    }
    // AWS access key id: AKIA + exactly 16 uppercase alphanumerics.
    if rest.starts_with("AKIA") {
        let start = i + 4;
        let mut j = start;
        while j < len && (bytes[j].is_ascii_uppercase() || bytes[j].is_ascii_digit()) {
            j += 1;
        }
        if j - start == 16 {
            return Some((j, REDACTED.to_string()));
        }
    }
    None
}

fn matches_token_shape(token: &str) -> bool {
    match_token_shape(token, 0).is_some()
}

// ───────────────────────────────── tests ─────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bearer_authorization_header_is_redacted() {
        let input = r#"curl -H "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123" https://api.example.com/v1/chat"#;
        let out = redact_secrets(input);
        assert_eq!(
            out,
            r#"curl -H "Authorization: Bearer ***" https://api.example.com/v1/chat"#
        );
        assert!(!out.contains("eyJhbGci"));
    }

    #[test]
    fn bare_bearer_token_is_redacted() {
        assert_eq!(
            redact_secrets("Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig"),
            "Bearer ***"
        );
        assert_eq!(redact_secrets("bearer abc12345"), "bearer ***");
        // Prose with the word "Bearer" is not mangled.
        assert_eq!(
            redact_secrets("Bearer authentication is described in the docs."),
            "Bearer authentication is described in the docs."
        );
    }

    #[test]
    fn basic_auth_scheme_keeps_scheme_word() {
        assert_eq!(
            redact_secrets("Authorization: Basic dXNlcjpwYXNzd29yZA=="),
            "Authorization: Basic ***"
        );
    }

    #[test]
    fn env_and_key_value_assignments_are_redacted() {
        assert_eq!(
            redact_secrets("export OPENAI_API_KEY=sk-1234567890abcdef"),
            "export OPENAI_API_KEY=***"
        );
        assert_eq!(
            redact_secrets("DEEPSEEK_API_KEY=sk-1234567890abcdef"),
            "DEEPSEEK_API_KEY=***"
        );
        assert_eq!(redact_secrets("token=abc"), "token=***");
        assert_eq!(redact_secrets("password: hunter2"), "password: ***");
        assert_eq!(redact_secrets("secret = \"s3cr3t\""), "secret = \"***\"");
        assert_eq!(redact_secrets("password=\"hunter2\""), "password=\"***\"");
        assert_eq!(
            redact_secrets("api_key = sk-proj-abc123456789"),
            "api_key = ***"
        );
        assert_eq!(redact_secrets("X-Api-Key: abc123"), "X-Api-Key: ***");
        assert_eq!(redact_secrets("access_token=deadbeef"), "access_token=***");
        assert_eq!(
            redact_secrets("refresh_token: r3fr3sh"),
            "refresh_token: ***"
        );
        assert_eq!(redact_secrets("client_secret=shhh"), "client_secret=***");
        assert_eq!(redact_secrets("--token abc12345"), "--token ***");
        assert_eq!(redact_secrets("--api-key=abc12345"), "--api-key=***");
        assert_eq!(redact_secrets("app_password=abc"), "app_password=***");
        // Missing / empty values and JSON literals stay untouched.
        assert_eq!(redact_secrets("api_key="), "api_key=");
        assert_eq!(redact_secrets("token: \"\""), "token: \"\"");
        assert_eq!(redact_secrets("\"token\": null"), "\"token\": null");
        assert_eq!(redact_secrets("password: true"), "password: true");
    }

    #[test]
    fn url_query_secrets_are_redacted() {
        assert_eq!(
            redact_secrets("https://api.example.com/v1?api_key=abc123&model=x"),
            "https://api.example.com/v1?api_key=***&model=x"
        );
        assert_eq!(
            redact_secrets("GET /v1/chat?access_token=tok123456&stream=1 HTTP/1.1"),
            "GET /v1/chat?access_token=***&stream=1 HTTP/1.1"
        );
    }

    #[test]
    fn json_like_line_is_redacted_without_breaking_structure() {
        let input =
            r#"{"api_key": "sk-proj-abc123456789", "model": "deepseek-chat", "max_tokens": 4096}"#;
        let out = redact_secrets(input);
        assert_eq!(
            out,
            r#"{"api_key": "***", "model": "deepseek-chat", "max_tokens": 4096}"#
        );
    }

    #[test]
    fn common_token_shapes_are_redacted() {
        for token in [
            "sk-1234567890abcdef",
            "ghp_abcdefgh12345678",
            "gho_abcdefgh12345678",
            "xoxb-1234567890-abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "ok_live_abcdef123456",
            "github_pat_abcdefgh12345678",
        ] {
            let input = format!("key material: {token} (do not share)");
            let out = redact_secrets(&input);
            assert_eq!(out, "key material: *** (do not share)", "token {token}");
            assert!(!out.contains(token));
        }
    }

    #[test]
    fn long_token_adjacent_to_keyword_is_redacted() {
        let long = "abcdefghijklmnopqrstuvwx"; // 24 chars, no digits
        assert_eq!(redact_secrets(&format!("token {long}")), "token ***");
        assert_eq!(redact_secrets(&format!("password {long}")), "password ***");
        // ...but a long opaque token with no key context is left alone.
        assert_eq!(
            redact_secrets(&format!("hash {long}")),
            format!("hash {long}")
        );
    }

    #[test]
    fn ordinary_paths_and_text_are_unchanged() {
        let samples = [
            "ls -la /home/xiryuu/.config/xyrion/skills",
            "Save the file to /home/user/secret/notes.txt and /tmp/xyrion-v010-shots",
            "The token expired at midnight; please retry.",
            "max_tokens=4096, context_window=32768, window_mode=compact",
            "wake_threshold=0.8, fan_raw_max_aug=0.501, noise_gate=true",
            "hotkey=Ctrl+Space; key=value; monkey=banana; passwordless=true",
            "Backup target: /mnt/xiryuudrive/xyrion-backup/20261221-214500",
            "https://example.com/path/to/file?x=1&y=2",
            "token budget: 4096 for the next request",
            "Bearer tokens are documented in the README.",
            "The password policy requires 12 characters.",
            "error: failed to read config.toml: permission denied",
        ];
        for sample in samples {
            assert_eq!(redact_secrets(sample), sample, "sample changed: {sample}");
        }
    }

    #[test]
    fn unicode_and_non_utf_boundaries_are_safe() {
        let input = "Kunci api_key=sk-1234567890abcdef 🔐 — selesai ✅";
        let out = redact_secrets(input);
        assert_eq!(out, "Kunci api_key=*** 🔐 — selesai ✅");
        // Emoji directly after an unquoted value terminates the value span.
        assert_eq!(redact_secrets("api_key=abc🔐"), "api_key=***🔐");
        assert_eq!(
            redact_secrets("日本語 password=hunter2 中文"),
            "日本語 password=*** 中文"
        );
        assert_eq!(
            redact_secrets("é Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.x é"),
            "é Bearer *** é"
        );
        // Multi-byte text with no secrets is byte-for-byte unchanged.
        let plain = "akar rumput 🌿 dan awan ☁️ — tidak ada rahasia";
        assert_eq!(redact_secrets(plain), plain);
    }

    #[test]
    fn redaction_is_idempotent() {
        let input = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig; DEEPSEEK_API_KEY=sk-1234567890abcdef; password=\"hunter2\"; gh p_ ghp_abcdefgh12345678";
        let once = redact_secrets(input);
        let twice = redact_secrets(&once);
        assert_eq!(once, twice);
        assert!(!once.contains("eyJhbGci"));
        assert!(!once.contains("hunter2"));
        assert!(!once.contains("sk-1234567890abcdef"));
    }

    #[test]
    fn redact_json_redacts_sensitive_keys_and_patterns() {
        let value = json!({
            "api_key": "sk-1234567890abcdef",
            "Authorization": "Bearer abc12345",
            "password": "hunter2",
            "secret": "top-secret-value",
            "access_token": "tok123",
            "empty_token": "",
            "token": null,
            "max_tokens": 4096,
            "reasoning_effort": "none",
            "message": "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig' https://api.example.com",
            "nested": {
                "client_secret": "shhh",
                "wake_threshold": 0.8,
                "items": [
                    {"password": "p1"},
                    "DEEPSEEK_API_KEY=sk-1234567890abcdef",
                    "plain text"
                ]
            },
            "ok": true,
            "count": 3,
            "list_plain": ["a", "b"]
        });
        let out = redact_json(&value);
        assert_eq!(out["api_key"], json!("***"));
        assert_eq!(out["Authorization"], json!("Bearer ***"));
        assert_eq!(out["password"], json!("***"));
        assert_eq!(out["secret"], json!("***"));
        assert_eq!(out["access_token"], json!("***"));
        assert_eq!(out["empty_token"], json!(""));
        assert_eq!(out["token"], Value::Null);
        assert_eq!(out["max_tokens"], json!(4096));
        assert_eq!(out["reasoning_effort"], json!("none"));
        let msg = out["message"].as_str().unwrap();
        assert_eq!(
            msg,
            "curl -H 'Authorization: Bearer ***' https://api.example.com"
        );
        assert_eq!(out["nested"]["client_secret"], json!("***"));
        assert_eq!(out["nested"]["wake_threshold"], json!(0.8));
        assert_eq!(out["nested"]["items"][0]["password"], json!("***"));
        assert_eq!(out["nested"]["items"][1], json!("DEEPSEEK_API_KEY=***"));
        assert_eq!(out["nested"]["items"][2], json!("plain text"));
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["count"], json!(3));
        assert_eq!(out["list_plain"], json!(["a", "b"]));
        // Idempotent.
        assert_eq!(redact_json(&out), out);
    }

    #[test]
    fn redact_json_top_level_and_arrays() {
        assert_eq!(redact_json(&json!("Bearer abc12345")), json!("Bearer ***"));
        assert_eq!(
            redact_json(&json!(["plain", "password=hunter2", 7, null])),
            json!(["plain", "password=***", 7, null])
        );
        assert_eq!(redact_json(&json!(42)), json!(42));
        assert_eq!(redact_json(&json!(null)), Value::Null);
    }

    #[test]
    fn sensitive_key_classification() {
        for k in [
            "api_key",
            "api-key",
            "apiKey",
            "openaiApiKey",
            "access_token",
            "refresh_token",
            "token",
            "password",
            "passwd",
            "secret",
            "client_secret",
            "authorization",
            "Authorization",
            "x-api-key",
            "X-Api-Key",
            "OPENAI_API_KEY",
            "secret_access_key",
            "credentials",
            "Bearer",
        ] {
            assert!(is_sensitive_key(k), "{k} should be sensitive");
        }
        for k in [
            "key",
            "hotkey",
            "monkey",
            "max_tokens",
            "tokens",
            "tokenizer",
            "passwordless",
            "author",
            "wake_threshold",
            "reasoning_effort",
            "model",
            "base_url",
            "window_mode",
            "context_window",
        ] {
            assert!(!is_sensitive_key(k), "{k} should NOT be sensitive");
        }
    }
}
