//! User-facing input tools: `minta_input` (multi-field form) and `tanya_user`
//! (choice/opinion questions with recommendations + free-form "Lainnya").
//!
//! Both tools pause the turn until the UI resolves the pending `InputRequest`
//! (dashboard: panel above the composer; compact mode: separate floating
//! window), then return the answers to the LLM as JSON. Password fields are
//! masked in the UI and redacted from Activity details / tool-errors.log; the
//! actual values are returned only in the tool result so the assistant can use
//! them for the requested action.

use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::backend::{truncate_exact, Worker};
use crate::config::Config;
use crate::i18n::Lang;
use crate::state::{
    ActivityKind, AssistantState, ChatRole, FormValue, InputAnswers, InputFieldKind,
    InputFieldSpec, InputKind, InputRequest, InputResponse, QuestionOption, QuestionSpec,
};

const MAX_FIELDS: usize = 20;
const MAX_QUESTIONS: usize = 10;
const MAX_OPTIONS: usize = 12;
const MAX_TITLE: usize = 120;
const MAX_DESC: usize = 500;
const MAX_FIELD_ID: usize = 40;
const MAX_LABEL: usize = 80;
const MAX_PLACEHOLDER: usize = 120;
const MAX_HELP: usize = 240;
const MAX_OPTION_DESC: usize = 200;
const MAX_QUESTION: usize = 500;
const MAX_HEADER: usize = 60;
const MAX_DEFAULT: usize = 200;
const MAX_SUBMIT_LABEL: usize = 40;

fn clamp_chars(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn raw_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn trimmed_string(obj: &Map<String, Value>, key: &str) -> Option<String> {
    raw_string(obj, key).map(|s| s.trim().to_string())
}

fn bool_or(obj: &Map<String, Value>, key: &str, default: bool) -> bool {
    obj.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_FIELD_ID
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Parse and validate the `minta_input` tool arguments into an `InputRequest`.
pub(crate) fn parse_minta_input(args: &Value) -> Result<InputRequest, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "argumen harus berupa objek JSON".to_string())?;
    let title = trimmed_string(obj, "title").unwrap_or_default();
    if title.is_empty() {
        return Err("`title` wajib diisi (judul singkat form).".into());
    }
    let description = trimmed_string(obj, "description").unwrap_or_default();
    let submit_label = trimmed_string(obj, "submit_label").unwrap_or_default();
    let fields_arr = obj
        .get("fields")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "`fields` wajib berupa array (minimal 1 field).".to_string())?;
    if fields_arr.is_empty() {
        return Err("`fields` minimal berisi 1 field.".into());
    }
    if fields_arr.len() > MAX_FIELDS {
        return Err(format!(
            "`fields` maksimal {MAX_FIELDS} field (diberikan {}).",
            fields_arr.len()
        ));
    }

    let mut fields: Vec<InputFieldSpec> = Vec::with_capacity(fields_arr.len());
    for (idx, raw) in fields_arr.iter().enumerate() {
        let f = raw.as_object().ok_or_else(|| {
            format!("fields[{idx}] harus berupa objek {{\"id\",\"label\",\"type\",...}}.")
        })?;
        let id = trimmed_string(f, "id").unwrap_or_default();
        if id.is_empty() {
            return Err(format!("fields[{idx}].id wajib diisi."));
        }
        if !valid_id(&id) {
            return Err(format!(
                "fields[{idx}].id '{id}' tidak valid; gunakan huruf/angka/underscore/dash (maks {MAX_FIELD_ID} karakter)."
            ));
        }
        if fields.iter().any(|x| x.id == id) {
            return Err(format!(
                "fields[{idx}].id '{id}' duplikat; setiap field harus punya id unik."
            ));
        }
        let label = trimmed_string(f, "label").unwrap_or_default();
        if label.is_empty() {
            return Err(format!(
                "fields[{idx}].label wajib diisi (label yang dilihat user)."
            ));
        }
        let type_raw = trimmed_string(f, "type").unwrap_or_else(|| "text".into());
        let kind = match type_raw.to_ascii_lowercase().as_str() {
            "text" | "string" | "teks" => InputFieldKind::Text,
            "password" | "secret" | "sandi" => InputFieldKind::Password,
            "textarea" | "multiline" | "text_area" => InputFieldKind::Textarea,
            "number" | "angka" | "numeric" => InputFieldKind::Number,
            "select" | "choice" | "dropdown" | "pilihan" => InputFieldKind::Select,
            "checkbox" | "bool" | "boolean" | "centang" => InputFieldKind::Checkbox,
            other => {
                return Err(format!(
                    "fields[{idx}].type '{other}' tidak dikenal; pakai text|password|textarea|number|select|checkbox."
                ))
            }
        };
        let mut options: Vec<String> = Vec::new();
        if let Some(opts) = f.get("options") {
            if kind == InputFieldKind::Select {
                let arr = opts.as_array().ok_or_else(|| {
                    format!("fields[{idx}].options harus berupa array string untuk type=select.")
                })?;
                for (oi, o) in arr.iter().enumerate() {
                    let s = o.as_str().map(|s| s.trim()).unwrap_or("");
                    if s.is_empty() {
                        return Err(format!(
                            "fields[{idx}].options[{oi}] kosong; isi teks opsi."
                        ));
                    }
                    if options.iter().any(|x| x == s) {
                        return Err(format!("fields[{idx}].options[{oi}] '{s}' duplikat."));
                    }
                    options.push(clamp_chars(s, MAX_LABEL));
                }
                if options.is_empty() {
                    return Err(format!(
                        "fields[{idx}].options wajib berisi minimal 1 opsi untuk type=select."
                    ));
                }
            }
        }
        if kind == InputFieldKind::Select && options.is_empty() {
            return Err(format!(
                "fields[{idx}].options wajib berisi minimal 1 opsi untuk type=select."
            ));
        }
        let default = trimmed_string(f, "default").unwrap_or_default();
        let default = if default.is_empty() {
            String::new()
        } else if kind == InputFieldKind::Select {
            let hit = options.iter().find(|o| {
                o.as_str() == default.as_str() || **o == clamp_chars(&default, MAX_LABEL)
            });
            match hit {
                Some(v) => v.clone(),
                None => {
                    return Err(format!(
                        "fields[{idx}].default '{default}' harus salah satu dari options."
                    ))
                }
            }
        } else if kind == InputFieldKind::Checkbox {
            default
        } else {
            clamp_chars(&default, MAX_DEFAULT)
        };
        let required = bool_or(f, "required", true);
        fields.push(InputFieldSpec {
            id,
            label: clamp_chars(&label, MAX_LABEL),
            kind,
            placeholder: clamp_chars(
                &trimmed_string(f, "placeholder").unwrap_or_default(),
                MAX_PLACEHOLDER,
            ),
            help: clamp_chars(&trimmed_string(f, "help").unwrap_or_default(), MAX_HELP),
            required,
            options,
            default,
        });
    }

    Ok(InputRequest {
        id: 0,
        title: clamp_chars(&title, MAX_TITLE),
        description: clamp_chars(&description, MAX_DESC),
        kind: InputKind::Form { fields },
        submit_label: clamp_chars(&submit_label, MAX_SUBMIT_LABEL),
    })
}

/// Parse and validate the `tanya_user` tool arguments into an `InputRequest`.
pub(crate) fn parse_tanya_user(args: &Value) -> Result<InputRequest, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "argumen harus berupa objek JSON".to_string())?;
    let title = trimmed_string(obj, "title")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Pertanyaan".into());
    let description = trimmed_string(obj, "description").unwrap_or_default();
    let submit_label = trimmed_string(obj, "submit_label").unwrap_or_default();
    let questions_arr = obj
        .get("questions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "`questions` wajib berupa array (minimal 1 pertanyaan).".to_string())?;
    if questions_arr.is_empty() {
        return Err("`questions` minimal berisi 1 pertanyaan.".into());
    }
    if questions_arr.len() > MAX_QUESTIONS {
        return Err(format!(
            "`questions` maksimal {MAX_QUESTIONS} pertanyaan (diberikan {}).",
            questions_arr.len()
        ));
    }

    let mut questions: Vec<QuestionSpec> = Vec::with_capacity(questions_arr.len());
    for (idx, raw) in questions_arr.iter().enumerate() {
        let q = raw.as_object().ok_or_else(|| {
            format!("questions[{idx}] harus berupa objek {{\"question\",\"options\",...}}.")
        })?;
        let question = trimmed_string(q, "question").unwrap_or_default();
        if question.is_empty() {
            return Err(format!("questions[{idx}].question wajib diisi."));
        }
        let mut id = trimmed_string(q, "id").unwrap_or_default();
        if id.is_empty() {
            id = format!("q{}", idx + 1);
        }
        if !valid_id(&id) {
            return Err(format!(
                "questions[{idx}].id '{id}' tidak valid; gunakan huruf/angka/underscore/dash (maks {MAX_FIELD_ID} karakter)."
            ));
        }
        if questions.iter().any(|x| x.id == id) {
            return Err(format!(
                "questions[{idx}].id '{id}' duplikat; setiap pertanyaan harus punya id unik."
            ));
        }
        let header = trimmed_string(q, "header").unwrap_or_default();
        let multi_select = bool_or(q, "multi_select", false);
        let allow_custom = bool_or(q, "allow_custom", true);
        let required = bool_or(q, "required", true);
        let mut options: Vec<QuestionOption> = Vec::new();
        if let Some(opts_val) = q.get("options") {
            if !opts_val.is_null() {
                let arr = opts_val
                    .as_array()
                    .ok_or_else(|| format!("questions[{idx}].options harus berupa array."))?;
                if arr.len() > MAX_OPTIONS {
                    return Err(format!(
                        "questions[{idx}].options maksimal {MAX_OPTIONS} opsi (diberikan {}).",
                        arr.len()
                    ));
                }
                for (oi, o) in arr.iter().enumerate() {
                    let (label, description, recommended) = if let Some(s) = o.as_str() {
                        (s.trim().to_string(), String::new(), false)
                    } else if let Some(oo) = o.as_object() {
                        let label = trimmed_string(oo, "label").unwrap_or_default();
                        let desc = trimmed_string(oo, "description").unwrap_or_default();
                        let rec = bool_or(oo, "recommended", false);
                        (label, desc, rec)
                    } else {
                        return Err(format!(
                            "questions[{idx}].options[{oi}] harus berupa objek {{\"label\",\"description\",\"recommended\"}} atau string."
                        ));
                    };
                    if label.is_empty() {
                        return Err(format!("questions[{idx}].options[{oi}].label wajib diisi."));
                    }
                    let label = clamp_chars(&label, MAX_LABEL);
                    if options.iter().any(|x| x.label == label) {
                        return Err(format!(
                            "questions[{idx}].options[{oi}] '{label}' duplikat; label opsi harus unik."
                        ));
                    }
                    options.push(QuestionOption {
                        label,
                        description: clamp_chars(&description, MAX_OPTION_DESC),
                        recommended,
                    });
                }
            }
        }
        if options.is_empty() && !allow_custom {
            return Err(format!(
                "questions[{idx}] tidak punya options; set allow_custom=true (atau isi options) agar user bisa menjawab."
            ));
        }
        questions.push(QuestionSpec {
            id,
            header: clamp_chars(&header, MAX_HEADER),
            question: clamp_chars(&question, MAX_QUESTION),
            options,
            multi_select,
            allow_custom,
            required,
        });
    }

    Ok(InputRequest {
        id: 0,
        title: clamp_chars(&title, MAX_TITLE),
        description: clamp_chars(&description, MAX_DESC),
        kind: InputKind::Questions { questions },
        submit_label: clamp_chars(&submit_label, MAX_SUBMIT_LABEL),
    })
}

/// True when a field should be masked/redacted (delegates to the spec helper).
pub(crate) fn field_is_secret(field: &InputFieldSpec) -> bool {
    field.is_secret()
}

/// Sanitize a tool result before it is shown in Activity / written to logs.
/// Only `minta_input` carries secrets; `tanya_user` answers are ordinary text.
pub(crate) fn redact_for_log(name: &str, args: &Value, content: &str) -> String {
    if name != "minta_input" {
        return content.to_string();
    }
    let secret_ids: Vec<String> = args
        .get("fields")
        .and_then(|f| f.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let id = f.get("id").and_then(|v| v.as_str())?.to_string();
                    let typ = f
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("text")
                        .to_ascii_lowercase();
                    let label = f.get("label").and_then(|v| v.as_str()).unwrap_or("");
                    let hay = format!("{id} {label}").to_ascii_lowercase();
                    let secret = typ == "password"
                        || typ == "secret"
                        || typ == "sandi"
                        || [
                            "password", "passwd", "sandi", "secret", "token", "api_key", "apikey",
                            "api key",
                        ]
                        .iter()
                        .any(|n| hay.contains(n));
                    secret.then_some(id)
                })
                .collect()
        })
        .unwrap_or_default();
    let Ok(mut v) = serde_json::from_str::<Value>(content) else {
        return "[hasil minta_input disembunyikan]".into();
    };
    if let Some(values) = v.get_mut("values").and_then(|x| x.as_object_mut()) {
        for id in &secret_ids {
            if values.contains_key(id) {
                values.insert(id.clone(), Value::String("••••••".into()));
            }
        }
    }
    serde_json::to_string(&v).unwrap_or_else(|_| "[hasil minta_input disembunyikan]".into())
}

fn short_value(field: &InputFieldSpec, answers: &InputAnswers, lang: Lang) -> String {
    if field_is_secret(field) {
        return "••••••".into();
    }
    match answers.values.get(&field.id) {
        Some(FormValue::Bool(b)) => match (b, lang) {
            (true, Lang::Id) => "ya".into(),
            (true, Lang::En) => "yes".into(),
            (false, Lang::Id) => "tidak".into(),
            (false, Lang::En) => "no".into(),
        },
        Some(FormValue::Text(s)) => {
            let t = s.trim();
            if t.is_empty() {
                match lang {
                    Lang::Id => "(kosong)".into(),
                    Lang::En => "(empty)".into(),
                }
            } else {
                truncate_exact(t, 48)
            }
        }
        None => match lang {
            Lang::Id => "(kosong)".into(),
            Lang::En => "(empty)".into(),
        },
    }
}

/// Short, secret-free summary added to the chat conversation after the user
/// answers, e.g. `Input "Login": username=budi · password=••••••`.
pub(crate) fn chat_summary(req: &InputRequest, answers: &InputAnswers, lang: Lang) -> String {
    match &req.kind {
        InputKind::Form { fields } => {
            let mut parts: Vec<String> = Vec::new();
            for f in fields {
                parts.push(format!("{}={}", f.label, short_value(f, answers, lang)));
            }
            let prefix = match lang {
                Lang::Id => "Input",
                Lang::En => "Input",
            };
            format!("{prefix} \"{}\": {}", req.title, parts.join(" · "))
        }
        InputKind::Questions { questions } => {
            let mut parts: Vec<String> = Vec::new();
            for q in questions {
                let a = answers.answers.get(&q.id).cloned().unwrap_or_default();
                let mut bits: Vec<String> = a.selected.clone();
                let custom = a.custom.trim();
                if !custom.is_empty() {
                    match lang {
                        Lang::Id => bits.push(format!("Lainnya: {}", truncate_exact(custom, 48))),
                        Lang::En => bits.push(format!("Other: {}", truncate_exact(custom, 48))),
                    }
                }
                if bits.is_empty() {
                    bits.push(match lang {
                        Lang::Id => "(tidak dijawab)".into(),
                        Lang::En => "(unanswered)".into(),
                    });
                }
                let prompt = if q.header.trim().is_empty() {
                    truncate_exact(&q.question, 48)
                } else {
                    truncate_exact(&q.header, 48)
                };
                parts.push(format!("{} → {}", prompt, bits.join(", ")));
            }
            let prefix = match lang {
                Lang::Id => "Tanya",
                Lang::En => "Questions",
            };
            format!("{prefix} \"{}\": {}", req.title, parts.join(" · "))
        }
    }
}

/// Build a short, speakable summary of an input request (for the scheduled
/// `ask` mode TTS): title, questions/fields and option labels. Never includes
/// password values (the user has not typed anything yet).
pub(crate) fn question_speech(req: &InputRequest) -> String {
    let mut out = String::new();
    let title = req.title.trim();
    if !title.is_empty() {
        out.push_str(title);
        out.push_str(". ");
    }
    if !req.description.trim().is_empty() {
        out.push_str(req.description.trim());
        out.push(' ');
    }
    match &req.kind {
        InputKind::Questions { questions } => {
            for (i, q) in questions.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(q.question.trim());
                let labels: Vec<&str> = q.options.iter().map(|o| o.label.trim()).collect();
                if !labels.is_empty() {
                    out.push_str(" Pilihan: ");
                    out.push_str(&labels.join(", "));
                    out.push('.');
                }
            }
        }
        InputKind::Form { fields } => {
            let labels: Vec<&str> = fields
                .iter()
                .filter(|f| !matches!(f.kind, InputFieldKind::Password))
                .map(|f| f.label.trim())
                .collect();
            if !labels.is_empty() {
                out.push_str("Isi: ");
                out.push_str(&labels.join(", "));
                out.push('.');
            }
        }
    }
    truncate_exact(&out, 700)
}

impl Worker {
    /// Wait for the UI to resolve a pending input request while keeping Stop,
    /// Shutdown and queued control messages serviced. For a scheduled `ask`
    /// job the question is spoken once (TTS) and the wait is bounded by
    /// `scheduled_ask_timeout`; when it expires the request is cleared and
    /// `InputResponse::TimedOut` is returned so the turn can record the
    /// question as unanswered instead of blocking forever.
    pub(crate) fn input_action(&mut self, req: InputRequest) -> InputResponse {
        let (id, rx) = crate::state::register_input(&self.shared, req.clone());
        if self.scheduled_ask {
            // Speak the question before waiting (the user may be away from the
            // screen); the text comes from the input request itself.
            let cfg = self.config();
            if self.scheduled_ask_speak && cfg.voice.enabled {
                let lang = crate::i18n::resolve(&cfg.ui.language).code();
                let speech = question_speech(&req);
                if !speech.is_empty() {
                    self.speak_reply(&speech, lang);
                }
            }
            if self.cancelled() || self.shutdown {
                crate::state::clear_input_request(&self.shared, id);
                return InputResponse::Cancelled;
            }
        }
        if !self.background {
            self.set_state(AssistantState::AwaitingInput, "Menunggu input...");
        }
        let deadline = if self.scheduled_ask {
            self.scheduled_ask_timeout.map(|d| Instant::now() + d)
        } else {
            None
        };
        loop {
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(resp) => {
                    if !self.background && !self.cancelled() && !self.shutdown {
                        match &resp {
                            InputResponse::Submitted(_) => {
                                self.set_state(AssistantState::Executing, "Memproses jawaban...")
                            }
                            InputResponse::Cancelled | InputResponse::TimedOut => {
                                self.set_state(AssistantState::Thinking, "Berpikir...")
                            }
                        }
                    }
                    return resp;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(dl) = deadline {
                        if Instant::now() >= dl {
                            crate::state::clear_input_request(&self.shared, id);
                            if !self.background {
                                self.set_state(AssistantState::Thinking, "Waktu bertanya habis...");
                            }
                            return InputResponse::TimedOut;
                        }
                    }
                    if self.pump_control(false) {
                        crate::state::clear_input_request(&self.shared, id);
                        return InputResponse::Cancelled;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    crate::state::clear_input_request(&self.shared, id);
                    return InputResponse::Cancelled;
                }
            }
        }
    }

    fn run_input_tool(
        &mut self,
        cfg: &Config,
        req: InputRequest,
        tool: &str,
    ) -> crate::backend::tools::ToolOutcome {
        use crate::backend::tools::ToolOutcome;
        if self.background {
            return ToolOutcome::err(
                ActivityKind::Tool,
                format!(
                    "{tool} tidak tersedia di job latar (tidak ada user di depan layar). Selesaikan dengan informasi yang ada atau laporkan bahwa input user diperlukan."
                ),
            );
        }
        if self.cancelled() || self.shutdown {
            return ToolOutcome::err(
                ActivityKind::Tool,
                "Dibatalkan sebelum user sempat mengisi.",
            );
        }
        let title = req.title.clone();
        let is_form = matches!(req.kind, InputKind::Form { .. });
        let response = self.input_action(req.clone());
        match response {
            InputResponse::Submitted(answers) => {
                let mut payload = answers.to_json();
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("status".into(), Value::String("submitted".into()));
                    obj.insert("title".into(), Value::String(title));
                    obj.insert(
                        "kind".into(),
                        Value::String(if is_form { "form" } else { "questions" }.into()),
                    );
                }
                let content = serde_json::to_string(&payload)
                    .unwrap_or_else(|e| format!("{{\"status\":\"submitted\",\"error\":\"{e}\"}}"));
                let lang = crate::i18n::resolve(&cfg.ui.language);
                let summary_msg = chat_summary(&req, &answers, lang);
                crate::state::with_shared(&self.shared, |s| {
                    s.add_chat(ChatRole::System, summary_msg, Vec::new());
                });
                let summary = if is_form {
                    let n = match &req.kind {
                        InputKind::Form { fields } => fields.len(),
                        _ => 0,
                    };
                    format!("{tool}: {n} field diterima")
                } else {
                    let n = match &req.kind {
                        InputKind::Questions { questions } => questions.len(),
                        _ => 0,
                    };
                    format!("{tool}: {n} pertanyaan dijawab")
                };
                ToolOutcome::ok(ActivityKind::Tool, content, summary)
            }
            InputResponse::Cancelled => ToolOutcome {
                ok: false,
                content: json!({
                    "status": "cancelled",
                    "title": title,
                    "message": "User membatalkan permintaan input. Jangan mengulangi permintaan yang sama tanpa diminta user."
                })
                .to_string(),
                kind: ActivityKind::Tool,
                summary: "dibatalkan user".into(),
            },
            InputResponse::TimedOut => {
                let q = question_speech(&req);
                self.timed_out_question = Some(q);
                let timeout = self
                    .scheduled_ask_timeout
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                ToolOutcome {
                    ok: false,
                    content: json!({
                        "status": "timed_out",
                        "title": title,
                        "timeout_s": timeout,
                        "message": "User tidak menjawab dalam batas waktu. Jangan memanggil tanya_user/minta_input lagi pada giliran ini; sampaikan singkat di jawaban akhir bahwa pertanyaan belum dijawab dan tulis ulang pertanyaannya di chat agar user bisa membalas kapan saja."
                    })
                    .to_string(),
                    kind: ActivityKind::Tool,
                    summary: "waktu habis (tidak dijawab)".into(),
                }
            }
        }
    }

    pub(crate) fn tool_minta_input(
        &mut self,
        cfg: &Config,
        args: &Value,
    ) -> crate::backend::tools::ToolOutcome {
        use crate::backend::tools::ToolOutcome;
        let req = match parse_minta_input(args) {
            Ok(r) => r,
            Err(e) => {
                return ToolOutcome::err(
                    ActivityKind::Tool,
                    format!(
                        "Argumen minta_input tidak valid: {e} Perbaiki argumen lalu panggil lagi."
                    ),
                )
            }
        };
        self.run_input_tool(cfg, req, "minta_input")
    }

    pub(crate) fn tool_tanya_user(
        &mut self,
        cfg: &Config,
        args: &Value,
    ) -> crate::backend::tools::ToolOutcome {
        use crate::backend::tools::ToolOutcome;
        let req = match parse_tanya_user(args) {
            Ok(r) => r,
            Err(e) => {
                return ToolOutcome::err(
                    ActivityKind::Tool,
                    format!(
                        "Argumen tanya_user tidak valid: {e} Perbaiki argumen lalu panggil lagi."
                    ),
                )
            }
        };
        self.run_input_tool(cfg, req, "tanya_user")
    }
}
