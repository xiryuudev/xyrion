//! Pure dictation engine (no IO): turns the Live STT stream (finalized
//! segments + the current speculative interim) into a rendered text, processes
//! standard and custom voice edit commands, and produces minimal typing diffs
//! for the focused application with an anti-jump guard.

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
}

/// Anti-jump guard thresholds.
const MAX_JUMP_BACKSPACES: usize = 80;
const MAX_STEP_BACKSPACES: usize = 240;

/// Pure engine state for one dictation session.
pub struct Engine {
    trigger: String,
    voice_commands: bool,
    /// (lowercase name, replacement text)
    custom: Vec<(String, String)>,
    /// Raw finalized segments from the Live stream.
    finals: Vec<String>,
    /// Current speculative interim segment (raw).
    interim: String,
    /// Text already typed into the focused app.
    typed: String,
    /// Visible preview (base + interim minus holdback).
    preview: String,
    /// Candidate command tail currently held back (not yet typed).
    holdback: String,
    /// Pending suspicious jump: target text awaiting a confirming update.
    pending_guard: Option<String>,
    /// A finalized segment explicitly deleted everything (`hapus semua`).
    explicit_clear: bool,
}

impl Engine {
    pub fn new(cfg: &DictationConfig) -> Self {
        let mut custom: Vec<(String, String)> = cfg
            .commands
            .iter()
            .map(|c| (c.name.trim().to_ascii_lowercase(), c.text.clone()))
            .filter(|(n, t)| !n.is_empty() && !t.is_empty())
            .collect();
        custom.sort();
        custom.dedup();
        Self {
            trigger: cfg.trigger.trim().to_ascii_lowercase(),
            voice_commands: cfg.voice_commands,
            custom,
            finals: Vec::new(),
            interim: String::new(),
            typed: String::new(),
            preview: String::new(),
            holdback: String::new(),
            pending_guard: None,
            explicit_clear: false,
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

    /// Currently held-back candidate command (not yet typed).
    pub fn holdback(&self) -> &str {
        &self.holdback
    }

    /// Feed a speculative interim update for the current segment.
    pub fn on_interim(&mut self, text: &str) -> TypeStep {
        self.interim = text.trim().to_string();
        self.recompute()
    }

    /// Feed a finalized segment from the Live stream. Cumulative finals (the
    /// server repeats everything committed so far) replace earlier segments.
    pub fn on_final(&mut self, segment: &str) -> TypeStep {
        let seg = segment.trim().to_string();
        self.interim.clear();
        if seg.is_empty() {
            return self.recompute();
        }
        let joined = self.finals.join(" ");
        let lj = normalize_text(&joined);
        let ls = normalize_text(&seg);
        if !lj.is_empty() && ls.starts_with(&lj) {
            self.finals = vec![seg];
        } else {
            self.finals.push(seg);
        }
        self.recompute()
    }

    /// End of session: commit the interim segment, ignore holdback and apply
    /// the final text (executes an exact trailing command if it was held).
    pub fn flush(&mut self) -> TypeStep {
        if !self.interim.is_empty() {
            let seg = std::mem::take(&mut self.interim);
            self.finals.push(seg);
        }
        let target = self.replay();
        self.preview = target.clone();
        self.holdback.clear();
        self.pending_guard = None;
        self.diff_to(target)
    }

    fn recompute(&mut self) -> TypeStep {
        let base = self.replay();
        let (visible_interim, hold) = self.render_interim(&self.interim);
        let target = join_text(&base, &visible_interim);
        self.preview = target.clone();
        self.holdback = hold;
        self.apply_target(target)
    }

    /// Replay committed finals: whole-segment standard commands execute, custom
    /// `<trigger> <name>` phrases are replaced anywhere.
    fn replay(&mut self) -> String {
        let mut out = String::new();
        self.explicit_clear = false;
        let finals = self.finals.clone();
        for seg in &finals {
            let norm = normalize_command(seg);
            if self.voice_commands {
                if let Some(cmd) = parse_standard(&norm) {
                    if matches!(cmd, StdCommand::DeleteAll) {
                        self.explicit_clear = true;
                    }
                    apply_std(&mut out, &cmd);
                    continue;
                }
            }
            let rendered = self.apply_custom(seg.trim());
            out = join_text(&out, &rendered);
        }
        out
    }

    /// Render the interim segment: an exact/partial standard command is held
    /// back entirely; otherwise custom replacements apply and an incomplete
    /// custom trigger at the tail is held back.
    fn render_interim(&self, interim: &str) -> (String, String) {
        let raw = interim.trim();
        if raw.is_empty() {
            return (String::new(), String::new());
        }
        if self.voice_commands {
            let norm = normalize_command(raw);
            if parse_standard(&norm).is_some() || is_standard_prefix(&norm) {
                return (String::new(), raw.to_string());
            }
        }
        let replaced = self.apply_custom(raw);
        if let Some((visible, hold)) = self.split_custom_holdback(&replaced) {
            return (visible, hold);
        }
        (replaced, String::new())
    }

    /// Replace every complete `<trigger> <name>` occurrence (word-bounded)
    /// anywhere in the text with its configured replacement.
    fn apply_custom(&self, text: &str) -> String {
        if self.trigger.is_empty() || self.custom.is_empty() {
            return text.to_string();
        }
        let lower = text.to_ascii_lowercase();
        let words = word_spans(&lower);
        let mut out = String::new();
        let mut last = 0usize;
        let mut i = 0usize;
        while i < words.len() {
            if &lower[words[i].0..words[i].1] != self.trigger {
                i += 1;
                continue;
            }
            let mut best: Option<(usize, &str)> = None;
            for (name, replacement) in &self.custom {
                let nw: Vec<&str> = name.split_whitespace().collect();
                if nw.is_empty() {
                    continue;
                }
                let end_idx = i + 1 + nw.len();
                if end_idx > words.len() {
                    continue;
                }
                let ok = nw
                    .iter()
                    .enumerate()
                    .all(|(k, w)| &lower[words[i + 1 + k].0..words[i + 1 + k].1] == *w);
                if ok {
                    let end_byte = words[end_idx - 1].1;
                    if best.map(|(e, _)| end_byte > e).unwrap_or(true) {
                        best = Some((end_byte, replacement.as_str()));
                    }
                }
            }
            if let Some((end_byte, replacement)) = best {
                out.push_str(&text[last..words[i].0]);
                out.push_str(replacement);
                last = end_byte;
                while i < words.len() && words[i].0 < end_byte {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        out.push_str(&text[last..]);
        out
    }

    /// Split a trailing word sequence that could still become a custom command
    /// (`trigger` alone, or `trigger` + prefix of a command name) so it is not
    /// typed as literal text yet.
    fn split_custom_holdback(&self, text: &str) -> Option<(String, String)> {
        if self.trigger.is_empty() || self.custom.is_empty() {
            return None;
        }
        let lower = text.to_ascii_lowercase();
        let words = word_spans(&lower);
        if words.is_empty() {
            return None;
        }
        let max_tail = words.len().min(8);
        for n in (1..=max_tail).rev() {
            let start = words[words.len() - n].0;
            let tail = lower[start..].trim();
            if self.is_trigger_prefix(tail) {
                let visible = text[..start].trim_end().to_string();
                return Some((visible, text[start..].trim().to_string()));
            }
        }
        None
    }

    fn is_trigger_prefix(&self, tail: &str) -> bool {
        let t = tail.trim();
        if t.is_empty() {
            return false;
        }
        if self.trigger.starts_with(t) || self.trigger == t {
            return true;
        }
        if let Some(rest) = t.strip_prefix(&self.trigger) {
            if let Some(rest) = rest.strip_prefix(' ') {
                if rest.is_empty() {
                    return true;
                }
                return self
                    .custom
                    .iter()
                    .any(|(name, _)| name.starts_with(rest) || rest.starts_with(name.as_str()));
            }
        }
        false
    }

    /// Apply the anti-jump guard and produce the typing diff to `target`.
    fn apply_target(&mut self, target: String) -> TypeStep {
        if target.is_empty() {
            if self.explicit_clear {
                // Deliberate `hapus semua` on a finalized segment: clear all.
                self.explicit_clear = false;
                self.pending_guard = None;
                return self.diff_to(String::new());
            }
            // Never wipe the screen because the interim momentarily went empty.
            return TypeStep::default();
        }
        if target == self.typed {
            self.pending_guard = None;
            return TypeStep::default();
        }
        let common = common_prefix_bytes(&self.typed, &target);
        let backspaces = self.typed[common..].chars().count();
        let removed = &self.typed[common..];
        let suspicious = backspaces > MAX_JUMP_BACKSPACES || count_sentence_ends(removed) >= 2;
        if suspicious && backspaces > MAX_STEP_BACKSPACES {
            // Extreme rewrite: always hold, even if stable.
            return TypeStep::default();
        }
        if suspicious {
            if self.pending_guard.as_deref() != Some(target.as_str()) {
                self.pending_guard = Some(target);
                return TypeStep::default();
            }
            // Same suspicious target repeated: stable, accept the revision.
        }
        self.pending_guard = None;
        self.diff_to(target)
    }

    fn diff_to(&mut self, target: String) -> TypeStep {
        if target == self.typed {
            return TypeStep::default();
        }
        let common = common_prefix_bytes(&self.typed, &target);
        let backspaces = self.typed[common..].chars().count();
        let insert = target[common..].to_string();
        self.typed = target;
        TypeStep { backspaces, insert }
    }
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

fn word_spans(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (i, ch) in s.char_indices() {
        if ch.is_whitespace() {
            if let Some(st) = start.take() {
                out.push((st, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push((st, s.len()));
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
    if a.is_empty() {
        return b.trim_start_matches(' ').to_string();
    }
    let a = a.trim_end_matches(' ');
    let b = b.trim_start_matches(' ');
    if a.ends_with('\n') || b.starts_with('\n') {
        return format!("{a}{b}");
    }
    if b.starts_with(|c: char| matches!(c, '.' | ',' | '?' | '!' | ';' | ':')) {
        return format!("{a}{b}");
    }
    format!("{a} {b}")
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

/// Parse an exact standard command (already normalized via `normalize_command`).
pub fn parse_standard(norm: &str) -> Option<StdCommand> {
    match norm {
        "hapus kata" | "hapus satu kata" | "backspace" | "back space" | "delete word"
        | "delete last word" => return Some(StdCommand::BackspaceWords(1)),
        "hapus kalimat" | "hapus satu kalimat" | "delete sentence" => {
            return Some(StdCommand::DeleteSentence)
        }
        "hapus semua" | "hapus semua teks" | "hapus semua kata" | "hapus semua isi"
        | "clear all" | "delete all" => return Some(StdCommand::DeleteAll),
        "baris baru" | "baris" | "enter" | "new line" | "newline" => {
            return Some(StdCommand::Newline)
        }
        "titik" | "dot" | "period" => return Some(StdCommand::InsertPunct(".")),
        "koma" | "comma" => return Some(StdCommand::InsertPunct(",")),
        "tanda tanya" | "question mark" => return Some(StdCommand::InsertPunct("?")),
        "tanda seru" | "exclamation mark" => return Some(StdCommand::InsertPunct("!")),
        "spasi" | "space" => return Some(StdCommand::InsertPunct(" ")),
        _ => {}
    }
    let parts: Vec<&str> = norm.split_whitespace().collect();
    if parts.len() >= 2 && (parts[0] == "hapus" || parts[0] == "delete") {
        let rest = parts[1..].join(" ");
        // "hapus 2 kata" / "delete 2 words": strip trailing kata/words.
        let rest_no_unit = if matches!(parts.last(), Some(&"kata") | Some(&"words") | Some(&"word"))
        {
            parts[1..parts.len() - 1].join(" ")
        } else {
            rest.clone()
        };
        if let Some(n) = word_number(&rest_no_unit) {
            return Some(StdCommand::BackspaceWords(n));
        }
    }
    None
}

fn standard_candidates() -> Vec<String> {
    let mut v: Vec<String> = vec![
        "hapus",
        "hapus kata",
        "hapus satu kata",
        "hapus kalimat",
        "hapus satu kalimat",
        "hapus semua",
        "hapus semua teks",
        "hapus semua kata",
        "hapus semua isi",
        "backspace",
        "back space",
        "delete word",
        "delete last word",
        "delete sentence",
        "clear all",
        "delete all",
        "baris baru",
        "baris",
        "enter",
        "new line",
        "newline",
        "titik",
        "dot",
        "period",
        "koma",
        "comma",
        "tanda tanya",
        "question mark",
        "tanda seru",
        "exclamation mark",
        "spasi",
        "space",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let nums = [
        "1",
        "2",
        "3",
        "4",
        "5",
        "6",
        "7",
        "8",
        "9",
        "10",
        "11",
        "12",
        "13",
        "14",
        "15",
        "16",
        "17",
        "18",
        "19",
        "20",
        "satu",
        "dua",
        "tiga",
        "empat",
        "lima",
        "enam",
        "tujuh",
        "delapan",
        "sembilan",
        "sepuluh",
        "sebelas",
        "dua belas",
        "tiga belas",
        "empat belas",
        "lima belas",
        "enam belas",
        "tujuh belas",
        "delapan belas",
        "sembilan belas",
        "dua puluh",
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
        "twenty",
    ];
    for n in nums {
        v.push(format!("hapus {n}"));
        v.push(format!("hapus {n} kata"));
        v.push(format!("delete {n} words"));
    }
    v
}

/// True when `norm` is a non-empty strict prefix of a standard command.
fn is_standard_prefix(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    standard_candidates()
        .iter()
        .any(|c| c.as_str() != norm && c.starts_with(norm))
}

fn apply_std(out: &mut String, cmd: &StdCommand) {
    match cmd {
        StdCommand::BackspaceWords(n) => {
            let trimmed = out.trim_end();
            let mut end = trimmed.len();
            for _ in 0..*n {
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
    }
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

    #[test]
    fn live_interim_typing_types_and_applies_minimal_revision_diff() {
        let mut e = Engine::new(&cfg(vec![]));
        let s = e.on_interim("halo");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, "halo");
        assert_eq!(e.typed(), "halo");
        let s = e.on_interim("halo dunia");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, " dunia");
        let s = e.on_interim("halo duni");
        assert_eq!(s.backspaces, 1);
        assert_eq!(s.insert, "");
        let s = e.on_interim("halo dunia");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, "a");
        // Change at the start: backspace everything after the common prefix.
        let s = e.on_interim("helo dunia");
        assert_eq!(s.backspaces, 9);
        assert_eq!(s.insert, "elo dunia");
        assert_eq!(e.typed(), "helo dunia");
    }

    #[test]
    fn final_merges_segments_and_cumulative_finals() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo dunia");
        let s = e.on_final("halo dunia");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "halo dunia");
        let s = e.on_interim("apa kabar");
        assert_eq!(s.insert, " apa kabar");
        let s = e.on_final("apa kabar");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "halo dunia apa kabar");
        // Cumulative final repeats the whole committed text (same casing).
        let s = e.on_final("halo dunia apa kabar semuanya");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, " semuanya");
        assert_eq!(e.typed(), "halo dunia apa kabar semuanya");
    }

    #[test]
    fn standard_commands_apply_on_final() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo dunia");
        e.on_final("halo dunia");
        let s = e.on_interim("hapus kata");
        assert!(s.is_empty(), "command candidate must be held: {s:?}");
        assert_eq!(e.holdback(), "hapus kata");
        assert_eq!(e.typed(), "halo dunia");
        let s = e.on_final("Hapus kata.");
        assert_eq!(s.backspaces, 6);
        assert_eq!(s.insert, "");
        assert_eq!(e.typed(), "halo");
        e.on_interim("halo lagi");
        e.on_final("halo lagi");
        assert_eq!(e.typed(), "halo halo lagi");
        let s = e.on_interim("hapus semua");
        assert!(s.is_empty());
        let _ = e.on_final("hapus semua.");
        assert_eq!(e.typed(), "");
    }

    #[test]
    fn newline_and_punctuation_commands() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo");
        e.on_final("halo");
        let s = e.on_final("titik");
        assert_eq!(s.insert, ".");
        assert_eq!(e.typed(), "halo.");
        let s = e.on_final("baris baru");
        assert_eq!(s.insert, "\n");
        assert_eq!(e.typed(), "halo.\n");
        e.on_interim("apa");
        e.on_final("apa");
        let s = e.on_final("tanda tanya");
        assert_eq!(s.insert, "?");
        assert_eq!(e.typed(), "halo.\napa?");
        let _ = e.on_final("koma");
        assert_eq!(e.typed(), "halo.\napa?,");
        let s = e.on_final("spasi");
        assert_eq!(s.insert, " ");
        assert_eq!(e.typed(), "halo.\napa?, ");
    }

    #[test]
    fn commands_only_when_standalone_not_inside_sentence() {
        let mut e = Engine::new(&cfg(vec![]));
        let s = e.on_interim("cara hapus kata");
        assert_eq!(s.backspaces, 0);
        assert_eq!(s.insert, "cara hapus kata");
        assert_eq!(e.typed(), "cara hapus kata");
        let s = e.on_final("cara hapus kata");
        assert!(s.is_empty());
        assert_eq!(e.typed(), "cara hapus kata");
        // Held prefix releases as normal text once it stops looking like a command.
        let mut e = Engine::new(&cfg(vec![]));
        let s = e.on_interim("hapus");
        assert!(s.is_empty());
        let s = e.on_interim("hapus aja");
        assert_eq!(s.insert, "hapus aja");
        assert_eq!(e.holdback(), "");
    }

    #[test]
    fn hapus_n_kata_removes_n_words() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("satu dua tiga empat");
        e.on_final("satu dua tiga empat");
        let s = e.on_final("hapus 2 kata");
        assert_eq!(s.backspaces, 11);
        assert_eq!(e.typed(), "satu dua");
        e.on_interim("lima");
        e.on_final("lima");
        assert_eq!(e.typed(), "satu dua lima");
        let s = e.on_final("hapus dua kata");
        assert_eq!(s.backspaces, 9);
        assert_eq!(e.typed(), "satu");
    }

    #[test]
    fn custom_commands_are_replaced_anywhere_with_trigger() {
        let c = cfg(vec![
            ("email kantor", "nama@kantor.id"),
            ("tanda tangan", "Salam,\nXyrion"),
        ]);
        let mut e = Engine::new(&c);
        let s = e.on_interim("tolong ketik email kantor sekarang");
        assert_eq!(s.insert, "tolong nama@kantor.id sekarang");
        assert_eq!(e.typed(), "tolong nama@kantor.id sekarang");
        let s = e.on_final("tolong ketik email kantor sekarang");
        assert!(s.is_empty());
        // Multi-line output.
        e.on_final("ketik tanda tangan");
        assert_eq!(e.typed(), "tolong nama@kantor.id sekarang Salam,\nXyrion");
    }

    #[test]
    fn custom_trigger_candidates_are_held_until_clear() {
        let c = cfg(vec![("email kantor", "nama@kantor.id")]);
        let mut e = Engine::new(&c);
        let s = e.on_interim("tolong ketik");
        assert_eq!(s.insert, "tolong");
        assert_eq!(e.holdback(), "ketik");
        let s = e.on_interim("tolong ketik email");
        assert!(s.is_empty(), "should stay held: {s:?}");
        assert_eq!(e.holdback(), "ketik email");
        let s = e.on_interim("tolong ketik email kantor");
        assert_eq!(s.insert, " nama@kantor.id");
        assert_eq!(e.holdback(), "");
        // Diverging word releases the literal text.
        let mut e = Engine::new(&c);
        let s = e.on_interim("ketik sesuatu");
        assert_eq!(s.insert, "ketik sesuatu");
    }

    #[test]
    fn anti_jump_guard_holds_once_then_accepts_stable_revision() {
        let mut e = Engine::new(&cfg(vec![]));
        let long = "satu dua tiga empat lima enam tujuh delapan sembilan sepuluh sebelas dua belas tiga belas empat belas lima belas enambelas tujuhbelas delapanbelas sembilanbelas duapuluh";
        e.on_interim(long);
        assert_eq!(e.typed(), long);
        let short = "kalimat baru";
        let s = e.on_interim(short);
        assert!(s.is_empty(), "suspicious jump must be held first: {s:?}");
        assert_eq!(e.typed(), long);
        let s = e.on_interim(short);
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
    fn flush_commits_held_command_or_text() {
        let mut e = Engine::new(&cfg(vec![]));
        e.on_interim("halo");
        e.on_final("halo");
        e.on_interim("hapus kata");
        assert!(e.typed() == "halo");
        let s = e.flush();
        assert_eq!(s.backspaces, 4);
        assert_eq!(s.insert, "");
        assert_eq!(e.typed(), "");
        // A held trigger candidate that is not a command is typed literally.
        let c = cfg(vec![("email kantor", "nama@kantor.id")]);
        let mut e = Engine::new(&c);
        e.on_interim("tolong ketik");
        assert_eq!(e.typed(), "tolong");
        let s = e.flush();
        assert_eq!(s.insert, " ketik");
        assert_eq!(e.typed(), "tolong ketik");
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
}
