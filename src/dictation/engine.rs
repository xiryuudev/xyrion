//! Pure dictation engine (no IO): turns the Live STT stream (finalized
//! segments + the current speculative interim) into a rendered text, processes
//! standard and custom voice edit commands, and produces minimal typing diffs
//! for the focused application with an anti-jump guard.
//!
//! v0.25.1: commands are recognized anywhere on word boundaries (punctuation
//! tolerant), and commands inside the interim are executed automatically once
//! the interim text has been unchanged for `STABLE_MS` (300 ms) — no need to
//! wait for the next word or the final. `hapus semua` is only recognized at the
//! end of an utterance; command punctuation is discarded (use the spoken
//! punctuation commands instead).

use crate::config::DictationConfig;

/// One step emitted by the engine for the typing writer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TypeStep {
    /// Number of Backspaces to send before inserting `insert`.
    pub backspaces: usize,
    /// Text to type after the Backspaces.
    pub insert: String,
}

impl TypeStep {
    pub fn is_empty(&self) -> bool {
        self.backspaces == 0 && self.insert.is_empty()
    }
}

/// Standard voice command kinds (Indonesian + basic English aliases).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdCommand {
    BackspaceWords(usize),
    DeleteSentence,
    DeleteAll,
    Newline,
    InsertPunct(&'static str),
    /// `perbaiki kata <X>` / `koreksi kata <X>`: replace the last word with X.
    ReplaceLastWord(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Cmd {
    Std(StdCommand),
    Custom(String),
}

/// Interim text must stay unchanged for this long before a pending command (or
/// a suspicious literal revision) is executed.
pub const STABLE_MS: u64 = 300;
/// Anti-jump guard thresholds for literal interim revisions.
const MAX_JUMP_BACKSPACES: usize = 80;
const MAX_STEP_BACKSPACES: usize = 240;

const PUNCT: &[char] = &[
    '.', ',', '!', '?', ';', ':', '"', '\'', '(', ')', '[', ']', '{', '}', '…', '—', '–',
];

#[derive(Debug, Clone)]
struct WordTok {
    start: usize,
    end: usize,
    lower: String,
}

/// Pure engine state for one dictation session.
pub struct Engine {
    trigger: String,
    voice_commands: bool,
    /// (lowercase words, replacement text), longest names first.
    custom: Vec<(Vec<String>, String)>,
    /// Finalized segments (replayed deterministically into the output).
    finals: Vec<String>,
    /// Current speculative interim segment.
    interim: String,
    /// Last raw interim text seen (for change detection).
    last_interim_seen: String,
    /// Number of words of `interim` whose effects are confirmed (literals typed
    /// and commands executed).
    confirmed_words: usize,
    /// True when the confirmed interim prefix contains an executed command.
    confirmed_had_command: bool,
    /// Timestamp (ms, caller clock) when `interim` last changed.
    stable_since: Option<u64>,
    /// A complete command is waiting at the unconfirmed interim tail.
    pending_command: bool,
    /// Suspicious literal revision waiting for stability confirmation.
    pending_guard: Option<String>,
    /// Text already typed into the focused application.
    typed: String,
    /// Visible preview text (always equals `typed`).
    preview: String,
    /// Currently held-back raw tail (candidate command or pending command).
    holdback: String,
}

impl Engine {
    pub fn new(cfg: &DictationConfig) -> Self {
        let mut custom: Vec<(Vec<String>, String)> = cfg
            .commands
            .iter()
            .map(|c| {
                let words = c
                    .name
                    .split_whitespace()
                    .map(|w| w.to_ascii_lowercase())
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>();
                (words, c.text.clone())
            })
            .filter(|(w, t)| !w.is_empty() && !t.is_empty())
            .collect();
        // Longest names first so "email kantor" wins over "email".
        custom.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Self {
            trigger: cfg.trigger.trim().to_ascii_lowercase(),
            voice_commands: cfg.voice_commands,
            custom,
            finals: Vec::new(),
            interim: String::new(),
            last_interim_seen: String::new(),
            confirmed_words: 0,
            confirmed_had_command: false,
            stable_since: None,
            pending_command: false,
            pending_guard: None,
            typed: String::new(),
            preview: String::new(),
            holdback: String::new(),
        }
    }

    /// Text already typed into the app.
    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// Visible preview text (rendered minus holdback).
    pub fn preview(&self) -> &str {
        &self.preview
    }

    /// Currently held-back candidate/pending command tail (not yet typed).
    pub fn holdback(&self) -> &str {
        &self.holdback
    }

    /// Feed a speculative interim update for the current segment.
    /// Legacy helper using clock 0; prefer [`Engine::on_interim_at`].
    pub fn on_interim(&mut self, text: &str) -> TypeStep {
        self.on_interim_at(text, 0)
    }

    /// Feed a speculative interim update with the caller's monotonic clock (ms).
    pub fn on_interim_at(&mut self, text: &str, now_ms: u64) -> TypeStep {
        // Some servers send a cumulative interim that already contains the
        // finalized segments; strip that prefix so committed text is not
        // appended a second time.
        let stripped = self.strip_committed_prefix(text);
        let t = stripped.trim_end().to_string();
        if t != self.last_interim_seen {
            self.stable_since = Some(now_ms);
            self.pending_guard = None;
            let old = self.last_interim_seen.clone();
            let old_words = word_tokens(&old);
            let new_words = word_tokens(&t);
            let old_conf = self.confirmed_words.min(old_words.len());
            if self.confirmed_had_command && old_conf > 0 {
                // Commands are locked: keep the confirmed word count when the
                // new interim still starts with the same confirmed words
                // (casing/punctuation-insensitive); otherwise reprocess from
                // the segment start (final will reconcile anyway).
                let prefix_ok = new_words.len() >= old_conf
                    && (0..old_conf).all(|i| new_words[i].lower == old_words[i].lower);
                if !prefix_ok {
                    self.confirmed_words = 0;
                    self.confirmed_had_command = false;
                } else {
                    self.confirmed_words = old_conf;
                }
            } else {
                // Only literals were typed so far: re-render from scratch so
                // literal revisions apply aggressively.
                self.confirmed_words = 0;
            }
            self.last_interim_seen = t.clone();
            self.interim = t;
        }
        self.process(now_ms, false, false)
    }

    /// Called periodically by the caller (e.g. every ~15 ms). Executes a
    /// pending command (or accepts a guarded literal revision) once the interim
    /// has been unchanged for `STABLE_MS`.
    pub fn tick(&mut self, now_ms: u64) -> TypeStep {
        if !self.pending_command && self.pending_guard.is_none() {
            return TypeStep::default();
        }
        let Some(since) = self.stable_since else {
            return TypeStep::default();
        };
        if now_ms.saturating_sub(since) < STABLE_MS {
            return TypeStep::default();
        }
        self.process(now_ms, true, true)
    }

    /// Remove a leading committed finals prefix from a cumulative interim.
    fn strip_committed_prefix(&self, raw: &str) -> String {
        if self.finals.is_empty() {
            return raw.to_string();
        }
        let committed = self.finals.join(" ");
        let cw: Vec<String> = word_tokens(&committed)
            .into_iter()
            .map(|w| w.lower)
            .collect();
        if cw.is_empty() {
            return raw.to_string();
        }
        let iw = word_tokens(raw);
        if iw.len() < cw.len() {
            return raw.to_string();
        }
        let ok = cw.iter().zip(iw.iter()).all(|(a, b)| *a == b.lower);
        if !ok {
            return raw.to_string();
        }
        let cut = iw[cw.len() - 1].end;
        raw[cut..].trim_start().to_string()
    }

    /// Feed a finalized segment from the Live stream. Cumulative finals (the
    /// server repeats everything committed so far) replace earlier segments.
    pub fn on_final(&mut self, segment: &str) -> TypeStep {
        let seg = segment.trim().to_string();
        self.interim.clear();
        self.last_interim_seen.clear();
        self.confirmed_words = 0;
        self.confirmed_had_command = false;
        self.stable_since = None;
        self.pending_command = false;
        self.pending_guard = None;
        self.holdback.clear();
        if !seg.is_empty() {
            let joined = self.finals.join(" ");
            let lj = normalize_text(&joined);
            let ls = normalize_text(&seg);
            if !lj.is_empty() && ls.starts_with(&lj) {
                self.finals = vec![seg];
            } else {
                self.finals.push(seg);
            }
        }
        let (target, explicit_clear) = self.replay_finals();
        self.apply_final(target, explicit_clear)
    }

    /// End of session: commit the interim segment (execute a held command) and
    /// flush the final text.
    pub fn flush(&mut self) -> TypeStep {
        if self.interim.trim().is_empty() {
            return TypeStep::default();
        }
        let seg = self.interim.clone();
        // Treat the remaining interim as a final segment: since finals excludes
        // the interim output, reprocess deterministically on top of finals.
        let step = self.process(u64::MAX, true, true);
        self.interim.clear();
        self.last_interim_seen.clear();
        self.confirmed_words = 0;
        self.confirmed_had_command = false;
        self.pending_command = false;
        self.pending_guard = None;
        self.holdback.clear();
        let joined = self.finals.join(" ");
        let lj = normalize_text(&joined);
        let ls = normalize_text(&seg);
        if !lj.is_empty() && ls.starts_with(&lj) {
            self.finals = vec![seg];
        } else {
            self.finals.push(seg);
        }
        // The output already reflects the interim processing; keep it.
        self.preview = self.typed.clone();
        step
    }

    fn process(&mut self, now_ms: u64, allow_commands: bool, force_guard: bool) -> TypeStep {
        let (base, base_clear) = self.replay_finals();
        let r = render_segment(
            self.voice_commands,
            &self.trigger,
            &self.custom,
            &base,
            &self.interim,
            self.confirmed_words,
            allow_commands,
        );
        let command_change =
            r.executed_any || r.had_confirmed_command || r.explicit_clear || base_clear;
        let applied = self.apply_rendered(r, now_ms, force_guard, command_change);
        self.preview = self.typed.clone();
        applied
    }

    fn apply_rendered(
        &mut self,
        r: RenderOut,
        _now_ms: u64,
        force_guard: bool,
        command_change: bool,
    ) -> TypeStep {
        let target = r.target;
        let new_confirmed = r.new_confirmed_words;
        let had_conf = r.had_confirmed_command || r.executed_any;
        let pending = r.pending_command;
        let holdback = r.holdback;
        let explicit_clear = r.explicit_clear;

        if target == self.typed {
            self.confirmed_words = new_confirmed;
            self.confirmed_had_command = had_conf;
            self.pending_command = pending;
            self.holdback = holdback;
            return TypeStep::default();
        }
        if target.is_empty() && !command_change && !explicit_clear {
            // Never wipe the screen because the interim momentarily went empty.
            self.confirmed_words = new_confirmed;
            self.pending_command = pending;
            self.holdback = holdback;
            return TypeStep::default();
        }
        let common = common_prefix_bytes(&self.typed, &target);
        let backspaces = self.typed[common..].chars().count();
        let insert = target[common..].to_string();
        let removed = &self.typed[common..];
        let suspicious = !command_change
            && (backspaces > MAX_JUMP_BACKSPACES
                || (backspaces > 0 && count_sentence_ends(removed) >= 2));
        self.confirmed_words = new_confirmed;
        self.confirmed_had_command = had_conf;
        self.pending_command = pending;
        self.holdback = holdback;
        if suspicious && !force_guard {
            if self.pending_guard.as_deref() != Some(target.as_str()) {
                self.pending_guard = Some(target);
                return TypeStep::default();
            }
            // Same suspicious target repeated: fall through only when forced.
            return TypeStep::default();
        }
        if backspaces > MAX_STEP_BACKSPACES && !command_change && !force_guard {
            self.pending_guard = Some(target);
            return TypeStep::default();
        }
        self.pending_guard = None;
        self.typed = target;
        TypeStep { backspaces, insert }
    }

    fn apply_final(&mut self, target: String, explicit_clear: bool) -> TypeStep {
        if target == self.typed {
            return TypeStep::default();
        }
        if target.is_empty() && !explicit_clear {
            return TypeStep::default();
        }
        let common = common_prefix_bytes(&self.typed, &target);
        let backspaces = self.typed[common..].chars().count();
        let insert = target[common..].to_string();
        self.typed = target;
        self.pending_guard = None;
        TypeStep { backspaces, insert }
    }

    /// Replay finalized segments deterministically into the output text.
    /// Returns `(text, explicit_clear)` where `explicit_clear` is true when the
    /// last segment ended with an explicit delete-all command.
    fn replay_finals(&self) -> (String, bool) {
        let mut out = String::new();
        let mut explicit = false;
        for seg in &self.finals {
            let r = render_segment(
                self.voice_commands,
                &self.trigger,
                &self.custom,
                &out,
                seg,
                usize::MAX,
                true,
            );
            out = r.target;
            explicit = r.explicit_clear;
        }
        (out, explicit)
    }
}

struct RenderOut {
    target: String,
    new_confirmed_words: usize,
    pending_command: bool,
    holdback: String,
    executed_any: bool,
    had_confirmed_command: bool,
    explicit_clear: bool,
}

/// Render `seg` on top of `base`. Words `[0..confirmed_words)` are already
/// applied (literals typed / commands executed); when `allow_commands` is false
/// a complete command after the confirmed prefix is held back instead of
/// executed. Pending commands and incomplete candidate tails are returned as
/// `holdback` (raw source text not yet typed).
fn render_segment(
    voice_commands: bool,
    trigger: &str,
    custom: &[(Vec<String>, String)],
    base: &str,
    seg: &str,
    confirmed_words: usize,
    allow_commands: bool,
) -> RenderOut {
    let words = word_tokens(seg);
    let mut out = base.to_string();
    let mut last_byte = 0usize;
    let mut i = 0usize;
    let mut executed_any = false;
    let mut had_confirmed = false;
    let mut explicit_clear = false;
    loop {
        if i >= words.len() {
            append_piece(&mut out, &seg[last_byte..]);
            return RenderOut {
                target: out,
                new_confirmed_words: words.len(),
                pending_command: false,
                holdback: String::new(),
                executed_any,
                had_confirmed_command: had_confirmed,
                explicit_clear,
            };
        }
        // Find the earliest command starting at or after word i.
        let mut found: Option<(usize, Cmd, usize, usize)> = None; // (k, cmd, consumed, end_byte)
        for k in i..words.len() {
            if let Some((cmd, consumed, end_byte)) =
                match_command_at(&words, k, seg, voice_commands, trigger, custom)
            {
                found = Some((k, cmd, consumed, end_byte));
                break;
            }
        }
        match found {
            Some((k, cmd, consumed, cmd_end)) => {
                append_piece(&mut out, &seg[last_byte..words[k].start]);
                let already = k + consumed <= confirmed_words;
                if already || allow_commands {
                    let is_clear = matches!(&cmd, Cmd::Std(StdCommand::DeleteAll));
                    execute_cmd(&mut out, &cmd);
                    if is_clear {
                        explicit_clear = true;
                    }
                    if already {
                        had_confirmed = true;
                    } else {
                        executed_any = true;
                    }
                    last_byte = cmd_end;
                    i = k + consumed;
                } else {
                    // Complete command waiting at the unconfirmed tail.
                    let hold = seg[words[k].start..].to_string();
                    return RenderOut {
                        target: out,
                        new_confirmed_words: k,
                        pending_command: true,
                        holdback: hold,
                        executed_any,
                        had_confirmed_command: had_confirmed,
                        explicit_clear,
                    };
                }
            }
            None => {
                if let Some(j) = candidate_suffix_start(&words, i, voice_commands, trigger, custom)
                {
                    append_piece(&mut out, &seg[last_byte..words[j].start]);
                    let hold = seg[words[j].start..].to_string();
                    return RenderOut {
                        target: out,
                        new_confirmed_words: j,
                        pending_command: false,
                        holdback: hold,
                        executed_any,
                        had_confirmed_command: had_confirmed,
                        explicit_clear,
                    };
                }
                append_piece(&mut out, &seg[last_byte..]);
                return RenderOut {
                    target: out,
                    new_confirmed_words: words.len(),
                    pending_command: false,
                    holdback: String::new(),
                    executed_any,
                    had_confirmed_command: had_confirmed,
                    explicit_clear,
                };
            }
        }
    }
}

/// Append a literal piece preserving natural word spacing.
fn append_piece(out: &mut String, piece: &str) {
    let p = piece.trim();
    if p.is_empty() {
        return;
    }
    if out.is_empty() {
        out.push_str(p);
        return;
    }
    let last = out.chars().last().unwrap_or(' ');
    let first = p.chars().next().unwrap_or(' ');
    if last.is_whitespace() || matches!(first, '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']') {
        out.push_str(p);
    } else {
        out.push(' ');
        out.push_str(p);
    }
}

fn execute_cmd(out: &mut String, cmd: &Cmd) {
    match cmd {
        Cmd::Std(std) => apply_std(out, std),
        Cmd::Custom(text) => append_piece(out, text),
    }
}

fn apply_std(out: &mut String, cmd: &StdCommand) {
    match cmd {
        StdCommand::BackspaceWords(n) => delete_last_words(out, *n),
        StdCommand::DeleteSentence => {
            let trimmed = out.trim_end();
            if let Some(idx) = trimmed.rfind(|c: char| matches!(c, '.' | '!' | '?')) {
                *out = trimmed[..=idx].to_string();
            } else {
                out.clear();
            }
        }
        StdCommand::DeleteAll => out.clear(),
        StdCommand::Newline => out.push('\n'),
        StdCommand::InsertPunct(p) => {
            if *p == " " {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            } else {
                let base = out.trim_end().to_string();
                *out = format!("{base}{p}");
            }
        }
        StdCommand::ReplaceLastWord(word) => {
            delete_last_words(out, 1);
            append_piece(out, word);
        }
    }
}

fn delete_last_words(out: &mut String, n: usize) {
    let trimmed = out.trim_end();
    let mut end = trimmed.len();
    for _ in 0..n {
        match trimmed[..end].rfind(char::is_whitespace) {
            Some(idx) => {
                end = idx;
                while end > 0 && trimmed.as_bytes()[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
            }
            None => {
                end = 0;
                break;
            }
        }
    }
    *out = trimmed[..end].to_string();
}

/// Normalize for command matching: lowercase, trim, strip surrounding/trailing
/// punctuation, collapse whitespace.
pub fn normalize_command(text: &str) -> String {
    let lower = text.trim().to_ascii_lowercase();
    let trimmed = lower.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '"' | '\'')
    });
    trimmed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_text(text: &str) -> String {
    text.to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn word_tokens(s: &str) -> Vec<WordTok> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ch) in s.char_indices() {
        if ch.is_alphanumeric() || ch == '_' {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(st) = start.take() {
            out.push(WordTok {
                start: st,
                end: i,
                lower: s[st..i].to_ascii_lowercase(),
            });
        }
    }
    if let Some(st) = start {
        out.push(WordTok {
            start: st,
            end: s.len(),
            lower: s[st..].to_ascii_lowercase(),
        });
    }
    out
}

fn common_prefix_bytes(a: &str, b: &str) -> usize {
    let mut n = 0usize;
    for (ca, cb) in a.chars().zip(b.chars()) {
        if ca != cb {
            break;
        }
        n += ca.len_utf8();
    }
    n
}

fn count_sentence_ends(s: &str) -> usize {
    s.chars().filter(|c| matches!(c, '.' | '!' | '?')).count()
}

/// Join base text and the next rendered piece preserving natural spacing.
pub fn join_text(a: &str, b: &str) -> String {
    if b.is_empty() {
        return a.to_string();
    }
    let mut out = a.to_string();
    append_piece(&mut out, b);
    out
}

/// Absorb punctuation immediately attached after a command/replacement word so
/// it is discarded (punctuation is spoken via commands; custom replacements
/// always drop it).
fn absorb_punct_end(seg: &str, mut b: usize) -> usize {
    while b < seg.len() {
        let ch = seg[b..].chars().next().unwrap();
        if PUNCT.contains(&ch) {
            b += ch.len_utf8();
        } else {
            break;
        }
    }
    b
}

fn small_number(w: &str) -> Option<usize> {
    match w.trim() {
        "satu" | "one" => Some(1),
        "dua" | "two" => Some(2),
        "tiga" | "three" => Some(3),
        "empat" | "four" => Some(4),
        "lima" | "five" => Some(5),
        "enam" | "six" => Some(6),
        "tujuh" | "seven" => Some(7),
        "delapan" | "eight" => Some(8),
        "sembilan" | "nine" => Some(9),
        "sepuluh" | "ten" => Some(10),
        "sebelas" | "eleven" => Some(11),
        "dua belas" | "twelve" => Some(12),
        "tiga belas" | "thirteen" => Some(13),
        "empat belas" | "fourteen" => Some(14),
        "lima belas" | "fifteen" => Some(15),
        "enam belas" | "sixteen" => Some(16),
        "tujuh belas" | "seventeen" => Some(17),
        "delapan belas" | "eighteen" => Some(18),
        "sembilan belas" | "nineteen" => Some(19),
        "dua puluh" | "twenty" => Some(20),
        _ => w.parse::<usize>().ok().filter(|n| (1..=99).contains(n)),
    }
}

fn word_number(w: &str) -> Option<usize> {
    let w = w.trim().to_ascii_lowercase();
    if let Ok(n) = w.parse::<usize>() {
        return (1..=99).contains(&n).then_some(n);
    }
    let parts: Vec<&str> = w.split_whitespace().collect();
    if parts.len() == 2 {
        let tens = match parts[0] {
            "dua" | "two" => Some(20usize),
            "tiga" | "three" => Some(30),
            _ => None,
        };
        if let Some(t) = tens {
            if let Some(u) = small_number(parts[1]) {
                return Some(t + u);
            }
        }
    }
    if parts.len() <= 2 {
        return small_number(&w);
    }
    None
}

/// Parse an exact standard command phrase (already normalized words). Returns
/// the command and the number of words consumed. `tail_only` commands (hapus
/// semua/delete all) only match when they end the utterance.
fn match_standard(
    words: &[WordTok],
    i: usize,
    seg: &str,
    voice_commands: bool,
) -> Option<(StdCommand, usize)> {
    if !voice_commands {
        return None;
    }
    let w = |k: usize| -> Option<&str> { words.get(i + k).map(|x| x.lower.as_str()) };
    let n = words.len();
    let is_tail = |consumed: usize| i + consumed == n;
    match w(0)? {
        "hapus" => {
            if w(1) == Some("semua") {
                let mut consumed = 2;
                if matches!(w(2), Some("teks") | Some("kata") | Some("isi")) {
                    consumed = 3;
                }
                if is_tail(consumed) {
                    return Some((StdCommand::DeleteAll, consumed));
                }
                return None;
            }
            if w(1) == Some("kata") {
                return Some((StdCommand::BackspaceWords(1), 2));
            }
            if w(1) == Some("satu") && w(2) == Some("kata") {
                return Some((StdCommand::BackspaceWords(1), 3));
            }
            if w(1) == Some("kalimat") {
                return Some((StdCommand::DeleteSentence, 2));
            }
            if w(1) == Some("satu") && w(2) == Some("kalimat") {
                return Some((StdCommand::DeleteSentence, 3));
            }
            if let Some(num) = w(1).and_then(|x| word_number(x)) {
                if matches!(w(2), Some("kata") | Some("words") | Some("word")) {
                    return Some((StdCommand::BackspaceWords(num), 3));
                }
                return Some((StdCommand::BackspaceWords(num), 2));
            }
            None
        }
        "delete" => {
            if w(1) == Some("all") || (w(1) == Some("semua") && w(2).is_none()) {
                let consumed = if w(1) == Some("all") { 2 } else { 2 };
                return is_tail(consumed).then_some((StdCommand::DeleteAll, consumed));
            }
            if w(1) == Some("word") {
                return Some((StdCommand::BackspaceWords(1), 2));
            }
            if w(1) == Some("last") && w(2) == Some("word") {
                return Some((StdCommand::BackspaceWords(1), 3));
            }
            if w(1) == Some("sentence") {
                return Some((StdCommand::DeleteSentence, 2));
            }
            if let Some(num) = w(1).and_then(|x| word_number(x)) {
                if matches!(w(2), Some("words") | Some("word")) {
                    return Some((StdCommand::BackspaceWords(num), 3));
                }
                return Some((StdCommand::BackspaceWords(num), 2));
            }
            None
        }
        "backspace" => Some((StdCommand::BackspaceWords(1), 1)),
        "back" if w(1) == Some("space") => Some((StdCommand::BackspaceWords(1), 2)),
        "baris" if w(1) == Some("baru") => Some((StdCommand::Newline, 2)),
        "enter" | "newline" => Some((StdCommand::Newline, 1)),
        "new" if w(1) == Some("line") => Some((StdCommand::Newline, 2)),
        "titik" if w(1) == Some("dua") => Some((StdCommand::InsertPunct(":"), 2)),
        "titik" if w(1) == Some("koma") => Some((StdCommand::InsertPunct(";"), 2)),
        "titik" | "dot" | "period" => Some((StdCommand::InsertPunct("."), 1)),
        "koma" | "comma" => Some((StdCommand::InsertPunct(","), 1)),
        "tanda" if w(1) == Some("tanya") => Some((StdCommand::InsertPunct("?"), 2)),
        "tanda" if w(1) == Some("seru") => Some((StdCommand::InsertPunct("!"), 2)),
        "question" if w(1) == Some("mark") => Some((StdCommand::InsertPunct("?"), 2)),
        "exclamation" if w(1) == Some("mark") => Some((StdCommand::InsertPunct("!"), 2)),
        "spasi" | "space" => Some((StdCommand::InsertPunct(" "), 1)),
        "perbaiki" | "koreksi" if w(1) == Some("kata") => {
            let rep = words.get(i + 2)?;
            let word = seg[rep.start..rep.end].to_string();
            Some((StdCommand::ReplaceLastWord(word), 3))
        }
        _ => None,
    }
}

fn match_command_at(
    words: &[WordTok],
    i: usize,
    seg: &str,
    voice_commands: bool,
    trigger: &str,
    custom: &[(Vec<String>, String)],
) -> Option<(Cmd, usize, usize)> {
    if let Some((cmd, consumed)) = match_standard(words, i, seg, voice_commands) {
        let end_byte = absorb_punct_end(seg, words[i + consumed - 1].end);
        return Some((Cmd::Std(cmd), consumed, end_byte));
    }
    if !trigger.is_empty() && words[i].lower == trigger {
        for (name_words, replacement) in custom {
            let end_idx = i + 1 + name_words.len();
            if end_idx > words.len() {
                continue;
            }
            let ok = name_words
                .iter()
                .enumerate()
                .all(|(k, nw)| words[i + 1 + k].lower == *nw);
            if ok {
                let end_byte = absorb_punct_end(seg, words[end_idx - 1].end);
                return Some((
                    Cmd::Custom(replacement.clone()),
                    1 + name_words.len(),
                    end_byte,
                ));
            }
        }
    }
    None
}

fn std_phrase_words() -> Vec<Vec<&'static str>> {
    let mut v: Vec<Vec<&'static str>> = vec![
        vec!["hapus", "kata"],
        vec!["hapus", "satu", "kata"],
        vec!["hapus", "kalimat"],
        vec!["hapus", "satu", "kalimat"],
        vec!["hapus", "semua"],
        vec!["hapus", "semua", "teks"],
        vec!["hapus", "semua", "kata"],
        vec!["hapus", "semua", "isi"],
        vec!["delete", "word"],
        vec!["delete", "last", "word"],
        vec!["delete", "sentence"],
        vec!["delete", "all"],
        vec!["backspace"],
        vec!["back", "space"],
        vec!["baris", "baru"],
        vec!["enter"],
        vec!["new", "line"],
        vec!["newline"],
        vec!["titik", "dua"],
        vec!["titik", "koma"],
        vec!["titik"],
        vec!["dot"],
        vec!["period"],
        vec!["koma"],
        vec!["comma"],
        vec!["tanda", "tanya"],
        vec!["tanda", "seru"],
        vec!["question", "mark"],
        vec!["exclamation", "mark"],
        vec!["spasi"],
        vec!["space"],
        // Replacement word placeholder so "perbaiki" / "perbaiki kata" are
        // prefix candidates (not complete commands without the replacement).
        vec!["perbaiki", "kata", "_"],
        vec!["koreksi", "kata", "_"],
    ];
    // "hapus" alone is a prefix candidate of the commands above; no separate
    // entry needed. Number variants are complete commands and also prefix
    // candidates ("hapus" + number is complete, so candidates match earlier).
    v.push(vec!["hapus", "_"]);
    v.push(vec!["hapus", "_", "kata"]);
    v.push(vec!["delete", "_"]);
    v.push(vec!["delete", "_", "words"]);
    v
}

/// Is `slice` (lowercase words) a non-empty proper prefix of some standard
/// command phrase, or an incomplete custom command trigger/name?
fn is_candidate_slice(
    slice: &[String],
    voice_commands: bool,
    trigger: &str,
    custom: &[(Vec<String>, String)],
) -> bool {
    if slice.is_empty() {
        return false;
    }
    if voice_commands {
        for phrase in std_phrase_words() {
            let pw: Vec<&str> = phrase;
            if pw.len() > slice.len()
                && pw[..slice.len()]
                    .iter()
                    .zip(slice.iter())
                    .all(|(a, b)| *a == b.as_str())
            {
                return true;
            }
        }
    }
    if !trigger.is_empty() && slice[0] == trigger {
        if slice.len() == 1 {
            return true;
        }
        let rest = &slice[1..];
        return custom.iter().any(|(name, _)| {
            let name_lower: Vec<&str> = name.iter().map(|s| s.as_str()).collect();
            name_lower.len() > rest.len()
                && name_lower[..rest.len()]
                    .iter()
                    .zip(rest.iter())
                    .all(|(a, b)| *a == b.as_str())
        });
    }
    // Trigger partial word? (trigger itself is matched at its own word start)
    false
}

fn candidate_suffix_start(
    words: &[WordTok],
    from: usize,
    voice_commands: bool,
    trigger: &str,
    custom: &[(Vec<String>, String)],
) -> Option<usize> {
    let max_tail = 5usize;
    if from >= words.len() {
        return None;
    }
    let start_j = words.len().saturating_sub(max_tail).max(from);
    // Earliest j whose suffix is a candidate (longest held tail).
    for j in start_j..words.len() {
        let slice: Vec<String> = words[j..].iter().map(|w| w.lower.clone()).collect();
        if is_candidate_slice(&slice, voice_commands, trigger, custom) {
            return Some(j);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DictationCommand;

    fn cfg(commands: Vec<(&str, &str)>) -> DictationConfig {
        DictationConfig {
            commands: commands
                .into_iter()
                .map(|(n, t)| DictationCommand {
                    name: n.into(),
                    text: t.into(),
                })
                .collect(),
            ..DictationConfig::default()
        }
    }

    fn idx_for(seg: &str, word_lower: &str) -> usize {
        word_tokens(seg)
            .iter()
            .position(|w| w.lower == word_lower)
            .expect("word")
    }

    #[test]
    fn live_interim_typing_applies_minimal_literal_revisions() {
        let mut e = Engine::new(&cfg(vec![]));
        let s = e.on_interim("halo");
        assert_eq!((s.backspaces, s.insert.as_str()), (0, "halo"));
        let s = e.on_interim("halo dunia");
        assert_eq!((s.backspaces, s.insert.as_str()), (0, " dunia"));
        let s = e.on_interim("halo duni");
        assert_eq!((s.backspaces, s.insert.as_str()), (1, ""));
        let s = e.on_interim("halo dunia");
        assert_eq!((s.backspaces, s.insert.as_str()), (0, "a"));
        let s = e.on_interim("helo dunia");
        let removed = "halo dunia".len()
            - "helo dunia"
                .chars()
                .zip("halo dunia".chars())
                .take_while(|(a, b)| a == b)
                .count();
        assert_eq!(s.insert, "elo dunia");
        assert_eq!(s.backspaces, removed);
        assert_eq!(e.typed(), "helo dunia");
    }

    #[test]
    fn final_merges_segments_and_cumulative_finals() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo dunia");
        let s = e.on_final("halo dunia");
        assert!(s.is_empty());
        e.on_interim("apa kabar");
        assert_eq!(e.typed(), "halo dunia apa kabar");
        let s = e.on_final("apa kabar");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "halo dunia apa kabar");
        let s = e.on_final("halo dunia apa kabar semuanya");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, " semuanya");
        assert_eq!(e.typed(), "halo dunia apa kabar semuanya");
    }

    #[test]
    fn standard_command_in_tail_executes_after_stability_without_next_word() {
        // The user-reported bug: "... hilda, hapus 4 kata" waited for another
        // word. Now it executes once the interim is stable for 300 ms.
        let mut e = Engine::new(&cfg(vec![]));
        let base = "Halo halo, perkenalkan nama saya hilda, ";
        e.on_interim(base);
        assert_eq!(e.typed(), base.trim());
        let with_cmd = format!("{base}hapus 2 kata");
        e.on_interim_at(&with_cmd, 1000);
        assert_eq!(e.typed(), base.trim(), "command must be held, not typed");
        assert_eq!(e.holdback(), "hapus 2 kata");
        // Not yet stable.
        assert!(e.tick(1200).is_empty());
        assert_eq!(e.typed(), base.trim());
        // Stable at 300 ms: executes and removes the last 2 words ("saya hilda,").
        let s = e.tick(1300);
        assert_eq!(e.typed(), "Halo halo, perkenalkan nama");
        assert_eq!(s.backspaces, "saya hilda, ".chars().count());
        assert_eq!(s.insert, "");
        // Changing interim before stability resets the timer.
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("satu dua tiga");
        e.on_interim_at("satu dua tiga hapus 1 kata", 100);
        assert!(e.tick(350).is_empty(), "must not fire in under 300 ms");
        // revision before timer resets stable_since:
        e.on_interim_at("satu dua tiga hapus 2 kata", 350);
        assert!(e.tick(600).is_empty());
        let _ = e.tick(650);
        assert_eq!(e.typed(), "satu");
    }

    #[test]
    fn standard_command_mid_utterance_executes_then_continues_literal() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("satu dua hapus 1 kata tiga empat");
        // Literal before the command is typed immediately; the command+rest held.
        assert_eq!(e.typed(), "satu dua");
        assert_eq!(e.holdback(), "hapus 1 kata tiga empat");
        let _ = e.tick(300);
        assert_eq!(e.typed(), "satu tiga empat");
    }

    #[test]
    fn final_executes_commands_immediately_with_punctuation_discarded() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo dunia");
        e.on_final("halo dunia");
        let s = e.on_final("Hapus kata.");
        assert_eq!((s.backspaces, s.insert.as_str()), (6, "")); // " dunia"
        assert_eq!(e.typed(), "halo");
    }

    #[test]
    fn newline_punctuation_and_colon_commands() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_final("halo");
        let s = e.on_final("titik");
        assert_eq!(s.insert, ".");
        let _ = e.on_final("baris baru");
        let _ = e.on_final("apa");
        let _ = e.on_final("tanda tanya");
        let _ = e.on_final("koma");
        let _ = e.on_final("spasi");
        assert_eq!(e.typed(), "halo.\napa?, ");
        let s = e.on_final("titik dua");
        assert!(s.insert.ends_with(":"));
        assert!(e.typed().ends_with("halo.\napa?,:"));
        // "baris" alone is no longer a newline command; it's literal text.
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("baris kedua tabel");
        assert_eq!(e.typed(), "baris kedua tabel");
    }

    #[test]
    fn commands_are_recognized_anywhere_including_inside_sentences() {
        // User chose: all standard commands are recognized anywhere.
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("cara hapus kata");
        // literal "cara" typed, then "hapus kata" removes the last word ("cara").
        assert_eq!(e.typed(), "");
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("satu dua tiga hapus 2 kata empat");
        assert_eq!(e.typed(), "satu empat");
    }

    #[test]
    fn hapus_semua_only_at_end_of_utterance() {
        // Mid-sentence "hapus semua" is literal text (dangerous when global).
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("tolong hapus semua file di folder");
        assert_eq!(e.typed(), "tolong hapus semua file di folder");
        // At the end it clears everything.
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("halo dunia");
        let s = e.on_final("hapus semua");
        assert_eq!(s.backspaces, "halo dunia".chars().count());
        assert_eq!(e.typed(), "");
        // Interim tail: after stability clears the screen.
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo dunia");
        e.on_final("halo dunia");
        e.on_interim_at("hapus semua", 100);
        assert_eq!(e.typed(), "halo dunia");
        let _ = e.tick(400);
        assert_eq!(e.typed(), "");
    }

    #[test]
    fn custom_command_with_trailing_period_is_replaced_anywhere() {
        // The user-reported bug: "email saya adalah ketik gmail." typed literally
        // because of the period. Now matched and the period is discarded.
        let c = cfg(vec![
            ("gmail", "nama@gmail.com"),
            ("email kantor", "k@k.id"),
        ]);
        let mut e = Engine::new(&c);
        e.on_interim_at("email saya adalah ketik gmail.", 100);
        assert_eq!(e.typed(), "email saya adalah");
        assert_eq!(e.holdback(), "ketik gmail.");
        let _ = e.tick(400);
        assert_eq!(e.typed(), "email saya adalah nama@gmail.com");
        // Final with punctuation does not retype anything.
        let s = e.on_final("email saya adalah ketik gmail.");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "email saya adalah nama@gmail.com");
        // Mid sentence with following words.
        let mut e = Engine::new(&c);
        let _ = e.on_final("tolong ketik email kantor sekarang");
        assert_eq!(e.typed(), "tolong k@k.id sekarang");
        // Custom command directly at end with period via final.
        let mut e = Engine::new(&c);
        let _ = e.on_final("perkenalkan nama saya adalah ketik gmail.");
        assert_eq!(e.typed(), "perkenalkan nama saya adalah nama@gmail.com");
        // Multi-line output.
        let c2 = cfg(vec![("tanda tangan", "Salam,\nXyrion")]);
        let mut e = Engine::new(&c2);
        let _ = e.on_final("ketik tanda tangan");
        assert_eq!(e.typed(), "Salam,\nXyrion");
    }

    #[test]
    fn custom_command_requires_complete_name_and_releases_literal_otherwise() {
        let c = cfg(vec![("email kantor", "nama@kantor.id")]);
        let mut e = Engine::new(&c);
        e.on_interim_at("tolong ketik", 0);
        assert_eq!(e.typed(), "tolong");
        assert_eq!(e.holdback(), "ketik");
        e.on_interim_at("tolong ketik email", 50);
        assert_eq!(e.holdback(), "ketik email");
        assert_eq!(e.typed(), "tolong");
        e.on_interim_at("tolong ketik email kantor", 100);
        assert_eq!(e.typed(), "tolong");
        let _ = e.tick(400);
        assert_eq!(e.typed(), "tolong nama@kantor.id");
        // Diverging word releases the literal text (and removes held trigger).
        let mut e = Engine::new(&c);
        e.on_interim_at("tolong ketik sesuatu", 0);
        assert_eq!(e.typed(), "tolong ketik sesuatu");
    }

    #[test]
    fn perbaiki_kata_replaces_last_word_with_next_word() {
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("kirim ke gmail");
        assert_eq!(e.typed(), "kirim ke gmail");
        // Final form.
        let _ = e.on_final("perbaiki kata email");
        assert_eq!(e.typed(), "kirim ke email");
        // Interim form after stability.
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("kirim ke gmail");
        e.on_interim_at("perbaiki kata email.", 100);
        assert_eq!(e.typed(), "kirim ke gmail");
        assert_eq!(e.holdback(), "perbaiki kata email.");
        let _ = e.tick(400);
        assert_eq!(e.typed(), "kirim ke email");
        // "koreksi kata" alias, and incomplete "perbaiki" is held as candidate.
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("satu salah");
        e.on_interim_at("koreksi", 0);
        assert_eq!(e.typed(), "satu salah");
        assert_eq!(e.holdback(), "koreksi");
        e.on_interim_at("koreksi kata benar", 50);
        let _ = e.tick(360);
        assert_eq!(e.typed(), "satu benar");
    }

    #[test]
    fn anti_jump_guard_holds_literal_jump_until_stable() {
        let mut e = Engine::new(&cfg(vec![]));
        let long = "satu dua tiga empat lima enam tujuh delapan sembilan sepuluh sebelas dua belas tiga belas empat belas lima belas enambelas tujuhbelas delapanbelas sembilanbelas duapuluh";
        e.on_interim(long);
        assert_eq!(e.typed(), long);
        let short = "kalimat baru";
        let s = e.on_interim_at(short, 0);
        assert!(s.is_empty(), "suspicious jump must be held first: {s:?}");
        assert_eq!(e.typed(), long);
        // Stable for 300 ms: accept the revision (no next word needed).
        let s = e.tick(300);
        assert_eq!(s.backspaces, long.chars().count());
        assert_eq!(s.insert, "kalimat baru");
        assert_eq!(e.typed(), short);
        // Empty interim never wipes the screen.
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo");
        let s = e.on_interim("");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "halo");
    }

    #[test]
    fn executed_command_is_locked_and_following_text_continues() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("satu dua tiga");
        let _ = e.on_final("satu dua tiga");
        e.on_interim_at("satu dua tiga hapus 1 kata", 100);
        let _ = e.tick(400);
        assert_eq!(e.typed(), "satu dua");
        // Google appends more words after the executed command.
        e.on_interim_at("satu dua tiga hapus 1 kata empat", 500);
        assert_eq!(e.typed(), "satu dua empat");
        let _ = e.on_final("satu dua tiga hapus 1 kata empat");
        assert_eq!(e.typed(), "satu dua empat");
    }

    #[test]
    fn flush_commits_held_command_or_text() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo");
        e.on_final("halo");
        e.on_interim("hapus kata");
        assert_eq!(e.typed(), "halo");
        let s = e.flush();
        assert_eq!(s.backspaces, 4);
        assert_eq!(s.insert, "");
        assert_eq!(e.typed(), "");
        let c = cfg(vec![("email kantor", "nama@kantor.id")]);
        let mut e = Engine::new(&c);
        e.on_interim("tolong ketik");
        assert_eq!(e.typed(), "tolong");
        let _ = e.flush();
        // "tolong" typed; held "ketik" was an incomplete candidate -> released.
        assert!(e.typed().starts_with("tolong"));
    }

    #[test]
    fn voice_commands_disabled_types_commands_literally() {
        let mut c = cfg(vec![]);
        c.voice_commands = false;
        let mut e = Engine::new(&c);
        let s = e.on_interim("hapus kata");
        assert_eq!(s.insert, "hapus kata");
        assert_eq!(e.holdback(), "");
    }

    #[test]
    fn punctuation_commands_do_not_leave_stray_chars() {
        let mut e = Engine::new(&cfg(vec![]));
        let _ = e.on_final("halo");
        let _ = e.on_final("titik dua");
        assert_eq!(e.typed(), "halo:");
        let _ = e.on_final("titik koma");
        assert_eq!(e.typed(), "halo:;");
    }
}
