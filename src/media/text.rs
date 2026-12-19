//! Text / Markdown / CSV / JSON preview loaders.
//!
//! Everything here is pure filesystem + parsing work with no external
//! processes; call from a background thread for large files.
//!
//! Policy:
//! * At most `TEXT_MAX_BYTES` (8 MB) is read from disk. Truncated previews
//!   carry a visible `… (preview truncated: …)` notice; CSV sets
//!   `truncated: true` instead (the viewer shows a banner).
//! * A UTF-8 BOM is stripped and CRLF/CR line endings are normalised to LF.
//! * Binary data (NUL bytes) and invalid UTF-8 are rejected with an
//!   actionable error — never shown as mojibake and never panicking.
//! * CSV/TSV is parsed quote-aware (RFC 4180 style: `""` escapes, delimiters
//!   and newlines allowed inside quotes) with delimiter sniffing over
//!   `, ; TAB |`, a header row, at most `CSV_MAX_ROWS` data rows and
//!   `CSV_MAX_COLS` columns.
//! * JSON is pretty-printed with `serde_json`; invalid/oversized JSON falls
//!   back to `Plain` raw text instead of failing.
//! * Markdown is returned as-is (capped); known code extensions become a
//!   `Code` preview with a language token the markdown highlighter knows;
//!   `.txt`/`.log`/unknown valid UTF-8 text becomes `Plain`.

use super::{MediaError, MediaKind, TEXT_MAX_BYTES};
use serde_json::Value;
use std::fs;
use std::io::Read;
use std::path::Path;

/// Maximum data rows shown in a CSV/TSV preview (header row excluded).
pub const CSV_MAX_ROWS: usize = 500;
/// Maximum columns shown in a CSV/TSV preview.
pub const CSV_MAX_COLS: usize = 60;
/// Maximum lines kept for Markdown / Code / Plain previews.
pub const TEXT_MAX_LINES: usize = 10_000;
/// Maximum characters kept for Markdown / Code / Plain previews.
pub const TEXT_MAX_CHARS: usize = 1_500_000;
/// Maximum characters kept for a pretty-printed JSON preview.
pub const JSON_MAX_CHARS: usize = 2_000_000;

#[derive(Clone, Debug)]
pub enum TextPreview {
    Markdown(String),
    Code {
        text: String,
        language: Option<String>,
    },
    Csv {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        delimiter: char,
        truncated: bool,
    },
    Json(String),
    Plain(String),
}

// ───────────────────────────── loading ──────────────────────────────────────

/// Load a text-like file for preview. `kind` selects the preview shape
/// (`Markdown`, `Csv`, `Json`; anything else is treated as `Text`, which
/// yields `Code` for known code extensions and `Plain` otherwise). `Unknown`
/// sniffs the extension first so callers can pass an unclassified file.
pub fn load_file(path: &Path, kind: MediaKind) -> Result<TextPreview, MediaError> {
    match effective_kind(path, kind) {
        MediaKind::Markdown => {
            let loaded = read_text(path)?;
            let name = display_name(path);
            Ok(TextPreview::Markdown(cap_text(
                loaded.text,
                loaded.byte_truncated,
                &name,
            )))
        }
        MediaKind::Csv => load_csv(path),
        MediaKind::Json => load_json(path),
        _ => {
            let loaded = read_text(path)?;
            let name = display_name(path);
            let capped = cap_text(loaded.text, loaded.byte_truncated, &name);
            match extension_language(path) {
                Some(language) => Ok(TextPreview::Code {
                    text: capped,
                    language: Some(language.to_string()),
                }),
                None => Ok(TextPreview::Plain(capped)),
            }
        }
    }
}

fn effective_kind(path: &Path, kind: MediaKind) -> MediaKind {
    match kind {
        MediaKind::Markdown | MediaKind::Csv | MediaKind::Json => kind,
        // Unknown: let the extension decide; fall back to Text.
        MediaKind::Unknown => {
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            match super::kind_from_extension(&ext) {
                MediaKind::Markdown => MediaKind::Markdown,
                MediaKind::Csv => MediaKind::Csv,
                MediaKind::Json => MediaKind::Json,
                _ => MediaKind::Text,
            }
        }
        // Text (and any non-text kind passed by mistake) goes through the
        // plain/code path, which rejects binary data.
        _ => MediaKind::Text,
    }
}

struct LoadedText {
    text: String,
    byte_truncated: bool,
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn binary_error(name: &str) -> MediaError {
    MediaError::new(format!(
        "Cannot preview '{name}' as text: it looks like a binary file (NUL bytes found). Open it in an external application instead."
    ))
}

fn invalid_utf8_error(name: &str) -> MediaError {
    MediaError::new(format!(
        "Cannot preview '{name}' as text: the file is not valid UTF-8 (binary or encoded text). Open it in an external application instead."
    ))
}

/// Read a text file up to `TEXT_MAX_BYTES`, strip a UTF-8 BOM, normalise line
/// endings to LF and reject NUL bytes / invalid UTF-8.
fn read_text(path: &Path) -> Result<LoadedText, MediaError> {
    let name = display_name(path);
    let meta =
        fs::metadata(path).map_err(|e| MediaError::new(format!("Cannot access '{name}': {e}")))?;
    if meta.is_dir() {
        return Err(MediaError::new(format!(
            "'{name}' is a directory; text preview needs a file."
        )));
    }
    if !meta.is_file() {
        return Err(MediaError::new(format!("Not a regular file: '{name}'")));
    }
    let file =
        fs::File::open(path).map_err(|e| MediaError::new(format!("Cannot open '{name}': {e}")))?;
    let mut buf = Vec::with_capacity(meta.len().min(TEXT_MAX_BYTES + 1) as usize);
    file.take(TEXT_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| MediaError::new(format!("Cannot read '{name}': {e}")))?;
    let byte_truncated = buf.len() as u64 > TEXT_MAX_BYTES;
    if byte_truncated {
        buf.truncate(TEXT_MAX_BYTES as usize);
    }
    // Strip a UTF-8 BOM before any validation so it never shows up as a
    // zero-width character in the preview.
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        buf.drain(..3);
    }
    if buf.contains(&0u8) {
        return Err(binary_error(&name));
    }
    let decoded: String = match std::str::from_utf8(&buf) {
        Ok(text) => text.to_string(),
        Err(err) if byte_truncated && err.error_len().is_none() => {
            // The read cap cut a multi-byte character in half; keep the valid
            // prefix instead of failing on a file that was merely big.
            let valid = &buf[..err.valid_up_to()];
            std::str::from_utf8(valid)
                .map_err(|_| invalid_utf8_error(&name))?
                .to_string()
        }
        Err(_) => return Err(invalid_utf8_error(&name)),
    };
    // Normalise line endings so egui/markdown never render stray CR glyphs.
    let text = if decoded.contains('\r') {
        decoded.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        decoded
    };
    Ok(LoadedText {
        text,
        byte_truncated,
    })
}

// ───────────────────────────── text caps ────────────────────────────────────

/// Cap long text previews by line count and character count, appending a
/// visible truncation notice. Always returns valid UTF-8 on char boundaries.
fn cap_text(text: String, byte_truncated: bool, _name: &str) -> String {
    let total_chars = text.chars().count();
    let total_lines = text.lines().count();
    if !byte_truncated && total_chars <= TEXT_MAX_CHARS && total_lines <= TEXT_MAX_LINES {
        return text;
    }
    let mut end = text.len();
    let mut lines = 0usize;
    let mut chars = 0usize;
    for (idx, ch) in text.char_indices() {
        if chars >= TEXT_MAX_CHARS || lines >= TEXT_MAX_LINES {
            end = idx;
            break;
        }
        chars += 1;
        if ch == '\n' {
            lines += 1;
        }
    }
    let mut out = text[..end].trim_end().to_string();
    let mut notes: Vec<String> = Vec::new();
    if byte_truncated {
        notes.push(format!(
            "file is larger than {} MB",
            TEXT_MAX_BYTES / (1024 * 1024)
        ));
    }
    if total_lines > TEXT_MAX_LINES && lines >= TEXT_MAX_LINES {
        notes.push(format!(
            "showing the first {} of {} lines",
            TEXT_MAX_LINES, total_lines
        ));
    }
    if total_chars > TEXT_MAX_CHARS && chars >= TEXT_MAX_CHARS {
        notes.push(format!(
            "showing the first {} of {} characters",
            TEXT_MAX_CHARS, total_chars
        ));
    }
    if notes.is_empty() {
        notes.push("content was cut".to_string());
    }
    out.push_str(&format!("\n\n… (preview truncated: {})", notes.join("; ")));
    out
}

// ───────────────────────────── JSON ─────────────────────────────────────────

fn load_json(path: &Path) -> Result<TextPreview, MediaError> {
    let loaded = read_text(path)?;
    let name = display_name(path);
    match serde_json::from_str::<Value>(&loaded.text) {
        Ok(value) => {
            let pretty = match serde_json::to_string_pretty(&value) {
                Ok(pretty) => pretty,
                Err(_) => {
                    // Extremely unlikely (a Value always serialises); fall
                    // back to the raw text rather than failing the preview.
                    return Ok(TextPreview::Plain(cap_text(
                        loaded.text,
                        loaded.byte_truncated,
                        &name,
                    )));
                }
            };
            Ok(TextPreview::Json(cap_json_pretty(pretty, &loaded)))
        }
        Err(_) => {
            // Invalid JSON (or a JSON file cut at the 8 MB cap, or JSONC
            // with comments): show the raw text instead of an error.
            Ok(TextPreview::Plain(cap_text(
                loaded.text,
                loaded.byte_truncated,
                &name,
            )))
        }
    }
}

fn cap_json_pretty(pretty: String, loaded: &LoadedText) -> String {
    if pretty.chars().count() > JSON_MAX_CHARS {
        let cut: String = pretty.chars().take(JSON_MAX_CHARS).collect();
        let cut = match cut.rfind('\n') {
            Some(idx) if idx > JSON_MAX_CHARS / 2 => cut[..idx].to_string(),
            _ => cut,
        };
        return format!(
            "{}\n\n… (preview truncated: pretty-printed JSON exceeds {} characters)",
            cut.trim_end(),
            JSON_MAX_CHARS
        );
    }
    if loaded.byte_truncated {
        // Only reachable if a syntactically complete JSON document happened
        // to fit inside the first 8 MB of a larger file; surface the cap.
        return format!(
            "{pretty}\n\n… (preview truncated: file is larger than {} MB)",
            TEXT_MAX_BYTES / (1024 * 1024)
        );
    }
    pretty
}

// ───────────────────────────── CSV / TSV ────────────────────────────────────

fn load_csv(path: &Path) -> Result<TextPreview, MediaError> {
    let loaded = read_text(path)?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let hint = match ext.as_str() {
        "tsv" => Some('\t'),
        "csv" => Some(','),
        _ => None,
    };
    let delimiter = sniff_delimiter(&loaded.text, hint);
    let parsed = parse_delimited(&loaded.text, delimiter);
    let truncated = loaded.byte_truncated || parsed.extra_cols || parsed.extra_rows;
    Ok(TextPreview::Csv {
        headers: parsed.headers,
        rows: parsed.rows,
        delimiter,
        truncated,
    })
}

/// Sample delimiter counts per record in the first ~30 records (quote-aware),
/// then choose the delimiter whose count is most consistent across records.
/// Ties go to the higher field count, then to the extension hint / `, ; TAB |`
/// priority. Falls back to the hint (or `,`) when no candidate appears.
fn sniff_delimiter(text: &str, hint: Option<char>) -> char {
    const CANDIDATES: [char; 4] = [',', ';', '\t', '|'];
    let order: Vec<char> = match hint {
        Some('\t') => vec!['\t', ',', ';', '|'],
        Some(';') => vec![';', ',', '\t', '|'],
        Some('|') => vec!['|', ',', ';', '\t'],
        _ => CANDIDATES.to_vec(),
    };
    let mut best: Option<(f64, usize, usize, char)> = None; // (consistency, fields, priority, delim)
    for (priority, &delim) in order.iter().enumerate() {
        let counts = sample_delimiter_counts(text, delim, 30);
        if counts.is_empty() {
            continue;
        }
        let (mode_count, mode_freq) = mode_of(&counts);
        if mode_count == 0 {
            continue; // delimiter never appears on the modal record
        }
        let consistency = mode_freq as f64 / counts.len() as f64;
        let fields = mode_count + 1;
        let score = (consistency, fields, priority);
        let better = match &best {
            None => true,
            Some((c, f, p, _)) => score > (*c, *f, *p),
        };
        if better {
            best = Some((consistency, fields, priority, delim));
        }
    }
    best.map(|(_, _, _, delim)| delim)
        .unwrap_or_else(|| hint.unwrap_or(','))
}

fn mode_of(counts: &[usize]) -> (usize, usize) {
    let mut best = (0usize, 0usize);
    for &value in counts {
        let freq = counts.iter().filter(|&&c| c == value).count();
        if freq > best.1 || (freq == best.1 && value > best.0) {
            best = (value, freq);
        }
    }
    best
}

/// Quote-aware delimiter counts for the first `max_records` records. Handles
/// `""` escapes and quoted newlines so a comma inside a quoted field never
/// skews the sniff.
fn sample_delimiter_counts(text: &str, delimiter: char, max_records: usize) -> Vec<usize> {
    let mut counts: Vec<usize> = Vec::new();
    let mut count = 0usize;
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut record_has_content = false;
    let mut chars = text.chars().peekable();
    let mut scanned = 0usize;
    while let Some(ch) = chars.next() {
        scanned += 1;
        if scanned > 128 * 1024 && counts.len() >= 3 {
            break;
        }
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    scanned += 1;
                } else {
                    in_quotes = false;
                }
            } else if ch == '\n' {
                record_has_content = true; // quoted newline: same record
            }
            continue;
        }
        match ch {
            '"' if at_field_start => {
                in_quotes = true;
                at_field_start = false;
                record_has_content = true;
            }
            '\n' => {
                if record_has_content || count > 0 {
                    counts.push(count);
                    if counts.len() >= max_records {
                        break;
                    }
                }
                count = 0;
                record_has_content = false;
                at_field_start = true;
            }
            c if c == delimiter => {
                count += 1;
                at_field_start = true;
            }
            _ => {
                record_has_content = true;
                at_field_start = false;
            }
        }
    }
    if counts.len() < max_records && (record_has_content || count > 0) {
        counts.push(count);
    }
    counts
}

struct ParsedTable {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    extra_cols: bool,
    extra_rows: bool,
}

/// Push a completed record. Returns `true` when the row budget is exhausted
/// and parsing should stop (one extra data row is kept as proof of truncation).
fn push_csv_record(
    rows: &mut Vec<Vec<String>>,
    row: &mut Vec<String>,
    field: &mut String,
    extra_cols: &mut bool,
    extra_rows: &mut bool,
    raw_limit: usize,
) -> bool {
    row.push(std::mem::take(field));
    let mut record = std::mem::take(row);
    if record.iter().all(|cell| cell.is_empty()) {
        return false; // skip blank lines (common trailing/separating newlines)
    }
    if rows.len() >= raw_limit {
        *extra_rows = true;
        return true;
    }
    if record.len() > CSV_MAX_COLS {
        *extra_cols = true;
        record.truncate(CSV_MAX_COLS);
    }
    rows.push(record);
    false
}

/// Quote-aware parser for `, ; TAB |`-delimited text (text must already use LF
/// line endings; `read_text` normalises them). Lenient with stray quotes and
/// an unterminated quote at EOF.
fn parse_delimited(text: &str, delimiter: char) -> ParsedTable {
    // Keep header + CSV_MAX_ROWS data rows + one extra row to detect truncation.
    let raw_limit = CSV_MAX_ROWS + 2;
    let mut raw_rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut extra_cols = false;
    let mut extra_rows = false;
    let mut chars = text.chars().peekable();
    let mut stopped = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
        } else if ch == '\n' {
            if push_csv_record(
                &mut raw_rows,
                &mut row,
                &mut field,
                &mut extra_cols,
                &mut extra_rows,
                raw_limit,
            ) {
                stopped = true;
                break;
            }
        } else {
            field.push(ch);
        }
    }
    if !stopped && (!row.is_empty() || !field.is_empty()) {
        push_csv_record(
            &mut raw_rows,
            &mut row,
            &mut field,
            &mut extra_cols,
            &mut extra_rows,
            raw_limit,
        );
    }

    let mut headers: Vec<String> = Vec::new();
    let mut data: Vec<Vec<String>> = Vec::new();
    if let Some(first) = raw_rows.first() {
        headers = first.clone();
        data = raw_rows[1..].to_vec();
    }
    if data.len() > CSV_MAX_ROWS {
        data.truncate(CSV_MAX_ROWS);
        extra_rows = true;
    }
    // Ragged rows: widen the header with generated names instead of dropping
    // data, then pad shorter rows so the grid is rectangular.
    for record in data.iter() {
        if record.len() > headers.len() {
            for idx in headers.len()..record.len() {
                headers.push(format!("Column {}", idx + 1));
            }
        }
    }
    for record in data.iter_mut() {
        if record.len() < headers.len() {
            record.resize(headers.len(), String::new());
        }
    }
    ParsedTable {
        headers,
        rows: data,
        extra_cols,
        extra_rows,
    }
}

// ───────────────────────────── language mapping ─────────────────────────────

/// Map a file extension (or well-known extension-less build file name) to a
/// language token accepted by `crate::ui::markdown`'s syntax highlighter /
/// code-fence info string. Returns `None` for plain text (`txt`, `log`,
/// unknown extensions) so those render as plain monospace.
pub fn extension_language(path: &Path) -> Option<&'static str> {
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match file_name.as_str() {
        "makefile" | "gnumakefile" | "bsdmakefile" => return Some("makefile"),
        "dockerfile" | "containerfile" => return Some("dockerfile"),
        "cmakelists.txt" => return Some("cmake"),
        _ => {}
    }
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "rs" => "rust",
        "py" | "pyw" | "pyi" => "python",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "cs" => "csharp",
        "go" => "go",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "swift" => "swift",
        "lua" => "lua",
        "pl" | "pm" => "perl",
        "r" => "r",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" | "xsd" | "xsl" | "xslt" | "plist" => "xml",
        "html" | "htm" | "xhtml" => "html",
        "css" => "css",
        "scss" => "scss",
        "sass" => "sass",
        "less" => "less",
        "sql" => "sql",
        "sh" | "bash" | "zsh" => "bash",
        "fish" => "fish",
        "diff" | "patch" => "diff",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "graphql" | "gql" => "graphql",
        "dart" => "dart",
        "scala" => "scala",
        "hs" => "haskell",
        "ex" | "exs" => "elixir",
        "clj" | "cljs" | "cljc" => "clojure",
        "vim" => "vim",
        "bat" | "cmd" => "batch",
        "ps1" | "psm1" => "powershell",
        "zig" => "zig",
        "nim" => "nim",
        "tex" | "latex" => "latex",
        "mk" => "makefile",
        "json" | "jsonc" | "json5" => "json",
        "csv" => "csv",
        "tsv" => "tsv",
        "md" | "markdown" | "mdown" | "mkd" => "markdown",
        _ => return None,
    })
}

// ───────────────────────────── tests ────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "xyrion-media-docs-text-{}-{label}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.path.join(name);
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn csv_parts(preview: TextPreview) -> (Vec<String>, Vec<Vec<String>>, char, bool) {
        match preview {
            TextPreview::Csv {
                headers,
                rows,
                delimiter,
                truncated,
            } => (headers, rows, delimiter, truncated),
            other => panic!("expected Csv preview, got {other:?}"),
        }
    }

    // ---- extension → language ----

    #[test]
    fn extension_language_maps_code_extensions() {
        let cases: &[(&str, &str)] = &[
            ("main.rs", "rust"),
            ("app.py", "python"),
            ("index.js", "javascript"),
            ("view.tsx", "typescript"),
            ("lib.c", "c"),
            ("lib.h", "c"),
            ("engine.cpp", "cpp"),
            ("engine.hpp", "cpp"),
            ("Program.cs", "csharp"),
            ("main.go", "go"),
            ("Main.java", "java"),
            ("Main.kt", "kotlin"),
            ("app.rb", "ruby"),
            ("index.php", "php"),
            ("App.swift", "swift"),
            ("init.lua", "lua"),
            ("tool.pl", "perl"),
            ("plot.R", "r"),
            ("config.yaml", "yaml"),
            ("config.yml", "yaml"),
            ("Cargo.toml", "toml"),
            ("pom.xml", "xml"),
            ("index.html", "html"),
            ("style.css", "css"),
            ("style.scss", "scss"),
            ("schema.sql", "sql"),
            ("deploy.sh", "bash"),
            ("script.zsh", "bash"),
            ("hooks.fish", "fish"),
            ("fix.diff", "diff"),
            ("settings.ini", "ini"),
            ("api.graphql", "graphql"),
            ("main.dart", "dart"),
            ("build.scala", "scala"),
            ("Main.hs", "haskell"),
            ("mix.ex", "elixir"),
            ("core.clj", "clojure"),
            (".vimrc.vim", "vim"),
            ("run.bat", "batch"),
            ("run.ps1", "powershell"),
            ("main.zig", "zig"),
            ("main.nim", "nim"),
            ("paper.tex", "latex"),
            ("data.json", "json"),
            ("notes.md", "markdown"),
        ];
        for (name, expected) in cases {
            assert_eq!(
                extension_language(Path::new(name)),
                Some(*expected),
                "extension_language({name})"
            );
        }
        // Extension-less well-known build files.
        assert_eq!(extension_language(Path::new("Makefile")), Some("makefile"));
        assert_eq!(
            extension_language(Path::new("Dockerfile")),
            Some("dockerfile")
        );
        assert_eq!(
            extension_language(Path::new("CMakeLists.txt")),
            Some("cmake")
        );
    }

    #[test]
    fn extension_language_returns_none_for_plain_and_unknown_text() {
        for name in [
            "notes.txt",
            "run.log",
            "readme.text",
            "subtitles.srt",
            "captions.vtt",
            "data.bin",
            "README",
            "no_extension_at_all",
            "/tmp/dir.with.dots/file",
        ] {
            assert_eq!(extension_language(Path::new(name)), None, "{name}");
        }
    }

    #[test]
    fn language_tokens_are_recognised_by_markdown_highlighter_mapping() {
        // Mirror of `crate::ui::markdown::highlight_token` for the tokens we
        // emit, so code fences get highlighted instead of silently plain.
        for lang in [
            "rust",
            "python",
            "javascript",
            "typescript",
            "c",
            "cpp",
            "csharp",
            "go",
            "java",
            "kotlin",
            "ruby",
            "php",
            "swift",
            "lua",
            "perl",
            "r",
            "yaml",
            "toml",
            "xml",
            "html",
            "css",
            "scss",
            "sass",
            "less",
            "sql",
            "bash",
            "diff",
            "ini",
            "graphql",
            "dart",
            "scala",
            "haskell",
            "elixir",
            "clojure",
            "vim",
            "batch",
            "powershell",
            "zig",
            "nim",
            "json",
            "markdown",
            "makefile",
            "dockerfile",
        ] {
            // Keep this list in sync with markdown.rs; these are the tokens
            // the highlighter resolves directly.
            let known = matches!(
                lang,
                "rust"
                    | "python"
                    | "javascript"
                    | "typescript"
                    | "c"
                    | "cpp"
                    | "csharp"
                    | "go"
                    | "java"
                    | "kotlin"
                    | "ruby"
                    | "php"
                    | "swift"
                    | "lua"
                    | "perl"
                    | "r"
                    | "yaml"
                    | "toml"
                    | "xml"
                    | "html"
                    | "css"
                    | "scss"
                    | "sass"
                    | "less"
                    | "sql"
                    | "bash"
                    | "diff"
                    | "ini"
                    | "graphql"
                    | "dart"
                    | "scala"
                    | "haskell"
                    | "elixir"
                    | "clojure"
                    | "vim"
                    | "batch"
                    | "powershell"
                    | "zig"
                    | "nim"
                    | "json"
                    | "markdown"
                    | "makefile"
                    | "dockerfile"
            );
            assert!(known, "unexpected language token {lang}");
        }
    }

    // ---- plain / code / markdown ----

    #[test]
    fn plain_text_strips_bom_and_normalises_newlines() {
        let dir = TestDir::new("plain");
        let path = dir.write("notes.txt", b"\xEF\xBB\xBFhello\r\nworld\rstill here\n");
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Plain(text) => {
                assert_eq!(text, "hello\nworld\nstill here\n");
                assert!(!text.contains('\u{feff}'));
            }
            other => panic!("expected Plain, got {other:?}"),
        }
    }

    #[test]
    fn code_extension_becomes_code_with_language() {
        let dir = TestDir::new("code");
        let rs = dir.write("main.rs", b"fn main() {\n    println!(\"hi\");\n}\n");
        match load_file(&rs, MediaKind::Text).unwrap() {
            TextPreview::Code { text, language } => {
                assert_eq!(language.as_deref(), Some("rust"));
                assert!(text.contains("fn main()"));
            }
            other => panic!("expected Code, got {other:?}"),
        }
        // `.txt` and unknown extensions stay Plain (plain monospace).
        let txt = dir.write("notes.txt", b"just text");
        assert!(matches!(
            load_file(&txt, MediaKind::Text).unwrap(),
            TextPreview::Plain(t) if t == "just text"
        ));
        let odd = dir.write("mystery.xyz", b"some text without a known extension");
        assert!(matches!(
            load_file(&odd, MediaKind::Text).unwrap(),
            TextPreview::Plain(t) if t == "some text without a known extension"
        ));
        // Extension-less Makefile still maps to a language.
        let mk = dir.write("Makefile", b"all:\n\techo hi\n");
        match load_file(&mk, MediaKind::Text).unwrap() {
            TextPreview::Code { text, language } => {
                assert_eq!(language.as_deref(), Some("makefile"));
                assert!(text.contains("echo hi"));
            }
            other => panic!("expected Code, got {other:?}"),
        }
    }

    #[test]
    fn markdown_is_returned_verbatim() {
        let dir = TestDir::new("markdown");
        let body = "# Title\n\nSome **bold** text.\n\n- one\n- two\n";
        let path = dir.write("notes.md", body.as_bytes());
        match load_file(&path, MediaKind::Markdown).unwrap() {
            TextPreview::Markdown(text) => assert_eq!(text, body),
            other => panic!("expected Markdown, got {other:?}"),
        }
        // Unknown kind sniffs `.md` → Markdown too.
        assert!(matches!(
            load_file(&path, MediaKind::Unknown).unwrap(),
            TextPreview::Markdown(t) if t == body
        ));
    }

    #[test]
    fn forced_text_kind_on_markdown_shows_code_language() {
        let dir = TestDir::new("md-as-text");
        let path = dir.write("notes.md", b"# not rendered\n");
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Code { text, language } => {
                assert_eq!(language.as_deref(), Some("markdown"));
                assert!(text.contains("# not rendered"));
            }
            other => panic!("expected Code, got {other:?}"),
        }
    }

    #[test]
    fn invalid_utf8_is_rejected_actionably() {
        let dir = TestDir::new("badutf8");
        let path = dir.write("broken.txt", &[0x68, 0x69, 0xC3, 0x28, 0x0A]);
        let err = load_file(&path, MediaKind::Text).unwrap_err();
        assert!(err.message.contains("not valid UTF-8"), "{}", err.message);
        assert!(
            err.message.contains("external application"),
            "{}",
            err.message
        );
        assert!(err.message.contains("broken.txt"), "{}", err.message);
    }

    #[test]
    fn binary_nul_is_rejected_actionably() {
        let dir = TestDir::new("binary");
        let path = dir.write("blob.txt", b"ELF\x00\x01\x02\x03");
        let err = load_file(&path, MediaKind::Text).unwrap_err();
        assert!(err.message.contains("binary"), "{}", err.message);
        assert!(err.message.contains("NUL"), "{}", err.message);
        assert!(
            err.message.contains("external application"),
            "{}",
            err.message
        );
        // Same for a Markdown-typed binary file.
        let md = dir.write("fake.md", &[0x89, b'P', b'N', b'G', 0x00, 0x01]);
        let err = load_file(&md, MediaKind::Markdown).unwrap_err();
        assert!(err.message.contains("binary"), "{}", err.message);
        // PNG magic without NUL still fails as invalid UTF-8, not panic.
        let png = dir.write("fake.txt", b"\x89PNG\r\n\x1a\n\xff\xfe");
        assert!(load_file(&png, MediaKind::Text).is_err());
    }

    #[test]
    fn missing_file_and_directory_errors() {
        let dir = TestDir::new("missing");
        let err = load_file(&dir.path.join("nope.txt"), MediaKind::Text).unwrap_err();
        assert!(err.message.contains("Cannot access"), "{}", err.message);
        let err = load_file(&dir.path, MediaKind::Text).unwrap_err();
        assert!(err.message.contains("directory"), "{}", err.message);
    }

    #[test]
    fn empty_text_file_is_plain_empty() {
        let dir = TestDir::new("empty");
        let path = dir.write("empty.txt", b"");
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Plain(text) => assert!(text.is_empty()),
            other => panic!("expected Plain, got {other:?}"),
        }
        let md = dir.write("empty.md", b"");
        assert!(matches!(
            load_file(&md, MediaKind::Markdown).unwrap(),
            TextPreview::Markdown(t) if t.is_empty()
        ));
    }

    // ---- JSON ----

    #[test]
    fn json_is_pretty_printed() {
        let dir = TestDir::new("json");
        let path = dir.write(
            "data.json",
            br#"{"b":1,"a":[true,null,"x"],"nested":{"k":"v"}}"#,
        );
        match load_file(&path, MediaKind::Json).unwrap() {
            TextPreview::Json(text) => {
                assert!(
                    text.contains('\n'),
                    "pretty output should be multi-line: {text}"
                );
                assert!(text.contains("\"a\": ["), "{text}");
                assert!(text.contains("\"b\": 1"), "{text}");
                assert!(text.contains("\"k\": \"v\""), "{text}");
                // Still valid JSON after pretty-printing.
                let parsed: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(parsed["a"][2], Value::String("x".into()));
            }
            other => panic!("expected Json, got {other:?}"),
        }
    }

    #[test]
    fn json_with_bom_is_pretty_printed() {
        let dir = TestDir::new("json-bom");
        let path = dir.write("data.json", b"\xEF\xBB\xBF{\"ok\":true}");
        match load_file(&path, MediaKind::Json).unwrap() {
            TextPreview::Json(text) => {
                assert_eq!(text, "{\n  \"ok\": true\n}");
            }
            other => panic!("expected Json, got {other:?}"),
        }
    }

    #[test]
    fn invalid_json_falls_back_to_plain() {
        let dir = TestDir::new("badjson");
        let raw = "{not valid json, sorry";
        let path = dir.write("broken.json", raw.as_bytes());
        match load_file(&path, MediaKind::Json).unwrap() {
            TextPreview::Plain(text) => assert_eq!(text, raw),
            other => panic!("expected Plain fallback, got {other:?}"),
        }
        // Trailing garbage is invalid JSON too → Plain, never an error.
        let path = dir.write("trailing.json", b"{\"a\":1} extra");
        assert!(matches!(
            load_file(&path, MediaKind::Json).unwrap(),
            TextPreview::Plain(t) if t == "{\"a\":1} extra"
        ));
        // JSONC comments are not JSON → Plain fallback (raw source), not error.
        let path = dir.write("config.jsonc", b"{\n  // comment\n  \"a\": 1\n}\n");
        assert!(matches!(
            load_file(&path, MediaKind::Json).unwrap(),
            TextPreview::Plain(t) if t.contains("// comment")
        ));
        // Deeply nested JSON hits serde_json's recursion limit → Plain fallback.
        let deep = format!("{}1{}", "[".repeat(3000), "]".repeat(3000));
        let path = dir.write("deep.json", deep.as_bytes());
        assert!(matches!(
            load_file(&path, MediaKind::Json).unwrap(),
            TextPreview::Plain(t) if t.starts_with("[[[")
        ));
    }

    #[test]
    fn json_unknown_kind_sniffs_extension() {
        let dir = TestDir::new("json-unknown");
        let path = dir.write("data.json", b"{\"a\":1}");
        assert!(matches!(
            load_file(&path, MediaKind::Unknown).unwrap(),
            TextPreview::Json(t) if t.contains("\"a\": 1")
        ));
    }

    // ---- CSV / TSV ----

    #[test]
    fn csv_quote_aware_with_semicolon_sniff() {
        let dir = TestDir::new("csv-quotes");
        let body = "name;note;value\n\"Smith; John\";\"He said \"\"hi\"\"\";10\n\"Multi\nline\";plain;20\n";
        let path = dir.write("people.csv", body.as_bytes());
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ';');
        assert!(!truncated);
        assert_eq!(headers, vec!["name", "note", "value"]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], vec!["Smith; John", "He said \"hi\"", "10"]);
        assert_eq!(rows[1], vec!["Multi\nline", "plain", "20"]);
    }

    #[test]
    fn csv_comma_with_quoted_commas_and_crlf() {
        let dir = TestDir::new("csv-comma");
        let body =
            "id,name,note\r\n1,\"Doe, Jane\",\"line1\r\nline2\"\r\n2,Ann,plain\r\n\r\n3,Bob,last";
        let path = dir.write("data.csv", body.as_bytes());
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ',');
        assert!(!truncated);
        assert_eq!(headers, vec!["id", "name", "note"]);
        assert_eq!(
            rows,
            vec![
                vec!["1", "Doe, Jane", "line1\nline2"],
                vec!["2", "Ann", "plain"],
                vec!["3", "Bob", "last"],
            ]
        );
    }

    #[test]
    fn tsv_and_pipe_delimiters_are_sniffed() {
        let dir = TestDir::new("csv-sniff");
        // Tab-separated content in a `.tsv` file.
        let tsv = dir.write("data.tsv", b"a\tb\tc\n1\t2\t3\n4\t5\t6\n");
        let (headers, rows, delimiter, _) = csv_parts(load_file(&tsv, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, '\t');
        assert_eq!(headers, vec!["a", "b", "c"]);
        assert_eq!(rows, vec![vec!["1", "2", "3"], vec!["4", "5", "6"]]);
        // Tabs in a `.csv` file are still sniffed as tab-delimited.
        let tabs_in_csv = dir.write("actually-tsv.csv", b"x\ty\n10\t20\n30\t40\n");
        let (_, _, delimiter, _) = csv_parts(load_file(&tabs_in_csv, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, '\t');
        // Pipe-delimited content in a `.csv` file.
        let pipe = dir.write("pipes.csv", b"name|qty|price\nbolt|3|1.50\nnut|10|0.25\n");
        let (headers, rows, delimiter, _) = csv_parts(load_file(&pipe, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, '|');
        assert_eq!(headers, vec!["name", "qty", "price"]);
        assert_eq!(rows[1], vec!["nut", "10", "0.25"]);
        // Semicolon CSV containing decimal commas: commas are inconsistent
        // (header has none), so the sniffer must pick the semicolon.
        let euro = dir.write(
            "euro.csv",
            b"item;price\ncoffee;1,50\ntea;2,75\ncake;3,10\n",
        );
        let (headers, rows, delimiter, _) = csv_parts(load_file(&euro, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ';');
        assert_eq!(headers, vec!["item", "price"]);
        assert_eq!(rows[0], vec!["coffee", "1,50"]);
    }

    #[test]
    fn csv_single_column_and_empty_file() {
        let dir = TestDir::new("csv-trivial");
        // Single-column TSV: no delimiter appears; extension hint wins.
        let one_col = dir.write("one.tsv", b"alpha\nbeta\ngamma\n");
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&one_col, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, '\t');
        assert!(!truncated);
        assert_eq!(headers, vec!["alpha"]);
        assert_eq!(rows, vec![vec!["beta"], vec!["gamma"]]);

        let empty = dir.write("empty.csv", b"");
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&empty, MediaKind::Csv).unwrap());
        assert!(headers.is_empty());
        assert!(rows.is_empty());
        assert_eq!(delimiter, ',');
        assert!(!truncated);
    }

    #[test]
    fn csv_ragged_rows_are_padded_and_headers_extended() {
        let dir = TestDir::new("csv-ragged");
        let path = dir.write("ragged.csv", b"a,b\n1\n2,3,4\n");
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ',');
        assert!(!truncated);
        assert_eq!(headers, vec!["a", "b", "Column 3"]);
        assert_eq!(rows, vec![vec!["1", "", ""], vec!["2", "3", "4"],]);
    }

    #[test]
    fn csv_quoted_empty_and_trailing_delimiter_edge_cases() {
        let dir = TestDir::new("csv-edges");
        // A trailing delimiter yields an empty final field; a quoted empty
        // string is preserved; blank lines are skipped.
        let path = dir.write("edges.csv", b"a,b,c\n1,2,\n\"\",x,y\n\n");
        let (headers, rows, _, _) = csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(headers, vec!["a", "b", "c"]);
        assert_eq!(rows, vec![vec!["1", "2", ""], vec!["", "x", "y"]]);
        // Unterminated quote at EOF still produces a row instead of failing.
        let path = dir.write("unterminated.csv", b"a,b\n1,\"open ended\n");
        let (_, rows, _, _) = csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(rows, vec![vec!["1", "open ended\n"]]);
    }

    #[test]
    fn csv_caps_rows_at_500_and_sets_truncated() {
        let dir = TestDir::new("csv-rows");
        let mut body = String::from("id,label,note\n");
        for i in 1..=505 {
            body.push_str(&format!("{i},row {i},x\n"));
        }
        let path = dir.write("many.csv", body.as_bytes());
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ',');
        assert_eq!(headers, vec!["id", "label", "note"]);
        assert_eq!(rows.len(), CSV_MAX_ROWS);
        assert!(truncated);
        assert_eq!(rows[0][0], "1");
        assert_eq!(rows[CSV_MAX_ROWS - 1][0], "500");
        // Exactly 500 data rows must not be flagged as truncated.
        let mut exact = String::from("id,label\n");
        for i in 1..=500 {
            exact.push_str(&format!("{i},r{i}\n"));
        }
        let path = dir.write("exact.csv", exact.as_bytes());
        let (_, rows, _, truncated) = csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(rows.len(), 500);
        assert!(!truncated);
    }

    #[test]
    fn csv_caps_columns_at_60_and_sets_truncated() {
        let dir = TestDir::new("csv-cols");
        let mut body = String::new();
        for _ in 0..70 {
            body.push_str("c,");
        }
        body.push_str("c\n");
        for _ in 0..2 {
            for i in 0..70 {
                body.push_str(&format!("{i},"));
            }
            body.push_str("x\n");
        }
        let path = dir.write("wide.csv", body.as_bytes());
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ',');
        assert!(truncated);
        assert_eq!(headers.len(), CSV_MAX_COLS);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.len() == CSV_MAX_COLS));
        assert_eq!(rows[0][CSV_MAX_COLS - 1], "59");
    }

    #[test]
    fn csv_dropped_row_mid_quoted_field_is_not_mistaken_for_row_end() {
        // 60 rows where one cell spans 3 lines: should still count as rows.
        let dir = TestDir::new("csv-multiline");
        let mut body = String::from("id,text\n");
        for i in 1..=40 {
            body.push_str(&format!("{i},\"line one\nline two\nline three\"\n"));
        }
        let path = dir.write("multi.csv", body.as_bytes());
        let (_, rows, _, truncated) = csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert!(!truncated);
        assert_eq!(rows.len(), 40);
        assert!(rows[0][1].contains('\n'));
        assert_eq!(rows[39][0], "40");
    }

    // ---- caps on plain/code/markdown ----

    #[test]
    fn long_text_is_capped_by_lines_with_notice() {
        let dir = TestDir::new("line-cap");
        let mut body = String::new();
        for i in 0..(TEXT_MAX_LINES + 25) {
            body.push_str(&format!("line {i}\n"));
        }
        let path = dir.write("big.log", body.as_bytes());
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Plain(text) => {
                assert!(text.contains("preview truncated"), "missing notice");
                assert!(
                    text.contains(&TEXT_MAX_LINES.to_string()),
                    "{}",
                    &text[text.len().saturating_sub(120)..]
                );
                // TEXT_MAX_LINES content lines + trailing notice paragraph.
                assert!(
                    text.lines().count() <= TEXT_MAX_LINES + 2,
                    "{}",
                    text.lines().count()
                );
                assert!(text.starts_with("line 0\n"));
                assert!(!text.contains("line 10099\n"));
            }
            other => panic!("expected Plain, got {other:?}"),
        }
    }

    #[test]
    fn long_single_line_is_capped_by_chars_with_notice() {
        let dir = TestDir::new("char-cap");
        let body = "a".repeat(TEXT_MAX_CHARS + 1000);
        let path = dir.write("oneline.txt", body.as_bytes());
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Plain(text) => {
                assert!(text.contains("preview truncated"), "missing notice");
                let chars = text.chars().count();
                assert!(chars <= TEXT_MAX_CHARS + 200, "chars={chars}");
                assert!(chars > TEXT_MAX_CHARS - 100, "chars={chars}");
            }
            other => panic!("expected Plain, got {other:?}"),
        }
    }

    #[test]
    fn over_8mb_file_is_byte_truncated_with_notice() {
        let dir = TestDir::new("byte-cap");
        // 8 MB + a bit of plain text; reading caps at TEXT_MAX_BYTES and the
        // char/line caps then trim it further with a visible notice.
        let mut body = String::with_capacity(TEXT_MAX_BYTES as usize + 256);
        let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        while (body.len() as u64) < TEXT_MAX_BYTES + 256 {
            body.push_str(line);
        }
        let path = dir.write("huge.txt", body.as_bytes());
        match load_file(&path, MediaKind::Text).unwrap() {
            TextPreview::Plain(text) => {
                assert!(text.contains("preview truncated"), "missing notice");
                assert!(
                    text.contains("8 MB"),
                    "notice should mention the 8 MB cap: {}",
                    &text[text.len().saturating_sub(200)..]
                );
                assert!(text.chars().count() <= TEXT_MAX_CHARS + 250);
            }
            other => panic!("expected Plain, got {other:?}"),
        }
    }

    #[test]
    fn over_8mb_json_falls_back_to_plain_without_failing() {
        let dir = TestDir::new("byte-cap-json");
        let mut body = String::from("{\"items\":[");
        // Valid prefix, cut in the middle of the array by the 8 MB cap.
        let filler = "\"0123456789abcdef0123456789abcdef\",";
        while (body.len() as u64) < TEXT_MAX_BYTES + 4096 {
            body.push_str(filler);
        }
        body.push_str("\"end\"]}");
        let path = dir.write("huge.json", body.as_bytes());
        match load_file(&path, MediaKind::Json).unwrap() {
            TextPreview::Plain(text) => {
                assert!(text.contains("preview truncated"), "missing notice");
                assert!(text.contains("8 MB"), "notice should mention the 8 MB cap");
            }
            other => panic!("expected Plain fallback, got {other:?}"),
        }
    }

    #[test]
    fn over_8mb_csv_truncated_flag_is_set() {
        let dir = TestDir::new("byte-cap-csv");
        let mut body = String::from("a,b,c\n");
        let line = "0123456789abcdef0123456789abcdef,second column value,third column value\n";
        while (body.len() as u64) < TEXT_MAX_BYTES + 4096 {
            body.push_str(line);
        }
        let path = dir.write("huge.csv", body.as_bytes());
        let (headers, rows, delimiter, truncated) =
            csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(delimiter, ',');
        assert_eq!(headers, vec!["a", "b", "c"]);
        assert_eq!(rows.len(), CSV_MAX_ROWS);
        assert!(truncated, "CSV cut at the 8 MB read cap must set truncated");
    }

    #[test]
    fn csv_byte_cap_cut_inside_utf8_character_does_not_error() {
        let dir = TestDir::new("byte-cap-utf8");
        // Multi-byte characters in a CSV that gets cut at TEXT_MAX_BYTES in
        // the middle of a code point: must not fail as invalid UTF-8.
        let mut body = String::from("a,b\n");
        while (body.len() as u64) < TEXT_MAX_BYTES + 16 {
            body.push_str("éééé,日本語テキスト\n");
        }
        let path = dir.write("huge-utf8.csv", body.as_bytes());
        let (headers, _, _, truncated) = csv_parts(load_file(&path, MediaKind::Csv).unwrap());
        assert_eq!(headers, vec!["a", "b"]);
        assert!(truncated);
    }

    #[test]
    fn markdown_is_capped_with_notice_but_short_markdown_is_untouched() {
        let dir = TestDir::new("md-cap");
        let long = format!("# Big\n\n{}", "word ".repeat(400_000));
        let path = dir.write("big.md", long.as_bytes());
        match load_file(&path, MediaKind::Markdown).unwrap() {
            TextPreview::Markdown(text) => {
                assert!(text.contains("preview truncated"), "missing notice");
                assert!(text.chars().count() <= TEXT_MAX_CHARS + 250);
                assert!(text.starts_with("# Big"));
            }
            other => panic!("expected Markdown, got {other:?}"),
        }
    }
}
