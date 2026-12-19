//! Schedule + cron engine for scheduled jobs.
//!
//! [`ScheduleSpec`] + [`ScheduleKind`] mewakili jadwal `once`, `interval`,
//! `daily`, `weekly`, `monthly`, `weekdays`, dan `cron`. Semua waktu lokal
//! (`chrono::Local`); format kolom DB `next_run` = `%Y-%m-%d %H:%M:%S`
//! ([`format_local`]/[`parse_local`]). Semua pesan error berbahasa Indonesia.
//!
//! # Semantik
//!
//! - **`until` inklusif**: `candidate == until` boleh; `> until` -> `None`.
//! - **`remaining`** = jumlah kejadian tersisa *termasuk* yang berikutnya.
//!   `initial_next_run` -> `Ok(None)` bila `Some(0)`; selain itu tidak
//!   menggeser waktu. `next_after` **mengabaikan** `remaining` (kecuali
//!   `Some(0)` defensif -> `None`): pemanggil mengurangi `remaining` setelah
//!   job berjalan dan menghapus/menonaktifkan job bila menjadi 0. Spec dengan
//!   `Some(1)` yang baru saja jalan tetap menghasilkan waktu berikutnya;
//!   pemanggil yang memutuskan berhenti.
//! - **Once**: `at` wajib; `initial_next_run` = `at` bila `at > now` dan
//!   (`until` kosong atau `at <= until`); `next_after` selalu `Ok(None)`.
//! - **Interval**: `initial_next_run` = `now + interval_s` (strictly > now;
//!   `format_local` memotong ke detik saat disimpan ke DB). `next_after` =
//!   `previous_next + k*interval_s` untuk `k >= 1` terkecil yang `> now`; bila
//!   `previous_next > now` (manual lebih awal) `k = 1`. Downtime panjang
//!   dihitung O(1), tanpa loop.
//! - **Daily/Weekdays/Weekly/Monthly**: kejadian pertama **strictly after**
//!   `max(now, previous_next)`; waktu lokal yang tidak ada (DST gap) dilewati
//!   ke hari berikutnya; waktu ambigu (fall-back) memilih kejadian paling awal
//!   yang masih > basis. `Monthly` melewati bulan tanpa tanggal tsb (31 di
//!   Feb/Apr; 29 di Feb non-kabisat -> 29 Mar).
//! - **Cron**: 5 field `menit jam tanggal bulan hari`; rentang 0-59, 0-23,
//!   1-31, 1-12, 0-7 (0/7=Minggu); nama `JAN`-`DEC`, `SUN`-`SAT`
//!   (case-insensitive; nama panjang juga diterima); `*`, `?` (= `*`), daftar
//!   `a,b`, rentang `a-b`, langkah `*/n`, `a-b/n`, `a/n`.
//!   - Vixie: bila dom dan dow keduanya **dibatasi** (bukan `*`/`?`) -> OR;
//!     bila salah satu `*`/`?` -> AND. Hanya `*`/`?` yang wildcard: `*/2`
//!     dihitung dibatasi (jadi `0 9 */2 * 1` = tanggal ganjil ATAU Senin).
//!   - Basis = `max(now, previous_next)` dibulatkan ke bawah ke menit lalu
//!     +1 menit; menit yang sama dengan basis tidak diulang, detik diabaikan.
//!   - Pencarian per hari kalender hingga 8 tahun (cukup untuk 29 Februari
//!     melewati tahun abad non-kabisat seperti 2100; sangat cepat).
//!   - Cron mustahil (mis. `0 0 31 2 *`) **bukan** error sintaks:
//!     `validate_cron`/`validate` -> `Ok(())`, sedangkan
//!     `initial_next_run`/`next_after` -> `Ok(None)`; pemanggil (tool)
//!     memetakan `None` ke pesan "cron tidak pernah cocok".

use std::collections::BTreeSet;

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, Months, NaiveDate,
    NaiveDateTime, TimeZone, Timelike,
};

/// Batas interval yang diizinkan: 1 tahun (detik).
const MAX_INTERVAL_SECONDS: i64 = 31_536_000;
/// Horizon pencarian jadwal kalender.
const DATE_SEARCH_YEARS: u32 = 5;
/// Horizon cron: 8 tahun kalender (melewati tahun abad non-kabisat, mis. 2100).
const CRON_SEARCH_YEARS: u32 = 8;

const ERR_AT: &str = "job sekali jalan membutuhkan waktu 'at' (mis. 2026-12-19 22:30)";
const ERR_IV: &str = "job interval membutuhkan 'interval_s' (detik > 0, mis. 600 untuk 10 menit)";
const ERR_CRON: &str = "job cron membutuhkan ekspresi 'cron' 5 field (mis. '0 7 * * 1-5')";
const ERR_REMAINING: &str = "remaining harus >= 1 (atau kosongkan untuk tanpa batas)";
const ERR_TIME: &str = "berformat HH:MM (24 jam), mis. 07:00";

/// Alias internal agar tanda tangan helper privat ringkas.
type Dt = DateTime<Local>;

// ---------------------------------------------------------------------------
// Jenis jadwal & spec
// ---------------------------------------------------------------------------

/// Jenis jadwal yang didukung.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum ScheduleKind {
    #[default]
    Once,
    Interval,
    Daily,
    Weekly,
    Monthly,
    Weekdays,
    Cron,
}

impl ScheduleKind {
    /// Nama kanonik (dipakai di DB/konfigurasi): `"once"`, `"interval"`, dst.
    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleKind::Once => "once",
            ScheduleKind::Interval => "interval",
            ScheduleKind::Daily => "daily",
            ScheduleKind::Weekly => "weekly",
            ScheduleKind::Monthly => "monthly",
            ScheduleKind::Weekdays => "weekdays",
            ScheduleKind::Cron => "cron",
        }
    }

    /// Parse nama/alias (trim + case-insensitive): `one`/`at`/`once`,
    /// `every`/`interval`, `day`/`daily`, `week`/`weekly`, `month`/`monthly`,
    /// `weekday`/`weekdays`/`workdays`, `cron`; selain itu `None`.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "once" | "one" | "at" => Self::Once,
            "interval" | "every" => Self::Interval,
            "daily" | "day" => Self::Daily,
            "weekly" | "week" => Self::Weekly,
            "monthly" | "month" => Self::Monthly,
            "weekdays" | "weekday" | "workdays" => Self::Weekdays,
            "cron" => Self::Cron,
            _ => return None,
        })
    }
}

/// Satu definisi jadwal. Tidak semua field berlaku untuk setiap jenis.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ScheduleSpec {
    /// Jenis jadwal; default `Once`.
    pub kind: ScheduleKind,
    /// `Once`: waktu lokal absolut jatuh tempo.
    pub at: Option<DateTime<Local>>,
    /// `Interval`: periode dalam detik (> 0, maks 31.536.000).
    pub interval_s: Option<i64>,
    /// `Daily`/`Weekly`/`Monthly`/`Weekdays`: jam lokal `"HH:MM"` (24 jam).
    pub time: Option<String>,
    /// `Weekly`: id hari, 1=Senin .. 7=Minggu; terurut/unik/non-kosong.
    pub weekdays: Vec<u8>,
    /// `Monthly`: tanggal 1..=31.
    pub month_day: Option<u8>,
    /// `Cron`: ekspresi 5 field `"menit jam tanggal bulan hari"`.
    pub cron: Option<String>,
    /// Batas akhir lokal (inklusif): kejadian hanya boleh `<= until`.
    pub until: Option<DateTime<Local>>,
    /// Jumlah kejadian tersisa; `None` = tanpa batas.
    pub remaining: Option<u32>,
}

// ---------------------------------------------------------------------------
// Helper internal
// ---------------------------------------------------------------------------

/// Potong teks pesan error agar output tidak membengkak.
fn clip(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Waktu lokal naif -> `DateTime<Local>` best-effort: ambigu -> paling awal;
/// DST gap -> geser +1 jam; fallback terakhir memperlakukan nilai sebagai UTC.
fn local_from_naive(naive: NaiveDateTime) -> Dt {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(dt) => dt,
        LocalResult::Ambiguous(earliest, _) => earliest,
        LocalResult::None => {
            let shifted = naive + ChronoDuration::hours(1);
            Local
                .from_local_datetime(&shifted)
                .single()
                .unwrap_or_else(|| Local.from_utc_datetime(&naive))
        }
    }
}

/// Resolusi waktu lokal naif menjadi instan nyata yang **strictly after**
/// `after`: `Single` bila > after; `Ambiguous` pilih kejadian paling awal yang
/// > after; `None` (DST gap) -> `None` (pemanggil melewati hari itu).
fn resolve_local_after(naive: NaiveDateTime, after: Dt) -> Option<Dt> {
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(dt) => (dt > after).then_some(dt),
        LocalResult::Ambiguous(first, second) => [first, second].into_iter().find(|dt| *dt > after),
        LocalResult::None => None,
    }
}

/// Terapkan batas `until` secara inklusif.
fn within_until(candidate: Dt, until: Option<Dt>) -> Option<Dt> {
    match until {
        Some(limit) if candidate > limit => None,
        _ => Some(candidate),
    }
}

/// Versi `Option` dari [`within_until`].
fn apply_until(candidate: Option<Dt>, until: Option<Dt>) -> Option<Dt> {
    candidate.and_then(|dt| within_until(dt, until))
}

/// Tanggal batas pencarian (`start + years`), dengan fallback aman.
fn horizon_date(start: NaiveDate, years: u32) -> NaiveDate {
    start
        .checked_add_months(Months::new(years * 12))
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(9999, 12, 31).unwrap_or(start))
}

// ---------------------------------------------------------------------------
// Format & parsing waktu
// ---------------------------------------------------------------------------

/// Format waktu lokal persis seperti kolom DB `next_run`: `%Y-%m-%d %H:%M:%S`.
pub fn format_local(dt: &DateTime<Local>) -> String {
    dt.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Parse input waktu menjadi waktu lokal: RFC3339; bentuk ber-offset
/// (`2026-12-17 15:30:00+0700` / `+07:00`); lokal `YYYY-MM-DD HH:MM[:SS]` dan
/// `YYYY-MM-DDTHH:MM[:SS]`; tanggal saja `YYYY-MM-DD` (= lokal 09:00).
pub fn parse_datetime(raw: &str) -> Result<DateTime<Local>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("waktu kosong; gunakan format 'YYYY-MM-DD HH:MM' atau RFC3339".into());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Local));
    }
    const OFFSET_FMTS: [&str; 8] = [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M%z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
    ];
    for fmt in OFFSET_FMTS {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Ok(dt.with_timezone(&Local));
        }
    }
    const LOCAL_FMTS: [&str; 4] = [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
    ];
    for fmt in LOCAL_FMTS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Ok(local_from_naive(naive));
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        if let Some(naive) = date.and_hms_opt(9, 0, 0) {
            return Ok(local_from_naive(naive));
        }
    }
    Err(format!(
        "format waktu tidak dikenali: '{}'. Gunakan RFC3339 (mis. 2026-12-17T15:30:00+07:00), 'YYYY-MM-DD HH:MM[:SS]', atau 'YYYY-MM-DD'.",
        clip(s, 60)
    ))
}

/// Parse string DB/lokal `%Y-%m-%d %H:%M:%S` menjadi waktu lokal; fallback ke
/// [`parse_datetime`] bila bentuknya lain.
pub fn parse_local(raw: &str) -> Result<DateTime<Local>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("waktu lokal kosong; gunakan format 'YYYY-MM-DD HH:MM:SS'".into());
    }
    match NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        Ok(naive) => Ok(local_from_naive(naive)),
        Err(_) => parse_datetime(s),
    }
}

fn parse_time_part(
    part: &str,
    label: &str,
    raw: &str,
    exact_two_digits: bool,
) -> Result<u8, String> {
    let len_ok = if exact_two_digits {
        part.len() == 2
    } else {
        (1..=2).contains(&part.len())
    };
    if !len_ok || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{} pada waktu '{}' tidak valid; gunakan format HH:MM (24 jam), mis. 07:30",
            label,
            clip(raw, 40)
        ));
    }
    part.parse::<u8>()
        .map_err(|_| format!("{} pada waktu '{}' tidak valid", label, clip(raw, 40)))
}

/// Parse jam lokal `"HH:MM"` (24 jam) menjadi `(jam, menit)`.
///
/// Menerima `HH:MM`, `H:MM`, `HH.MM`/`H.MM`, dan `HH:MM:SS` dengan detik wajib
/// `00` (detik non-nol ditolak, tidak dibulatkan diam-diam). Jam 1-2 digit;
/// menit (dan detik) tepat 2 digit.
pub fn parse_time(raw: &str) -> Result<(u8, u8), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("waktu kosong; gunakan format HH:MM (24 jam), mis. 07:30".into());
    }
    let Some((hour_part, rest)) = s.split_once(':').or_else(|| s.split_once('.')) else {
        return Err(format!(
            "waktu '{}' tidak valid; gunakan format HH:MM (24 jam), mis. 07:30",
            clip(s, 40)
        ));
    };
    let (minute_part, second_part) = match rest.split_once(':') {
        Some((m, sec)) => (m, Some(sec)),
        None => (rest, None),
    };
    let hour = parse_time_part(hour_part, "jam", s, false)?;
    let minute = parse_time_part(minute_part, "menit", s, true)?;
    if let Some(sec) = second_part {
        if parse_time_part(sec, "detik", s, true)? != 0 {
            return Err(format!(
                "detik pada waktu '{}' harus 00 (gunakan format HH:MM, 24 jam)",
                clip(s, 40)
            ));
        }
    }
    if hour > 23 {
        return Err(format!(
            "jam {} di luar rentang 00-23 pada waktu '{}'",
            hour,
            clip(s, 40)
        ));
    }
    if minute > 59 {
        return Err(format!(
            "menit {} di luar rentang 00-59 pada waktu '{}'",
            minute,
            clip(s, 40)
        ));
    }
    Ok((hour, minute))
}

/// Format `(jam, menit)` menjadi `"HH:MM"`.
pub fn format_time(hour: u8, minute: u8) -> String {
    format!("{:02}:{:02}", hour, minute)
}

// ---------------------------------------------------------------------------
// Hari dalam seminggu
// ---------------------------------------------------------------------------

/// Nama hari dalam Bahasa Indonesia; `1`=Senin .. `7`=Minggu, lainnya `"?"`.
pub fn weekday_name(id: u8) -> &'static str {
    match id {
        1 => "Senin",
        2 => "Selasa",
        3 => "Rabu",
        4 => "Kamis",
        5 => "Jumat",
        6 => "Sabtu",
        7 => "Minggu",
        _ => "?",
    }
}

fn parse_weekday_atom(tok: &str) -> Result<u8, String> {
    let tok = tok.trim();
    if tok.is_empty() {
        return Err("hari kosong dalam daftar hari".into());
    }
    if tok.bytes().all(|b| b.is_ascii_digit()) {
        return match tok.parse::<u32>() {
            Ok(n) if (1..=7).contains(&n) => Ok(n as u8),
            _ => Err(format!(
                "nomor hari '{}' di luar rentang 1-7 (1=Senin, 7=Minggu)",
                clip(tok, 40)
            )),
        };
    }
    let lower = tok.to_lowercase().replace('\'', "").replace('’', "");
    if lower.chars().count() >= 3 {
        // Inggris: mon/tue/wed/thu/fri/sat/sun (prefix >= 3 huruf nama panjang).
        const EN: [&str; 7] = [
            "monday",
            "tuesday",
            "wednesday",
            "thursday",
            "friday",
            "saturday",
            "sunday",
        ];
        // Indonesia: senin..minggu; "ahad" = Minggu. Prefix >= 3 huruf diterima.
        const ID: [&str; 7] = [
            "senin", "selasa", "rabu", "kamis", "jumat", "sabtu", "minggu",
        ];
        if let Some(i) = EN.iter().position(|n| n.starts_with(&lower)) {
            return Ok(i as u8 + 1);
        }
        if let Some(i) = ID.iter().position(|n| n.starts_with(&lower)) {
            return Ok(i as u8 + 1);
        }
        if "ahad".starts_with(&lower) {
            return Ok(7);
        }
    }
    Err(format!(
        "hari '{}' tidak dikenal; gunakan nama hari (Senin..Minggu / Mon..Sun) atau angka 1-7 (1=Senin, 7=Minggu)",
        clip(tok, 40)
    ))
}

/// Parse daftar hari menjadi id terurut & unik `1..=7` (1=Senin .. 7=Minggu).
///
/// Menerima nama Inggris (`mon`, `monday`, ...), Indonesia (`senin`, ...,
/// `minggu`, `ahad`, `jum'at`), angka `1..=7`, dipisah koma/spasi/`;`/`+`,
/// serta rentang `a-b` (`mon-fri`, `1-5`, `senin-jumat`). Rentang yang melewati
/// Minggu melingkar: `fri-mon` = Jumat..Senin; `sun-sat` = semua hari. Error
/// bila kosong, nama tak dikenal, atau nomor di luar 1..=7.
pub fn parse_weekdays(raw: &str) -> Result<Vec<u8>, String> {
    const EMPTY: &str = "daftar hari kosong; gunakan nama hari (mis. Senin, Rabu) atau rentang (mis. Senin-Jumat / Mon-Fri / 1-5)";
    let s = raw.trim();
    if s.is_empty() {
        return Err(EMPTY.into());
    }
    // Normalisasi tanda hubung dan buang spasi di sekitar '-' ("mon - fri" valid).
    let chars: Vec<char> = s
        .chars()
        .map(|c| if matches!(c, '–' | '—') { '-' } else { c })
        .collect();
    let mut compact = String::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        let near_dash = (i > 0 && chars[i - 1] == '-') || chars.get(i + 1) == Some(&'-');
        if !(c.is_whitespace() && near_dash) {
            compact.push(c);
        }
    }
    let is_sep = |c: char| matches!(c, ',' | ';' | '+') || c.is_whitespace();
    let mut ids: BTreeSet<u8> = BTreeSet::new();
    let mut any = false;
    for tok in compact.split(is_sep) {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        any = true;
        let parts: Vec<&str> = tok.split('-').collect();
        match parts.as_slice() {
            [single] => {
                ids.insert(parse_weekday_atom(single)?);
            }
            [a, b] => {
                let (start, end) = (parse_weekday_atom(a)?, parse_weekday_atom(b)?);
                if start <= end {
                    ids.extend(start..=end);
                } else {
                    // Rentang melingkar melewati Minggu, mis. jumat-senin.
                    ids.extend(start..=7);
                    ids.extend(1..=end);
                }
            }
            _ => {
                return Err(format!(
                    "rentang hari '{}' tidak valid; contoh: Senin-Jumat, Mon-Fri, atau 1-5",
                    clip(tok, 40)
                ));
            }
        }
    }
    if !any {
        return Err(EMPTY.into());
    }
    Ok(ids.into_iter().collect())
}

// ---------------------------------------------------------------------------
// Interval
// ---------------------------------------------------------------------------

/// Parse durasi interval menjadi detik (> 0): `30s`, `10m`, `2h`, `1d`, `90m`,
/// angka polos `45` (= detik), satuan panjang (`detik`/`menit`/`jam`/`hari`,
/// `sec`/`min`/`hr`/`day`), case-insensitive, spasi opsional. Batas 1 tahun
/// divalidasi oleh [`validate`], bukan di sini.
pub fn parse_interval(raw: &str) -> Result<i64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(
            "interval kosong; gunakan format seperti 30s, 10m, 2h, 1d, atau 45 (detik)".into(),
        );
    }
    let lower = s.to_ascii_lowercase();
    let idx = lower.bytes().take_while(|b| b.is_ascii_digit()).count();
    if idx == 0 {
        return Err(format!(
            "interval '{}' tidak valid; contoh: 30s, 10m, 2h, 1d, atau 45 (detik)",
            clip(s, 40)
        ));
    }
    let (num_str, unit) = (&lower[..idx], lower[idx..].trim());
    let mult: i64 = match unit {
        "" | "s" | "sec" | "secs" | "detik" => 1,
        "m" | "min" | "mins" | "menit" => 60,
        "h" | "hr" | "hrs" | "jam" => 3_600,
        "d" | "day" | "days" | "hari" => 86_400,
        _ => {
            return Err(format!(
                "satuan interval '{}' tidak dikenal; gunakan s/detik, m/menit, h/jam, atau d/hari",
                clip(unit, 20)
            ));
        }
    };
    let value: i64 = num_str
        .parse()
        .map_err(|_| format!("interval '{}' terlalu besar", clip(s, 40)))?;
    let secs = value
        .checked_mul(mult)
        .ok_or_else(|| format!("interval '{}' terlalu besar", clip(s, 40)))?;
    if secs <= 0 {
        return Err("interval harus lebih dari 0 detik".into());
    }
    Ok(secs)
}

// ---------------------------------------------------------------------------
// Cron: parser + pencarian
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CronField {
    Minute,
    Hour,
    Dom,
    Month,
    Dow,
}

const MONTH_ABBR: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const MONTH_FULL: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const DOW_ABBR: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const DOW_FULL: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

impl CronField {
    fn label(self) -> &'static str {
        match self {
            CronField::Minute => "menit",
            CronField::Hour => "jam",
            CronField::Dom => "tanggal",
            CronField::Month => "bulan",
            CronField::Dow => "hari",
        }
    }

    fn min(self) -> u8 {
        match self {
            CronField::Minute | CronField::Hour | CronField::Dow => 0,
            CronField::Dom | CronField::Month => 1,
        }
    }

    fn max(self) -> u8 {
        match self {
            CronField::Minute => 59,
            CronField::Hour => 23,
            CronField::Dom => 31,
            CronField::Month => 12,
            CronField::Dow => 7,
        }
    }

    /// Maksimum untuk ekspansi wildcard/`a/n`: dow 0-6, sehingga `*/2` =
    /// Minggu, Selasa, Kamis, Sabtu.
    fn wild_max(self) -> u8 {
        match self {
            CronField::Dow => 6,
            _ => self.max(),
        }
    }

    /// Nilai mentah -> bit kanonik (7 = Minggu -> 0).
    fn canonical(self, raw: u8) -> u8 {
        match self {
            CronField::Dow if raw == 7 => 0,
            _ => raw,
        }
    }

    fn parse_atom(self, tok: &str) -> Result<u8, String> {
        let tok = tok.trim();
        if tok.is_empty() {
            return Err(format!("nilai kosong untuk field {}", self.label()));
        }
        if tok.bytes().all(|b| b.is_ascii_digit()) {
            return match tok.parse::<u32>() {
                Ok(v) if v >= self.min() as u32 && v <= self.max() as u32 => Ok(v as u8),
                _ => Err(format!(
                    "nilai '{}' di luar rentang {}-{}",
                    clip(tok, 20),
                    self.min(),
                    self.max()
                )),
            };
        }
        let lower = tok.to_ascii_lowercase();
        let named = match self {
            CronField::Month => MONTH_ABBR
                .iter()
                .position(|n| *n == lower)
                .or_else(|| MONTH_FULL.iter().position(|n| *n == lower))
                .map(|i| i as u8 + 1),
            CronField::Dow => DOW_ABBR
                .iter()
                .position(|n| *n == lower)
                .or_else(|| DOW_FULL.iter().position(|n| *n == lower))
                .map(|i| i as u8),
            _ => None,
        };
        if let Some(v) = named {
            return Ok(v);
        }
        let hint = if matches!(self, CronField::Month | CronField::Dow) {
            " atau nama JAN-DEC / SUN-SAT"
        } else {
            ""
        };
        Err(format!(
            "nilai '{}' tidak dikenal untuk field {} (gunakan angka {}-{}{})",
            clip(tok, 20),
            self.label(),
            self.min(),
            self.max(),
            hint
        ))
    }
}

/// Ekspansi satu field cron menjadi bitmask. Bit = nilai kanonik: menit 0-59,
/// jam 0-23, tanggal 1-31, bulan 1-12, hari 0-6 (Minggu=0). `is_bare_wildcard`
/// true hanya bila teks field persis `*` atau `?` (tanpa daftar/langkah).
fn parse_cron_field(field: CronField, raw: &str) -> Result<(u64, bool), String> {
    let text = raw.trim();
    if text.is_empty() {
        return Err("field kosong".into());
    }
    let is_bare_wildcard = text == "*" || text == "?";
    let mut mask: u64 = 0;
    for item in text.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err("ada daftar kosong (koma ganda atau koma di awal/akhir)".into());
        }
        let mut chunks = item.split('/');
        let base_raw = chunks.next().unwrap_or("");
        let step_txt = chunks.next();
        if chunks.next().is_some() {
            return Err(format!(
                "token '{}' memiliki lebih dari satu '/'",
                clip(item, 30)
            ));
        }
        let step: u32 = match step_txt {
            Some(st) => {
                let st = st.trim();
                if st.is_empty() || !st.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!(
                        "langkah (step) '{}' tidak valid; harus bilangan bulat > 0",
                        clip(st, 20)
                    ));
                }
                match st.parse::<u32>() {
                    Ok(0) => return Err("langkah (step) harus > 0".into()),
                    Ok(n) => n,
                    Err(_) => {
                        return Err(format!("langkah (step) '{}' terlalu besar", clip(st, 20)))
                    }
                }
            }
            None => 1,
        };
        let base = base_raw.trim();
        if base.is_empty() {
            return Err(format!(
                "token '{}' tidak valid; bagian sebelum '/' kosong",
                clip(item, 30)
            ));
        }
        // Rentang mentah [start, end] pada domain nilai field (sebelum map 7->0).
        let (start, end): (u8, u8) = if base == "*" || base == "?" {
            (field.min(), field.wild_max())
        } else if let Some((a_txt, b_txt)) = base.split_once('-') {
            if b_txt.contains('-') {
                return Err(format!("rentang '{}' tidak valid", clip(base, 30)));
            }
            let a = field.parse_atom(a_txt)?;
            let mut b = field.parse_atom(b_txt)?;
            if a > b {
                // Toleransi standar cron: "mon-sun"/"5-7" boleh berakhir di 7 (Minggu).
                if field == CronField::Dow && b == 0 {
                    b = 7;
                } else {
                    return Err(format!(
                        "rentang '{}' tidak valid: nilai awal ({}) lebih besar dari nilai akhir ({})",
                        clip(base, 30),
                        a,
                        b
                    ));
                }
            }
            (a, b)
        } else {
            let a = field.parse_atom(base)?;
            if step_txt.is_some() {
                let end = if field == CronField::Dow && a == 7 {
                    7
                } else {
                    field.wild_max()
                };
                (a, end)
            } else {
                (a, a)
            }
        };
        let mut v = start as u32;
        let end_u = end as u32;
        loop {
            if v > end_u {
                break;
            }
            mask |= 1u64 << field.canonical(v as u8);
            match v.checked_add(step) {
                Some(next) if next > v => v = next,
                _ => break,
            }
        }
    }
    Ok((mask, is_bare_wildcard))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CronExpr {
    minutes: u64,
    hours: u32,
    doms: u32,
    months: u16,
    dows: u8,
    dom_star: bool,
    dow_star: bool,
}

fn parse_cron(expr: &str) -> Result<CronExpr, String> {
    let s = expr.trim();
    if s.is_empty() {
        return Err("ekspresi cron kosong; gunakan 5 field: menit jam tanggal bulan hari (mis. '0 7 * * 1-5')".into());
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(format!(
            "ekspresi cron harus 5 field (menit jam tanggal bulan hari), ditemukan {} field pada '{}'; contoh: '0 7 * * 1-5'",
            parts.len(),
            clip(s, 60)
        ));
    }
    let wrap = |idx: usize, field: CronField| -> Result<(u64, bool), String> {
        parse_cron_field(field, parts[idx]).map_err(|e| {
            format!(
                "cron: field {} '{}' tidak valid: {}",
                field.label(),
                clip(parts[idx], 30),
                e
            )
        })
    };
    let (minutes, _) = wrap(0, CronField::Minute)?;
    let (hours, _) = wrap(1, CronField::Hour)?;
    let (doms, dom_star) = wrap(2, CronField::Dom)?;
    let (months, _) = wrap(3, CronField::Month)?;
    let (dows, dow_star) = wrap(4, CronField::Dow)?;
    Ok(CronExpr {
        minutes,
        hours: hours as u32,
        doms: doms as u32,
        months: months as u16,
        dows: (dows & 0x7f) as u8,
        dom_star,
        dow_star,
    })
}

/// Validasi sintaks ekspresi cron 5 field: jumlah field, rentang, nama, daftar,
/// rentang, langkah (step > 0). Error dalam Bahasa Indonesia.
///
/// Ekspresi yang valid secara sintaks tetapi tidak pernah cocok (mis.
/// `0 0 31 2 *`) **lolos** validasi; `initial_next_run`/`next_after` yang
/// mengembalikan `Ok(None)`.
pub fn validate_cron(expr: &str) -> Result<(), String> {
    parse_cron(expr).map(|_| ())
}

/// Semantik Vixie: OR bila dom & dow sama-sama dibatasi; AND bila salah satu
/// wildcard (`*`/`?`).
fn cron_day_matches(cron: &CronExpr, date: NaiveDate) -> bool {
    let dom_ok = cron.doms & (1u32 << date.day()) != 0;
    let dow = date.weekday().num_days_from_sunday() as u8; // 0=Minggu .. 6=Sabtu
    let dow_ok = cron.dows & (1u8 << dow) != 0;
    if cron.dom_star || cron.dow_star {
        dom_ok && dow_ok
    } else {
        dom_ok || dow_ok
    }
}

/// Match cron pertama yang **strictly after** `base`: mulai
/// `floor_menit(base) + 1 menit`, telusuri hari kalender hingga
/// [`CRON_SEARCH_YEARS`] tahun. Kandidat lokal yang tidak ada (DST gap)
/// dilewati; waktu ambigu memilih kejadian paling awal yang > `base`.
fn next_cron_after(cron: &CronExpr, base: Dt) -> Option<Dt> {
    let b = base.naive_local();
    let start = b
        .date()
        .and_hms_opt(b.hour(), b.minute(), 0)?
        .checked_add_signed(ChronoDuration::minutes(1))?;
    let mut date = start.date();
    let limit = horizon_date(date, CRON_SEARCH_YEARS);
    while date <= limit {
        let month = date.month() as u8;
        if cron.months & (1u16 << month) != 0 && cron_day_matches(cron, date) {
            for h in 0..24u8 {
                if cron.hours & (1u32 << h) == 0 {
                    continue;
                }
                for m in 0..60u8 {
                    if cron.minutes & (1u64 << m) == 0 {
                        continue;
                    }
                    let Some(naive) = date.and_hms_opt(h as u32, m as u32, 0) else {
                        continue;
                    };
                    if naive < start {
                        continue;
                    }
                    if let Some(dt) = resolve_local_after(naive, base) {
                        return Some(dt);
                    }
                }
            }
        }
        date = date.succ_opt()?;
    }
    None
}

// ---------------------------------------------------------------------------
// Validasi spec
// ---------------------------------------------------------------------------

fn require_time(spec: &ScheduleSpec, label: &str) -> Result<(), String> {
    let raw = spec.time.as_deref().unwrap_or("").trim();
    if raw.is_empty() {
        return Err(format!("job {} membutuhkan 'time' {}", label, ERR_TIME));
    }
    parse_time(raw)
        .map(|_| ())
        .map_err(|e| format!("job {}: {}", label, e))
}

/// Validasi struktural spec untuk pembuatan/update job.
///
/// - `once`: butuh `at`; `remaining` `None` atau `Some(1)`.
/// - `interval`: `interval_s` dalam `1..=31_536_000`.
/// - `daily`/`weekdays`: `time` valid; `weekly`: `time` + `weekdays` non-kosong
///   berisi 1..=7; `monthly`: `time` + `month_day` 1..=31.
/// - `cron`: ekspresi 5 field valid (lihat [`validate_cron`]).
/// - `remaining`: `None` atau >= 1 (kecuali aturan `once`).
///
/// Tidak menolak `at`/`until` yang sudah lewat atau cron mustahil; kasus itu
/// ditangani `initial_next_run` (mengembalikan `None`). `now` disediakan untuk
/// kompatibilitas pemanggil dan belum dipakai untuk penolakan.
pub fn validate(spec: &ScheduleSpec, now: DateTime<Local>) -> Result<(), String> {
    let _ = now;
    match spec.kind {
        ScheduleKind::Once => {
            if spec.at.is_none() {
                return Err(ERR_AT.into());
            }
            match spec.remaining {
                Some(0) => return Err(ERR_REMAINING.into()),
                Some(n) if n > 1 => {
                    return Err(format!(
                        "job sekali jalan hanya mendukung remaining = 1 atau kosong (diberikan {})",
                        n
                    ));
                }
                _ => {}
            }
            Ok(())
        }
        ScheduleKind::Interval => match spec.interval_s {
            None => Err(ERR_IV.into()),
            Some(s) if s <= 0 => Err(format!("interval_s harus > 0 detik (diberikan {})", s)),
            Some(s) if s > MAX_INTERVAL_SECONDS => Err(format!(
                "interval_s terlalu besar: {} detik (maks {} detik = 1 tahun)",
                s, MAX_INTERVAL_SECONDS
            )),
            Some(_) => Ok(()),
        },
        ScheduleKind::Daily => require_time(spec, "harian"),
        ScheduleKind::Weekdays => require_time(spec, "hari kerja"),
        ScheduleKind::Weekly => {
            require_time(spec, "mingguan")?;
            if spec.weekdays.is_empty() {
                return Err("job mingguan membutuhkan minimal satu hari di 'weekdays' (1=Senin .. 7=Minggu)".into());
            }
            for &d in &spec.weekdays {
                if !(1..=7).contains(&d) {
                    return Err(format!(
                        "id hari {} di luar rentang 1-7 (1=Senin, 7=Minggu)",
                        d
                    ));
                }
            }
            Ok(())
        }
        ScheduleKind::Monthly => {
            require_time(spec, "bulanan")?;
            match spec.month_day {
                None => Err("job bulanan membutuhkan 'month_day' (tanggal 1-31)".into()),
                Some(d) if !(1..=31).contains(&d) => Err(format!(
                    "month_day harus di antara 1 dan 31 (diberikan {})",
                    d
                )),
                Some(_) => Ok(()),
            }
        }
        ScheduleKind::Cron => match spec.cron.as_deref() {
            Some(expr) if !expr.trim().is_empty() => validate_cron(expr),
            _ => Err(ERR_CRON.into()),
        },
    }?;
    if spec.remaining == Some(0) {
        return Err(ERR_REMAINING.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Perhitungan kejadian berikutnya
// ---------------------------------------------------------------------------

/// Slot harian pertama (jam:menit) yang strictly after `base` untuk tanggal
/// yang memenuhi `matches`. Tanggal tanpa waktu lokal tsb (DST gap) dilewati.
fn next_matching_day(
    base: Dt,
    hour: u8,
    minute: u8,
    matches: impl Fn(NaiveDate) -> bool,
) -> Option<Dt> {
    let mut date = base.date_naive();
    let limit = horizon_date(date, DATE_SEARCH_YEARS);
    while date <= limit {
        if matches(date) {
            if let Some(naive) = date.and_hms_opt(hour as u32, minute as u32, 0) {
                if let Some(dt) = resolve_local_after(naive, base) {
                    return Some(dt);
                }
            }
        }
        date = date.succ_opt()?;
    }
    None
}

/// `Monthly`: bulan yang tidak punya `month_day` dilewati; jam yang tidak ada
/// (DST gap) -> lanjut bulan berikutnya.
fn next_monthly_after(base: Dt, hour: u8, minute: u8, month_day: u8) -> Option<Dt> {
    let start = base.date_naive();
    let (mut year, mut month) = (start.year(), start.month());
    for _ in 0..(DATE_SEARCH_YEARS as i32 * 12 + 2) {
        if let Some(date) = NaiveDate::from_ymd_opt(year, month, month_day as u32) {
            if let Some(naive) = date.and_hms_opt(hour as u32, minute as u32, 0) {
                if let Some(dt) = resolve_local_after(naive, base) {
                    return Some(dt);
                }
            }
        }
        if month == 12 {
            year += 1;
            month = 1;
        } else {
            month += 1;
        }
    }
    None
}

/// Kejadian pertama jadwal kalender yang strictly after `base`.
fn next_calendar_after(spec: &ScheduleSpec, base: Dt) -> Result<Option<Dt>, String> {
    let raw_time = spec
        .time
        .as_deref()
        .ok_or_else(|| "waktu 'time' (HH:MM) belum diatur".to_string())?;
    let (hour, minute) = parse_time(raw_time)?;
    match spec.kind {
        ScheduleKind::Daily => Ok(next_matching_day(base, hour, minute, |_| true)),
        ScheduleKind::Weekdays => {
            // Senin (0) .. Jumat (4) menurut num_days_from_monday.
            Ok(next_matching_day(base, hour, minute, |d| {
                d.weekday().num_days_from_monday() < 5
            }))
        }
        ScheduleKind::Weekly => {
            let mut days: BTreeSet<u8> = BTreeSet::new();
            for &d in &spec.weekdays {
                if !(1..=7).contains(&d) {
                    return Err(format!(
                        "id hari {} di luar rentang 1-7 (1=Senin, 7=Minggu)",
                        d
                    ));
                }
                days.insert(d);
            }
            if days.is_empty() {
                return Err("job mingguan membutuhkan minimal satu hari di 'weekdays' (1=Senin .. 7=Minggu)".into());
            }
            Ok(next_matching_day(base, hour, minute, |d| {
                days.contains(&(d.weekday().number_from_monday() as u8))
            }))
        }
        ScheduleKind::Monthly => {
            let day = spec
                .month_day
                .ok_or_else(|| "job bulanan membutuhkan 'month_day' (tanggal 1-31)".to_string())?;
            if !(1..=31).contains(&day) {
                return Err(format!(
                    "month_day harus di antara 1 dan 31 (diberikan {})",
                    day
                ));
            }
            Ok(next_monthly_after(base, hour, minute, day))
        }
        _ => Err("jenis jadwal bukan jadwal kalender".into()),
    }
}

/// Kejadian pertama yang **strictly after** `now` untuk jadwal baru.
///
/// - `Once`: `at` bila `at > now` dan `at <= until`; selain itu `None`.
/// - `Interval`: `now + interval_s` (strictly > now); `None` bila > `until`.
/// - Kalender/cron: slot/match pertama > `now`; menghormati `until`; cron
///   mustahil -> `Ok(None)`.
/// - `remaining == Some(0)` -> `Ok(None)`; `remaining >= 1` tidak menggeser.
///
/// Error bila spec tidak valid secara struktural (lihat [`validate`]).
pub fn initial_next_run(
    spec: &ScheduleSpec,
    now: DateTime<Local>,
) -> Result<Option<DateTime<Local>>, String> {
    if spec.remaining == Some(0) {
        return Ok(None);
    }
    validate(spec, now)?;
    match spec.kind {
        ScheduleKind::Once => {
            let at = spec.at.ok_or_else(|| ERR_AT.to_string())?;
            Ok(apply_until(Some(at), spec.until).filter(|dt| *dt > now))
        }
        ScheduleKind::Interval => {
            let iv = spec.interval_s.ok_or_else(|| ERR_IV.to_string())?;
            let candidate = now
                .checked_add_signed(ChronoDuration::seconds(iv))
                .ok_or_else(|| "waktu hasil perhitungan interval di luar jangkauan".to_string())?;
            Ok(apply_until(Some(candidate), spec.until).filter(|dt| *dt > now))
        }
        ScheduleKind::Daily
        | ScheduleKind::Weekdays
        | ScheduleKind::Weekly
        | ScheduleKind::Monthly => {
            let next = next_calendar_after(spec, now)?;
            Ok(apply_until(next, spec.until))
        }
        ScheduleKind::Cron => {
            let expr = spec.cron.as_deref().ok_or_else(|| ERR_CRON.to_string())?;
            let cron = parse_cron(expr)?;
            Ok(apply_until(next_cron_after(&cron, now), spec.until))
        }
    }
}

/// Kejadian berikutnya setelah job berjalan (atau catch-up).
///
/// `previous_next` = jadwal yang baru saja dijalankan; `now` = waktu saat ini.
/// - `Once`: selalu `Ok(None)`.
/// - `Interval`: `previous_next + k*interval_s`, `k >= 1` terkecil dengan hasil
///   `> now`; fase terjaga saat downtime; bila `previous_next > now` (manual
///   lebih awal) `k = 1` sehingga hasil > `previous_next`.
/// - `Daily`/`Weekdays`/`Weekly`/`Monthly`: kejadian pertama strictly after
///   `max(now, previous_next)`; manual lebih awal tidak mengulang slot yang sama.
/// - `Cron`: match pertama strictly after `max(now, previous_next)` (mulai
///   menit setelah menit basis; match di menit yang sama tidak diulang).
/// - `until` dihormati (inklusif). `remaining` **diabaikan** (kecuali `Some(0)`
///   defensif -> `Ok(None)`): pemanggil mengurangi `remaining` setelah job
///   berjalan dan menghapus/menonaktifkan job bila menjadi 0.
pub fn next_after(
    spec: &ScheduleSpec,
    previous_next: DateTime<Local>,
    now: DateTime<Local>,
) -> Result<Option<DateTime<Local>>, String> {
    if spec.kind == ScheduleKind::Once {
        return Ok(None);
    }
    if spec.remaining == Some(0) {
        return Ok(None);
    }
    validate(spec, now)?;
    match spec.kind {
        ScheduleKind::Once => Ok(None),
        ScheduleKind::Interval => {
            let iv = spec.interval_s.ok_or_else(|| ERR_IV.to_string())?;
            let base = previous_next;
            let candidate = if base > now {
                // Manual lebih awal: k = 1, hasil > previous_next.
                base.checked_add_signed(ChronoDuration::seconds(iv))
            } else {
                // k = floor((now - base)/iv) + 1; O(1) walau downtime bertahun-tahun.
                let diff_s = (now - base).num_seconds();
                let k = diff_s / iv + 1;
                let step = k.checked_mul(iv).ok_or_else(|| {
                    "interval terlalu besar untuk menghitung jadwal berikutnya".to_string()
                })?;
                base.checked_add_signed(ChronoDuration::seconds(step))
            }
            .ok_or_else(|| "waktu hasil perhitungan interval di luar jangkauan".to_string())?;
            Ok(within_until(candidate, spec.until))
        }
        ScheduleKind::Daily
        | ScheduleKind::Weekdays
        | ScheduleKind::Weekly
        | ScheduleKind::Monthly => {
            let base = if previous_next > now {
                previous_next
            } else {
                now
            };
            let next = next_calendar_after(spec, base)?;
            Ok(apply_until(next, spec.until))
        }
        ScheduleKind::Cron => {
            let expr = spec.cron.as_deref().ok_or_else(|| ERR_CRON.to_string())?;
            let cron = parse_cron(expr)?;
            let base = if previous_next > now {
                previous_next
            } else {
                now
            };
            Ok(apply_until(next_cron_after(&cron, base), spec.until))
        }
    }
}

// ---------------------------------------------------------------------------
// Deskripsi manusiawi (Bahasa Indonesia)
// ---------------------------------------------------------------------------

fn interval_human(secs: i64) -> String {
    if secs % 86_400 == 0 {
        format!("{} hari", secs / 86_400)
    } else if secs % 3_600 == 0 {
        format!("{} jam", secs / 3_600)
    } else if secs % 60 == 0 {
        format!("{} menit", secs / 60)
    } else {
        format!("{} detik", secs)
    }
}

fn time_label(spec: &ScheduleSpec) -> String {
    match spec.time.as_deref() {
        Some(raw) => match parse_time(raw) {
            Ok((h, m)) => format_time(h, m),
            Err(_) => {
                let t = raw.trim();
                if t.is_empty() {
                    "??:??".to_string()
                } else {
                    clip(t, 12)
                }
            }
        },
        None => "??:??".to_string(),
    }
}

/// Deskripsi manusiawi jadwal dalam Bahasa Indonesia.
///
/// Contoh: `"sekali pada 2026-12-19 22:30"`, `"setiap 10 menit"`,
/// `"setiap hari pukul 07:00"`, `"setiap Senin, Rabu pukul 08:00"`,
/// `"setiap tanggal 1 pukul 09:00"`,
/// `"setiap hari kerja (Senin–Jumat) pukul 07:00"`, ``"cron `0 7 * * 1-5`"``.
/// Bila `until` diisi ditambah `"; sampai YYYY-MM-DD HH:MM"`; bila `remaining`
/// diisi ditambah `"; sisa N kali"`. Tidak pernah panik walau field kurang.
pub fn describe(spec: &ScheduleSpec) -> String {
    let mut out = match spec.kind {
        ScheduleKind::Once => match spec.at {
            Some(dt) => format!("sekali pada {}", dt.format("%Y-%m-%d %H:%M")),
            None => "sekali (waktu belum diatur)".to_string(),
        },
        ScheduleKind::Interval => match spec.interval_s {
            Some(secs) if secs > 0 => format!("setiap {}", interval_human(secs)),
            _ => "setiap (interval tidak valid)".to_string(),
        },
        ScheduleKind::Daily => format!("setiap hari pukul {}", time_label(spec)),
        ScheduleKind::Weekly => {
            let mut days: Vec<u8> = spec
                .weekdays
                .iter()
                .copied()
                .filter(|d| (1..=7).contains(d))
                .collect();
            days.sort_unstable();
            days.dedup();
            if days.is_empty() {
                format!("setiap (hari belum diatur) pukul {}", time_label(spec))
            } else {
                let names: Vec<&str> = days.iter().map(|&d| weekday_name(d)).collect();
                format!("setiap {} pukul {}", names.join(", "), time_label(spec))
            }
        }
        ScheduleKind::Weekdays => {
            format!("setiap hari kerja (Senin–Jumat) pukul {}", time_label(spec))
        }
        ScheduleKind::Monthly => format!(
            "setiap tanggal {} pukul {}",
            spec.month_day
                .map(|d| d.to_string())
                .unwrap_or_else(|| "?".to_string()),
            time_label(spec)
        ),
        ScheduleKind::Cron => {
            let expr = spec
                .cron
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("?");
            format!("cron `{}`", expr)
        }
    };
    if let Some(u) = spec.until {
        out.push_str(&format!("; sampai {}", u.format("%Y-%m-%d %H:%M")));
    }
    if let Some(n) = spec.remaining {
        out.push_str(&format!("; sisa {} kali", n));
    }
    out
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    /// Waktu lokal uji; jam uji dipilih aman DST. Panik bila tidak ada di TZ lokal.
    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Dt {
        Local
            .with_ymd_and_hms(y, mo, d, h, mi, s)
            .earliest()
            .expect("waktu uji tidak valid di zona lokal")
    }
    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> Dt {
        local(y, mo, d, h, mi, 0)
    }
    fn secs(n: i64) -> ChronoDuration {
        ChronoDuration::seconds(n)
    }
    fn spec(kind: ScheduleKind) -> ScheduleSpec {
        ScheduleSpec {
            kind,
            ..Default::default()
        }
    }
    fn once(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Once,
            at: Some(at(y, mo, d, h, mi)),
            ..Default::default()
        }
    }
    fn interval(secs: i64) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Interval,
            interval_s: Some(secs),
            ..Default::default()
        }
    }
    fn daily(time: &str) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Daily,
            time: Some(time.into()),
            ..Default::default()
        }
    }
    fn weekdays(time: &str) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Weekdays,
            time: Some(time.into()),
            ..Default::default()
        }
    }
    fn weekly(time: &str, days: &[u8]) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Weekly,
            time: Some(time.into()),
            weekdays: days.to_vec(),
            ..Default::default()
        }
    }
    fn monthly(time: &str, day: u8) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Monthly,
            time: Some(time.into()),
            month_day: Some(day),
            ..Default::default()
        }
    }
    fn cron(expr: &str) -> ScheduleSpec {
        ScheduleSpec {
            kind: ScheduleKind::Cron,
            cron: Some(expr.into()),
            ..Default::default()
        }
    }
    /// `initial_next_run` yang wajib `Some`.
    fn initial(s: &ScheduleSpec, now: Dt) -> Dt {
        initial_next_run(s, now)
            .expect("initial_next_run error")
            .expect("tidak ada jadwal berikutnya")
    }
    /// `next_after` yang wajib `Some`.
    fn next(s: &ScheduleSpec, prev: Dt, now: Dt) -> Dt {
        next_after(s, prev, now)
            .expect("next_after error")
            .expect("tidak ada jadwal berikutnya")
    }

    // ----- jenis jadwal & default -----------------------------------------

    #[test]
    fn kind_as_str_parse_aliases_and_default() {
        let all = [
            (ScheduleKind::Once, "once"),
            (ScheduleKind::Interval, "interval"),
            (ScheduleKind::Daily, "daily"),
            (ScheduleKind::Weekly, "weekly"),
            (ScheduleKind::Monthly, "monthly"),
            (ScheduleKind::Weekdays, "weekdays"),
            (ScheduleKind::Cron, "cron"),
        ];
        for (kind, name) in all {
            assert_eq!(kind.as_str(), name);
            assert_eq!(ScheduleKind::parse(name), Some(kind));
        }
        for (alias, kind) in [
            ("one", ScheduleKind::Once),
            ("at", ScheduleKind::Once),
            ("every", ScheduleKind::Interval),
            ("day", ScheduleKind::Daily),
            ("week", ScheduleKind::Weekly),
            ("month", ScheduleKind::Monthly),
            ("weekday", ScheduleKind::Weekdays),
            ("workdays", ScheduleKind::Weekdays),
            ("  MONTHLY ", ScheduleKind::Monthly),
        ] {
            assert_eq!(ScheduleKind::parse(alias), Some(kind), "alias {alias}");
        }
        assert_eq!(ScheduleKind::parse(""), None);
        assert_eq!(ScheduleKind::parse("yearly"), None);
        let s = ScheduleSpec::default();
        assert_eq!(s.kind, ScheduleKind::Once);
        assert!(s.at.is_none() && s.interval_s.is_none() && s.time.is_none() && s.cron.is_none());
        assert!(
            s.weekdays.is_empty()
                && s.month_day.is_none()
                && s.until.is_none()
                && s.remaining.is_none()
        );
    }

    // ----- format & parsing waktu ------------------------------------------

    #[test]
    fn format_local_and_parse_local_roundtrip() {
        for (y, mo, d, h, mi, s) in [
            (2026, 12, 19, 22, 30, 5),
            (2027, 1, 1, 0, 0, 0),
            (2028, 2, 29, 23, 59, 59),
            (2026, 12, 31, 7, 5, 9),
        ] {
            let dt = local(y, mo, d, h, mi, s);
            let text = format_local(&dt);
            assert_eq!(
                text,
                format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", y, mo, d, h, mi, s)
            );
            assert_eq!(parse_local(&text).unwrap(), dt);
        }
        // Fallback ke parse_datetime.
        assert_eq!(
            parse_local("2026-12-19 22:30").unwrap(),
            at(2026, 12, 19, 22, 30)
        );
        assert_eq!(
            parse_local("2026-12-19").unwrap(),
            local(2026, 12, 19, 9, 0, 0)
        );
        assert!(parse_local("").is_err());
        assert!(parse_local("bukan waktu").is_err());
        assert!(parse_local("2026-02-30 10:00:00")
            .unwrap_err()
            .contains("tidak dikenali"));
    }

    #[test]
    fn parse_datetime_local_forms_and_date() {
        let expected = at(2026, 12, 19, 22, 30);
        for raw in [
            "2026-12-19 22:30:00",
            "2026-12-19 22:30",
            "2026-12-19T22:30:00",
            "2026-12-19T22:30",
            "  2026-12-19T22:30  ",
        ] {
            assert_eq!(parse_datetime(raw).unwrap(), expected, "input {raw}");
        }
        assert_eq!(
            parse_datetime("2026-12-19").unwrap(),
            local(2026, 12, 19, 9, 0, 0)
        );
    }

    #[test]
    fn parse_datetime_rfc3339_offsets_and_errors() {
        let expected = Utc
            .with_ymd_and_hms(2026, 12, 17, 8, 30, 0)
            .single()
            .unwrap();
        for raw in [
            "2026-12-17T15:30:00+07:00",
            "2026-12-17T08:30:00Z",
            "2026-12-17 15:30:00+0700",
            "2026-12-17T15:30:00+0700",
        ] {
            assert_eq!(
                parse_datetime(raw).unwrap().with_timezone(&Utc),
                expected,
                "input {raw}"
            );
        }
        for raw in [
            "",
            "   ",
            "besok pagi",
            "2026-02-30 10:00",
            "2026-13-01 10:00",
            "22:30",
            "2026/12/19",
        ] {
            assert!(
                !parse_datetime(raw).unwrap_err().is_empty(),
                "input {raw:?}"
            );
        }
        assert!(parse_datetime("").unwrap_err().contains("kosong"));
    }

    #[test]
    fn parse_time_valid_and_invalid() {
        for (raw, hm) in [
            ("07:30", (7, 30)),
            ("7:05", (7, 5)),
            (" 23:59 ", (23, 59)),
            ("00:00", (0, 0)),
            ("07:30:00", (7, 30)),
            ("7:05:00", (7, 5)),
            ("07.30", (7, 30)),
            ("7.05", (7, 5)),
        ] {
            assert_eq!(parse_time(raw).unwrap(), hm, "input {raw}");
        }
        assert_eq!(format_time(7, 5), "07:05");
        assert_eq!(format_time(0, 0), "00:00");
        assert_eq!(format_time(23, 59), "23:59");
        for raw in [
            "",
            "25:00",
            "24:00",
            "12:60",
            "7",
            "abc",
            "07:5",
            "007:00",
            "07:30:15",
            "07:30:1",
            "-1:00",
            "07:3x",
            "07:30:00:00",
        ] {
            assert!(parse_time(raw).is_err(), "input {raw:?} seharusnya ditolak");
        }
        assert!(parse_time("25:00").unwrap_err().contains("jam 25"));
        assert!(parse_time("12:60").unwrap_err().contains("menit 60"));
        assert!(parse_time("07:30:15").unwrap_err().contains("detik"));
    }

    // ----- hari dalam seminggu ---------------------------------------------

    #[test]
    fn weekday_names_and_parse_weekdays_english_numeric() {
        for (i, name) in [
            "Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu", "Minggu",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(weekday_name(i as u8 + 1), *name);
        }
        assert_eq!(weekday_name(0), "?");
        assert_eq!(weekday_name(8), "?");
        for (raw, ids) in [
            ("mon-fri", vec![1, 2, 3, 4, 5]),
            ("Mon, Wed, Fri", vec![1, 3, 5]),
            ("monday", vec![1]),
            ("SUNDAY", vec![7]),
            ("tue,thu", vec![2, 4]),
            ("wednesday", vec![3]),
            ("tues, thurs", vec![2, 4]),
            ("1,3,5", vec![1, 3, 5]),
            ("1-5", vec![1, 2, 3, 4, 5]),
            ("1, 1, 2", vec![1, 2]),
            ("mon;wed+Fri", vec![1, 3, 5]),
            ("mon - fri", vec![1, 2, 3, 4, 5]),
            ("1,7", vec![1, 7]),
        ] {
            assert_eq!(parse_weekdays(raw).unwrap(), ids, "input {raw}");
        }
    }

    #[test]
    fn parse_weekdays_indonesian_and_wraparound() {
        for (raw, ids) in [
            ("senin-jumat", vec![1, 2, 3, 4, 5]),
            ("Senin, Rabu, Jumat", vec![1, 3, 5]),
            ("minggu", vec![7]),
            ("ahad", vec![7]),
            ("sen,sel,rab,kam,jum,sab,min", vec![1, 2, 3, 4, 5, 6, 7]),
            ("senin - jumat", vec![1, 2, 3, 4, 5]),
            ("jum'at", vec![5]),
            ("SABTU, minggu", vec![6, 7]),
            ("fri-mon", vec![1, 5, 6, 7]),
            ("sabtu-senin", vec![1, 6, 7]),
            ("mon-sun", vec![1, 2, 3, 4, 5, 6, 7]),
            ("sun-sat", vec![1, 2, 3, 4, 5, 6, 7]),
            ("7-1", vec![1, 7]),
            ("sun-sun", vec![7]),
        ] {
            assert_eq!(parse_weekdays(raw).unwrap(), ids, "input {raw}");
        }
    }

    #[test]
    fn parse_weekdays_rejects_invalid() {
        for raw in [
            "",
            "  ",
            ",",
            "funday",
            "8",
            "0",
            "mon-xyz",
            "1-9",
            "mon-",
            "-fri",
            "mon-fri-sun",
            "senin-8",
            "senin-",
        ] {
            let err = parse_weekdays(raw).unwrap_err();
            assert!(err.contains("hari"), "pesan {raw:?}: {err}");
        }
        assert!(parse_weekdays("funday")
            .unwrap_err()
            .contains("tidak dikenal"));
        assert!(parse_weekdays("8").unwrap_err().contains("di luar rentang"));
        assert!(parse_weekdays("mon-fri-sun")
            .unwrap_err()
            .contains("rentang"));
    }

    // ----- interval --------------------------------------------------------

    #[test]
    fn parse_interval_formats_and_errors() {
        for (raw, secs_out) in [
            ("30s", 30),
            ("10m", 600),
            ("2h", 7_200),
            ("1d", 86_400),
            ("90m", 5_400),
            ("45", 45),
            (" 1 h ", 3_600),
            ("10 menit", 600),
            ("2 jam", 7_200),
            ("1 hari", 86_400),
            ("1D", 86_400),
            ("365d", 31_536_000),
            ("60MIN", 3_600),
        ] {
            assert_eq!(parse_interval(raw).unwrap(), secs_out, "input {raw}");
        }
        for raw in [
            "",
            "  ",
            "0",
            "0s",
            "abc",
            "m",
            "10x",
            "-5m",
            "+5m",
            "5.5m",
            "10 5",
            "99999999999999999999d",
            "10m ekstra",
        ] {
            assert!(
                parse_interval(raw).is_err(),
                "input {raw:?} seharusnya ditolak"
            );
        }
        assert!(parse_interval("0s").unwrap_err().contains("lebih dari 0"));
        // parse_interval tidak membatasi 1 tahun; validate yang membatasi.
        assert_eq!(parse_interval("366d").unwrap(), 31_622_400);
        let now = at(2026, 12, 19, 22, 0);
        assert!(validate(&interval(31_536_000), now).is_ok());
        assert!(validate(&interval(31_622_400), now).is_err());
        assert!(validate(&interval(0), now).unwrap_err().contains("> 0"));
        assert!(validate(&interval(-5), now).is_err());
        assert!(validate(&spec(ScheduleKind::Interval), now)
            .unwrap_err()
            .contains("interval_s"));
    }

    // ----- Once ------------------------------------------------------------

    #[test]
    fn once_initial_next_after_and_past() {
        let s = once(2026, 12, 19, 22, 30);
        assert_eq!(
            initial(&s, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 19, 22, 30)
        );
        // Sama dengan now / sudah lewat: bukan "strictly after" -> None.
        assert_eq!(
            initial_next_run(&s, at(2026, 12, 19, 22, 30)).unwrap(),
            None
        );
        assert_eq!(
            initial_next_run(&s, at(2026, 12, 19, 22, 31)).unwrap(),
            None
        );
        assert_eq!(
            next_after(
                &s,
                at(2026, 12, 19, 22, 30),
                at(2026, 12, 19, 22, 30) + secs(5)
            )
            .unwrap(),
            None
        );
        // at sudah lewat: validate tetap Ok (struktural); initial -> None.
        assert!(validate(&s, at(2026, 12, 20, 0, 0)).is_ok());
        assert_eq!(initial_next_run(&s, at(2026, 12, 20, 0, 0)).unwrap(), None);
    }

    #[test]
    fn once_until_and_remaining_rules() {
        let mut s = once(2026, 12, 19, 22, 30);
        s.until = Some(at(2026, 12, 19, 22, 30)); // inklusif
        assert_eq!(
            initial(&s, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 19, 22, 30)
        );
        s.until = Some(at(2026, 12, 19, 22, 29));
        assert_eq!(initial_next_run(&s, at(2026, 12, 19, 22, 0)).unwrap(), None);
        s.until = None;
        s.remaining = Some(1);
        assert_eq!(
            initial(&s, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 19, 22, 30)
        );
        s.remaining = Some(0);
        assert_eq!(initial_next_run(&s, at(2026, 12, 19, 22, 0)).unwrap(), None);
        let now = at(2026, 12, 19, 22, 0);
        assert!(validate(&s, now).is_err());
        s.remaining = Some(2);
        assert!(validate(&s, now).unwrap_err().contains("remaining"));
        assert!(initial_next_run(&s, now).is_err());
        assert!(validate(&spec(ScheduleKind::Once), now)
            .unwrap_err()
            .contains("at"));
    }

    // ----- Interval --------------------------------------------------------

    #[test]
    fn interval_initial_and_subsecond_anchor() {
        let s = interval(600);
        assert_eq!(
            initial(&s, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 19, 22, 10)
        );
        // now ber-fraksi: hasil = now + interval (strictly > now); format DB
        // memotong komponen sub-detik ke bawah.
        let now_frac = at(2026, 12, 19, 22, 0) + ChronoDuration::milliseconds(500);
        let got = initial(&s, now_frac);
        assert_eq!(got, now_frac + secs(600));
        assert_eq!(format_local(&got), "2026-12-19 22:10:00");
        assert!(got > now_frac);
        let now_late = at(2026, 12, 19, 22, 0) + ChronoDuration::milliseconds(900);
        let got = initial(&interval(1), now_late);
        assert_eq!(got, now_late + secs(1));
        assert!(got > now_late);
    }

    #[test]
    fn interval_next_after_preserves_phase() {
        let s = interval(600);
        let prev = at(2026, 12, 19, 10, 0);
        for (now, expected) in [
            (at(2026, 12, 19, 10, 0), at(2026, 12, 19, 10, 10)),
            (at(2026, 12, 19, 10, 0) + secs(5), at(2026, 12, 19, 10, 10)),
            (at(2026, 12, 19, 10, 9) + secs(59), at(2026, 12, 19, 10, 10)),
            (at(2026, 12, 19, 10, 10), at(2026, 12, 19, 10, 20)),
            (at(2026, 12, 19, 10, 10) + secs(1), at(2026, 12, 19, 10, 20)),
            (at(2026, 12, 19, 10, 25), at(2026, 12, 19, 10, 30)),
        ] {
            assert_eq!(next(&s, prev, now), expected, "now {now}");
        }
    }

    #[test]
    fn interval_next_after_downtime_and_early_run() {
        // Downtime 24,5 jam: fase tetap :00 -> lompat ke 11:00.
        let s = interval(3_600);
        assert_eq!(
            next(&s, at(2026, 12, 19, 10, 0), at(2026, 12, 20, 10, 30)),
            at(2026, 12, 20, 11, 0)
        );
        // Downtime bertahun-tahun (2020 -> 2026): O(1), hasil 22:01:00.
        assert_eq!(
            next(
                &interval(60),
                at(2020, 1, 1, 0, 0),
                at(2026, 12, 19, 22, 0) + secs(30)
            ),
            at(2026, 12, 19, 22, 1)
        );
        // Manual lebih awal: k = 1, hasil > previous_next.
        assert_eq!(
            next(&s, at(2026, 12, 19, 10, 0), at(2026, 12, 19, 9, 50)),
            at(2026, 12, 19, 11, 0)
        );
    }

    #[test]
    fn interval_until_boundaries() {
        let mut s = interval(600);
        let prev = at(2026, 12, 19, 10, 0);
        let now = prev + secs(5);
        s.until = Some(at(2026, 12, 19, 10, 10)); // inklusif
        assert_eq!(next(&s, prev, now), at(2026, 12, 19, 10, 10));
        s.until = Some(at(2026, 12, 19, 10, 9) + secs(59));
        assert_eq!(next_after(&s, prev, now).unwrap(), None);
        let now0 = at(2026, 12, 19, 22, 0);
        let mut s2 = interval(600);
        s2.until = Some(at(2026, 12, 19, 22, 10));
        assert_eq!(initial(&s2, now0), at(2026, 12, 19, 22, 10));
        s2.until = Some(at(2026, 12, 19, 22, 9) + secs(59));
        assert_eq!(initial_next_run(&s2, now0).unwrap(), None);
    }

    // ----- Daily -----------------------------------------------------------

    #[test]
    fn daily_before_at_after_slot() {
        let s = daily("07:00");
        assert_eq!(
            initial(&s, at(2026, 12, 19, 6, 59) + secs(59)),
            at(2026, 12, 19, 7, 0)
        );
        assert_eq!(initial(&s, at(2026, 12, 19, 7, 0)), at(2026, 12, 20, 7, 0));
        assert_eq!(
            initial(&s, at(2026, 12, 19, 7, 0) + secs(1)),
            at(2026, 12, 20, 7, 0)
        );
        assert_eq!(initial(&s, at(2026, 12, 19, 22, 0)), at(2026, 12, 20, 7, 0));
        assert_eq!(initial(&s, at(2026, 12, 31, 23, 59)), at(2027, 1, 1, 7, 0));
    }

    #[test]
    fn daily_next_after_late_and_early_run() {
        let s = daily("07:00");
        let prev = at(2026, 12, 20, 7, 0);
        // Tepat setelah slot: jangan ulangi slot yang sama.
        assert_eq!(next(&s, prev, prev + secs(5)), at(2026, 12, 21, 7, 0));
        // Manual lebih awal (19 Des): lewati slot 20 Des -> 21 Des.
        assert_eq!(
            next(&s, prev, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 21, 7, 0)
        );
        // Terlambat jauh -> 22 Des.
        assert_eq!(
            next(&s, prev, at(2026, 12, 21, 8, 0)),
            at(2026, 12, 22, 7, 0)
        );
        // Sub-detik setelah slot.
        let now_frac = prev + ChronoDuration::milliseconds(1);
        assert_eq!(next(&s, prev, now_frac), at(2026, 12, 21, 7, 0));
    }

    #[test]
    fn daily_until_and_validation() {
        let mut s = daily("07:00");
        let now = at(2026, 12, 19, 22, 0);
        s.until = Some(at(2026, 12, 20, 7, 0)); // inklusif
        assert_eq!(initial(&s, now), at(2026, 12, 20, 7, 0));
        s.until = Some(at(2026, 12, 20, 6, 59) + secs(59));
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        // next_after: kandidat 21 Des melewati until 20 Des 07:00 -> None.
        s.until = Some(at(2026, 12, 20, 7, 0));
        let prev = at(2026, 12, 20, 7, 0);
        assert_eq!(next_after(&s, prev, at(2026, 12, 20, 8, 0)).unwrap(), None);
        s.until = Some(at(2026, 12, 21, 7, 0));
        assert_eq!(
            next(&s, prev, at(2026, 12, 20, 8, 0)),
            at(2026, 12, 21, 7, 0)
        );
        assert!(validate(&spec(ScheduleKind::Daily), now)
            .unwrap_err()
            .contains("time"));
        assert!(validate(&daily("25:00"), now)
            .unwrap_err()
            .contains("jam 25"));
        assert!(validate(&daily("07:60"), now).is_err());
        assert!(validate(&daily("7:00"), now).is_ok());
        assert!(initial_next_run(&daily("25:00"), now).is_err());
    }

    // ----- Weekdays --------------------------------------------------------

    #[test]
    fn weekdays_friday_to_monday_and_validation() {
        let s = weekdays("07:00");
        // Jumat 25 Des 2026 setelah slot -> Senin 28 Des 2026.
        assert_eq!(initial(&s, at(2026, 12, 25, 8, 0)), at(2026, 12, 28, 7, 0));
        assert_eq!(initial(&s, at(2026, 12, 25, 6, 0)), at(2026, 12, 25, 7, 0));
        assert_eq!(initial(&s, at(2026, 12, 25, 7, 0)), at(2026, 12, 28, 7, 0));
        assert_eq!(initial(&s, at(2026, 12, 26, 10, 0)), at(2026, 12, 28, 7, 0)); // Sabtu -> Senin
        assert_eq!(initial(&s, at(2026, 12, 21, 7, 0)), at(2026, 12, 22, 7, 0)); // Senin -> Selasa
        assert_eq!(
            initial(&s, at(2026, 12, 23, 23, 59)),
            at(2026, 12, 24, 7, 0)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 24, 23, 59)),
            at(2026, 12, 25, 7, 0)
        );
        // Manual lebih awal Senin 06:00 dari slot Senin 07:00 -> Selasa.
        assert_eq!(
            next(&s, at(2026, 12, 21, 7, 0), at(2026, 12, 21, 6, 0)),
            at(2026, 12, 22, 7, 0)
        );
        assert_eq!(
            next(&s, at(2026, 12, 25, 7, 0), at(2026, 12, 25, 7, 0) + secs(1)),
            at(2026, 12, 28, 7, 0)
        );
        assert!(validate(&spec(ScheduleKind::Weekdays), at(2026, 12, 19, 22, 0)).is_err());
    }

    // ----- Weekly ----------------------------------------------------------

    #[test]
    fn weekly_multi_day_single_day_and_normalization() {
        let s = weekly("08:00", &[1, 3, 5]); // Senin, Rabu, Jumat
        assert_eq!(initial(&s, at(2026, 12, 19, 22, 0)), at(2026, 12, 21, 8, 0)); // Sabtu -> Senin
        assert_eq!(initial(&s, at(2026, 12, 21, 7, 0)), at(2026, 12, 21, 8, 0));
        assert_eq!(initial(&s, at(2026, 12, 21, 8, 0)), at(2026, 12, 23, 8, 0));
        assert_eq!(initial(&s, at(2026, 12, 23, 8, 0)), at(2026, 12, 25, 8, 0));
        assert_eq!(initial(&s, at(2026, 12, 25, 8, 0)), at(2026, 12, 28, 8, 0)); // Jumat -> Senin
                                                                                 // Manual lebih awal: lewati slot Rabu yang sama.
        assert_eq!(
            next(&s, at(2026, 12, 23, 8, 0), at(2026, 12, 23, 7, 0)),
            at(2026, 12, 25, 8, 0)
        );
        // Satu hari: Minggu.
        let sun = weekly("08:00", &[7]);
        assert_eq!(
            initial(&sun, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 20, 8, 0)
        );
        assert_eq!(
            initial(&sun, at(2026, 12, 20, 8, 0)),
            at(2026, 12, 27, 8, 0)
        );
        // Input tak terurut/duplikat dinormalkan: [5,1,5] = Senin & Jumat.
        let dup = weekly("08:00", &[5, 1, 5]);
        assert_eq!(
            initial(&dup, at(2026, 12, 19, 22, 0)),
            at(2026, 12, 21, 8, 0)
        );
        assert_eq!(
            initial(&dup, at(2026, 12, 22, 10, 0)),
            at(2026, 12, 25, 8, 0)
        );
    }

    #[test]
    fn weekly_validation_errors() {
        let now = at(2026, 12, 19, 22, 0);
        assert!(validate(&weekly("08:00", &[]), now)
            .unwrap_err()
            .contains("weekdays"));
        assert!(validate(&weekly("08:00", &[0]), now)
            .unwrap_err()
            .contains("rentang 1-7"));
        assert!(validate(&weekly("08:00", &[1, 8]), now)
            .unwrap_err()
            .contains("rentang 1-7"));
        assert!(validate(&weekly("25:00", &[1]), now).is_err());
        assert!(validate(&spec(ScheduleKind::Weekly), now).is_err());
        // Duplikat/tak terurut tetap valid dan dinormalkan: [3,1,3] = Senin & Rabu.
        let mut s = weekly("08:00", &[1, 3]);
        s.weekdays = vec![3, 1, 3];
        assert!(validate(&s, now).is_ok());
        assert_eq!(initial(&s, at(2026, 12, 22, 10, 0)), at(2026, 12, 23, 8, 0));
    }

    // ----- Monthly ---------------------------------------------------------

    #[test]
    fn monthly_day31_skips_short_months() {
        let s = monthly("09:00", 31);
        for (now, expected) in [
            (at(2027, 1, 31, 10, 0), at(2027, 3, 31, 9, 0)), // Feb dilewati
            (at(2027, 3, 31, 9, 0), at(2027, 5, 31, 9, 0)),  // Apr dilewati
            (at(2027, 2, 1, 0, 0), at(2027, 3, 31, 9, 0)),
            (at(2027, 4, 1, 0, 0), at(2027, 5, 31, 9, 0)),
            (at(2027, 5, 31, 9, 0), at(2027, 7, 31, 9, 0)), // Jun dilewati
            (at(2027, 7, 31, 9, 0), at(2027, 8, 31, 9, 0)),
            (at(2027, 8, 31, 9, 0), at(2027, 10, 31, 9, 0)), // Sep dilewati
            (at(2027, 10, 31, 9, 0), at(2027, 12, 31, 9, 0)), // Nov dilewati
            (at(2027, 12, 31, 9, 0), at(2028, 1, 31, 9, 0)),
        ] {
            assert_eq!(initial(&s, now), expected, "now {now}");
        }
    }

    #[test]
    fn monthly_day30_day1_and_leap_day29() {
        let d30 = monthly("09:00", 30);
        assert_eq!(initial(&d30, at(2027, 2, 1, 0, 0)), at(2027, 3, 30, 9, 0)); // Feb tak punya 30
        assert_eq!(initial(&d30, at(2027, 1, 30, 10, 0)), at(2027, 3, 30, 9, 0));
        assert_eq!(
            initial(&d30, at(2026, 12, 31, 10, 0)),
            at(2027, 1, 30, 9, 0)
        );

        let first = monthly("09:00", 1);
        assert_eq!(
            initial(&first, at(2026, 12, 19, 22, 0)),
            at(2027, 1, 1, 9, 0)
        );
        assert_eq!(initial(&first, at(2027, 1, 1, 9, 0)), at(2027, 2, 1, 9, 0));
        // Manual lebih awal: jangan ulangi slot 1 Jan.
        assert_eq!(
            next(&first, at(2027, 1, 1, 9, 0), at(2026, 12, 20, 10, 0)),
            at(2027, 2, 1, 9, 0)
        );

        let d29 = monthly("09:00", 29);
        // 2028 kabisat: 29 Feb ada.
        assert_eq!(initial(&d29, at(2028, 2, 1, 0, 0)), at(2028, 2, 29, 9, 0));
        assert_eq!(initial(&d29, at(2028, 2, 28, 10, 0)), at(2028, 2, 29, 9, 0));
        assert_eq!(initial(&d29, at(2028, 2, 29, 9, 0)), at(2028, 3, 29, 9, 0));
        // 2027 bukan kabisat: Feb dilewati -> 29 Mar.
        assert_eq!(initial(&d29, at(2027, 2, 1, 0, 0)), at(2027, 3, 29, 9, 0));
        assert_eq!(initial(&d29, at(2027, 2, 28, 10, 0)), at(2027, 3, 29, 9, 0));
    }

    #[test]
    fn monthly_until_and_validation() {
        let now = at(2027, 1, 31, 10, 0);
        let mut s = monthly("09:00", 31);
        s.until = Some(at(2027, 3, 31, 9, 0)); // inklusif
        assert_eq!(initial(&s, now), at(2027, 3, 31, 9, 0));
        s.until = Some(at(2027, 3, 31, 8, 59) + secs(59));
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        // next_after: kandidat 31 Mar melewati until 31 Mar 08:59:59.
        assert_eq!(next_after(&s, at(2027, 1, 31, 9, 0), now).unwrap(), None);
        s.until = Some(at(2027, 3, 31, 9, 0));
        assert_eq!(next(&s, at(2027, 1, 31, 9, 0), now), at(2027, 3, 31, 9, 0));

        let now0 = at(2026, 12, 19, 22, 0);
        assert!(validate(&monthly("09:00", 0), now0)
            .unwrap_err()
            .contains("1 dan 31"));
        assert!(validate(&monthly("09:00", 32), now0)
            .unwrap_err()
            .contains("1 dan 31"));
        let mut missing = monthly("09:00", 1);
        missing.month_day = None;
        assert!(validate(&missing, now0).unwrap_err().contains("month_day"));
        let mut no_time = monthly("09:00", 1);
        no_time.time = None;
        assert!(validate(&no_time, now0).unwrap_err().contains("time"));
    }

    // ----- Cron: validasi --------------------------------------------------

    #[test]
    fn cron_validate_accepts_and_rejects() {
        for expr in [
            "* * * * *",
            "*/5 * * * *",
            "0 7 * * 1-5",
            "0 0 1 * *",
            "0 9 15 * 1",
            "15,45 8-17 * * mon-fri",
            "0 0 1 jan,jul *",
            "0 12 * * SUN",
            "5/15 * * * *",
            "1-5/2 0 1-15/3 jan-mar mon-fri",
            "0 0 29 2 *",
            "0 0 31 2 *",
            "0 7 ? * MON",
            "0 7 15 * ?",
            "0 0 * * 7",
            "0 0 * * 0-7",
            "0 0 * * mon-sun",
            "0 0 * * 5-7",
            "0 0 * * 1/2",
            "0 0 31 4,6,9,11 *",
        ] {
            assert!(validate_cron(expr).is_ok(), "seharusnya valid: {expr:?}");
        }
        for expr in [
            "",
            "   ",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
            "* * * * 8",
            "*/0 * * * *",
            "1-5/0 * * * *",
            "5-1 * * * *",
            "1-2-3 * * * *",
            "1,,2 * * * *",
            "1, * * * *",
            ",1 * * * *",
            "/5 * * * *",
            "5/ * * * *",
            "*/x * * * *",
            "abc * * * *",
            "* * * mar-jan *",
            "0 0 * * mon-xyz",
            "0 0 * * 1/2/3",
            "0 0 * * 7-5",
            "0 0 * * fri-mon",
            "* * * * * x",
            "0 0 -1 * *",
            "0 0 1- * *",
        ] {
            let err = validate_cron(expr).unwrap_err();
            assert!(err.contains("cron"), "pesan {expr:?}: {err}");
        }
        assert!(validate_cron("60 * * * *").unwrap_err().contains("menit"));
        assert!(validate_cron("*/0 * * * *")
            .unwrap_err()
            .contains("langkah"));
        assert!(validate_cron("* * * *").unwrap_err().contains("5 field"));
    }

    // ----- Cron: perhitungan ------------------------------------------------

    #[test]
    fn cron_basic_wildcard_steps_and_seconds() {
        assert_eq!(
            initial(&cron("*/5 * * * *"), at(2026, 12, 19, 22, 12) + secs(30)),
            at(2026, 12, 19, 22, 15)
        );
        assert_eq!(
            initial(&cron("*/5 * * * *"), at(2026, 12, 19, 22, 15)),
            at(2026, 12, 19, 22, 20)
        );
        assert_eq!(
            initial(&cron("0 7 * * *"), at(2026, 12, 19, 22, 12)),
            at(2026, 12, 20, 7, 0)
        );
        assert_eq!(
            initial(&cron("0 7 * * *"), at(2026, 12, 20, 7, 0)),
            at(2026, 12, 21, 7, 0)
        );
        assert_eq!(
            initial(&cron("* * * * *"), at(2026, 12, 19, 7, 0) + secs(30)),
            at(2026, 12, 19, 7, 1)
        );
        assert_eq!(
            initial(&cron("* * * * *"), at(2026, 12, 19, 7, 0)),
            at(2026, 12, 19, 7, 1)
        );
        // Detik diabaikan: 07:00:30 -> slot 07:00 bukan "strictly after".
        let s = cron("0 7 * * *");
        assert_eq!(
            initial(&s, at(2026, 12, 19, 7, 0) + secs(30)),
            at(2026, 12, 20, 7, 0)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 6, 59) + secs(30)),
            at(2026, 12, 19, 7, 0)
        );
        assert_eq!(initial(&s, at(2026, 12, 19, 6, 59)), at(2026, 12, 19, 7, 0));
    }

    #[test]
    fn cron_next_after_does_not_repeat_slot() {
        let s = cron("0 7 * * *");
        // Tepat setelah slot -> hari berikutnya.
        assert_eq!(
            next(&s, at(2026, 12, 20, 7, 0), at(2026, 12, 20, 7, 0) + secs(5)),
            at(2026, 12, 21, 7, 0)
        );
        // Manual lebih awal: previous 20 Des 07:00, now 19 Des 22:00 -> 21 Des.
        assert_eq!(
            next(&s, at(2026, 12, 20, 7, 0), at(2026, 12, 19, 22, 0)),
            at(2026, 12, 21, 7, 0)
        );
        // Terlambat: previous 20 Des 07:00, now 21 Des 08:00 -> 22 Des.
        assert_eq!(
            next(&s, at(2026, 12, 20, 7, 0), at(2026, 12, 21, 8, 0)),
            at(2026, 12, 22, 7, 0)
        );
        // `* * * * *` dengan previous tepat 07:00 -> 07:01.
        assert_eq!(
            next(
                &cron("* * * * *"),
                at(2026, 12, 20, 7, 0),
                at(2026, 12, 20, 7, 0)
            ),
            at(2026, 12, 20, 7, 1)
        );
    }

    #[test]
    fn cron_weekday_and_month_names() {
        // Jumat 25 Des 2026 08:00 -> Senin 28 Des 2026 07:00.
        assert_eq!(
            initial(&cron("0 7 * * 1-5"), at(2026, 12, 25, 8, 0)),
            at(2026, 12, 28, 7, 0)
        );
        assert_eq!(
            initial(&cron("0 7 * * MON-FRI"), at(2026, 12, 25, 8, 0)),
            at(2026, 12, 28, 7, 0)
        );
        assert_eq!(
            initial(&cron("0 7 * * mon"), at(2026, 12, 19, 22, 12)),
            at(2026, 12, 21, 7, 0)
        );
        assert_eq!(
            initial(&cron("0 0 1 * *"), at(2026, 12, 19, 22, 12)),
            at(2027, 1, 1, 0, 0)
        );
        assert_eq!(
            initial(&cron("0 0 1 * *"), at(2027, 1, 1, 0, 0)),
            at(2027, 2, 1, 0, 0)
        );
        // Bulan dengan nama: Januari & Juli pada tanggal 1.
        assert_eq!(
            initial(&cron("0 0 1 jan,jul *"), at(2026, 12, 19, 22, 12)),
            at(2027, 1, 1, 0, 0)
        );
        assert_eq!(
            initial(&cron("0 0 1 jan,jul *"), at(2027, 1, 1, 0, 0)),
            at(2027, 7, 1, 0, 0)
        );
        // Minggu = 0 = 7 = SUN.
        for expr in ["0 0 * * sun", "0 0 * * SUN", "0 0 * * 0", "0 0 * * 7"] {
            assert_eq!(
                initial(&cron(expr), at(2026, 12, 19, 22, 12)),
                at(2026, 12, 20, 0, 0),
                "expr {expr}"
            );
        }
        // 5-7 = Jumat, Sabtu, Minggu.
        assert_eq!(
            initial(&cron("0 8 * * 5-7"), at(2026, 12, 25, 9, 0)),
            at(2026, 12, 26, 8, 0)
        );
        assert_eq!(
            initial(&cron("0 8 * * 5-7"), at(2026, 12, 26, 8, 0)),
            at(2026, 12, 27, 8, 0)
        );
        assert_eq!(
            initial(&cron("0 8 * * 5-7"), at(2026, 12, 27, 8, 0)),
            at(2027, 1, 1, 8, 0)
        );
        // mon-sun dan sun-sat = semua hari.
        assert_eq!(
            initial(&cron("0 8 * * mon-sun"), at(2026, 12, 19, 22, 12)),
            at(2026, 12, 20, 8, 0)
        );
        assert_eq!(
            initial(&cron("0 8 * * sun-sat"), at(2026, 12, 19, 22, 12)),
            at(2026, 12, 20, 8, 0)
        );
        // 1/2 pada hari = Senin, Rabu, Jumat.
        assert_eq!(
            initial(&cron("0 8 * * 1/2"), at(2026, 12, 22, 10, 0)),
            at(2026, 12, 23, 8, 0)
        );
    }

    #[test]
    fn cron_lists_ranges_and_steps() {
        let s = cron("15,45 8-17 * * *");
        assert_eq!(
            initial(&s, at(2026, 12, 19, 8, 10)),
            at(2026, 12, 19, 8, 15)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 8, 15)),
            at(2026, 12, 19, 8, 45)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 8, 45)),
            at(2026, 12, 19, 9, 15)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 17, 45)),
            at(2026, 12, 20, 8, 15)
        );
        let s = cron("5/15 * * * *"); // 5,20,35,50
        assert_eq!(
            initial(&s, at(2026, 12, 19, 10, 0)),
            at(2026, 12, 19, 10, 5)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 10, 5)),
            at(2026, 12, 19, 10, 20)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 10, 20)),
            at(2026, 12, 19, 10, 35)
        );
        assert_eq!(
            initial(&s, at(2026, 12, 19, 10, 50)),
            at(2026, 12, 19, 11, 5)
        );
        // 1-15/3 pada tanggal: 1,4,7,10,13 (16 tidak match).
        let s = cron("0 0 1-15/3 * *");
        assert_eq!(initial(&s, at(2026, 12, 2, 0, 0)), at(2026, 12, 4, 0, 0));
        assert_eq!(initial(&s, at(2026, 12, 13, 0, 0)), at(2027, 1, 1, 0, 0));
    }

    #[test]
    fn cron_dom_dow_vixie_or() {
        // Tanggal 15 ATAU Senin.
        let s = cron("0 9 15 * 1");
        assert_eq!(
            initial(&s, at(2026, 12, 19, 22, 12)),
            at(2026, 12, 21, 9, 0)
        ); // Senin 21 Des
        assert_eq!(initial(&s, at(2027, 1, 12, 10, 0)), at(2027, 1, 15, 9, 0)); // tanggal 15 (Jumat)
        assert_eq!(initial(&s, at(2027, 1, 16, 10, 0)), at(2027, 1, 18, 9, 0)); // Senin 18
        assert_eq!(initial(&s, at(2027, 1, 15, 9, 0)), at(2027, 1, 18, 9, 0));
        // Hanya tanggal 15 / hanya Senin.
        assert_eq!(
            initial(&cron("0 9 15 * *"), at(2027, 1, 1, 0, 0)),
            at(2027, 1, 15, 9, 0)
        );
        assert_eq!(
            initial(&cron("0 9 * * 1"), at(2027, 1, 12, 10, 0)),
            at(2027, 1, 18, 9, 0)
        );
        // `*/2` dihitung dibatasi (bukan bare `*`) -> OR: tanggal ganjil ATAU
        // Senin; 13 Jan 2027 ganjil -> menang.
        assert_eq!(
            initial(&cron("0 9 */2 * 1"), at(2027, 1, 12, 10, 0)),
            at(2027, 1, 13, 9, 0)
        );
        // `?` = wildcard: dom `?` -> hanya Senin; dow `?` -> hanya tanggal 15.
        assert_eq!(
            initial(&cron("0 7 ? * MON"), at(2026, 12, 19, 22, 12)),
            at(2026, 12, 21, 7, 0)
        );
        assert_eq!(
            initial(&cron("0 7 15 * ?"), at(2026, 12, 19, 22, 12)),
            at(2027, 1, 15, 7, 0)
        );
    }

    #[test]
    fn cron_impossible_and_leap_day() {
        // Mustahil: 31 Februari. Valid secara sintaks, tapi tidak pernah cocok.
        let s = cron("0 0 31 2 *");
        let now = at(2026, 12, 19, 22, 0);
        assert!(validate_cron("0 0 31 2 *").is_ok());
        assert!(validate(&s, now).is_ok());
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        assert_eq!(next_after(&s, now, now).unwrap(), None);
        assert_eq!(
            initial_next_run(&cron("0 0 31 4,6,9,11 *"), now).unwrap(),
            None
        );
        // 29 Februari: 2028 kabisat, 2027 tidak.
        let s = cron("0 12 29 2 *");
        assert_eq!(initial(&s, at(2026, 12, 19, 22, 0)), at(2028, 2, 29, 12, 0));
        assert_eq!(initial(&s, at(2027, 3, 1, 10, 0)), at(2028, 2, 29, 12, 0));
        assert_eq!(initial(&s, at(2028, 2, 29, 12, 0)), at(2032, 2, 29, 12, 0));
        // Melewati tahun abad non-kabisat 2100: 2096 -> 2104 (8 tahun, dalam horizon).
        assert_eq!(initial(&s, at(2096, 3, 1, 10, 0)), at(2104, 2, 29, 12, 0));
    }

    #[test]
    fn cron_until_and_remaining() {
        let mut s = cron("0 7 * * *");
        let now = at(2026, 12, 19, 22, 0);
        s.until = Some(at(2026, 12, 20, 7, 0)); // inklusif
        assert_eq!(initial(&s, now), at(2026, 12, 20, 7, 0));
        s.until = Some(at(2026, 12, 20, 6, 59) + secs(59));
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        // next_after: kandidat 21 Des melewati until 20 Des 07:00.
        s.until = Some(at(2026, 12, 20, 7, 0));
        let prev = at(2026, 12, 20, 7, 0);
        assert_eq!(next_after(&s, prev, at(2026, 12, 20, 8, 0)).unwrap(), None);
        s.until = Some(at(2026, 12, 21, 7, 0));
        assert_eq!(
            next(&s, prev, at(2026, 12, 20, 8, 0)),
            at(2026, 12, 21, 7, 0)
        );
        // remaining: Some(0) -> None di initial & next_after; Some(1) tidak memblokir.
        let mut s = cron("0 7 * * *");
        s.remaining = Some(0);
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        assert_eq!(next_after(&s, prev, at(2026, 12, 20, 8, 0)).unwrap(), None);
        s.remaining = Some(1);
        assert_eq!(initial(&s, now), at(2026, 12, 20, 7, 0));
    }

    // ----- Validasi & sisa / remaining lintas jenis --------------------------

    #[test]
    fn validate_remaining_and_misc() {
        let now = at(2026, 12, 19, 22, 0);
        let mut s = daily("07:00");
        s.remaining = Some(0);
        assert!(validate(&s, now).unwrap_err().contains("remaining"));
        assert_eq!(initial_next_run(&s, now).unwrap(), None);
        s.remaining = Some(1);
        assert!(validate(&s, now).is_ok());
        assert_eq!(initial(&s, now), at(2026, 12, 20, 7, 0));
        // next_after mengabaikan remaining Some(1): tetap hitung waktu berikutnya.
        let prev = at(2026, 12, 20, 7, 0);
        assert_eq!(next(&s, prev, prev + secs(5)), at(2026, 12, 21, 7, 0));
        let mut iv = interval(600);
        iv.remaining = Some(0);
        assert_eq!(initial_next_run(&iv, now).unwrap(), None);
        iv.remaining = Some(1);
        assert_eq!(initial(&iv, now), at(2026, 12, 19, 22, 10));
        assert_eq!(
            next(
                &iv,
                at(2026, 12, 19, 22, 10),
                at(2026, 12, 19, 22, 10) + secs(5)
            ),
            at(2026, 12, 19, 22, 20)
        );
        // next_after untuk Once selalu None, bahkan tanpa `at` (tidak valid untuk initial).
        assert_eq!(
            next_after(&spec(ScheduleKind::Once), now, now).unwrap(),
            None
        );
    }

    #[test]
    fn initial_and_next_after_error_on_invalid_specs() {
        let now = at(2026, 12, 19, 22, 0);
        for bad in [
            spec(ScheduleKind::Once),
            spec(ScheduleKind::Interval),
            interval(0),
            interval(-10),
            interval(31_622_400),
            spec(ScheduleKind::Daily),
            daily("25:00"),
            spec(ScheduleKind::Weekdays),
            spec(ScheduleKind::Weekly),
            weekly("08:00", &[]),
            weekly("08:00", &[0]),
            spec(ScheduleKind::Monthly),
            monthly("09:00", 0),
            monthly("09:00", 32),
            spec(ScheduleKind::Cron),
            cron("not a cron"),
            cron("* * * *"),
        ] {
            assert!(
                initial_next_run(&bad, now).is_err(),
                "initial seharusnya error: {bad:?}"
            );
            // Once tanpa `at` tetap Ok(None) di next_after (Once selalu None).
            if bad.kind != ScheduleKind::Once {
                assert!(
                    next_after(&bad, now, now).is_err(),
                    "next_after seharusnya error: {bad:?}"
                );
            }
        }
    }

    // ----- Deskripsi --------------------------------------------------------

    #[test]
    fn describe_once_and_interval() {
        assert_eq!(
            describe(&once(2026, 12, 19, 22, 30)),
            "sekali pada 2026-12-19 22:30"
        );
        assert_eq!(
            describe(&spec(ScheduleKind::Once)),
            "sekali (waktu belum diatur)"
        );
        for (secs_in, expected) in [
            (10 * 60, "setiap 10 menit"),
            (60, "setiap 1 menit"),
            (3_600, "setiap 1 jam"),
            (7_200, "setiap 2 jam"),
            (86_400, "setiap 1 hari"),
            (172_800, "setiap 2 hari"),
            (45, "setiap 45 detik"),
            (90, "setiap 90 detik"),
            (5_400, "setiap 90 menit"),
            (3_601, "setiap 3601 detik"),
            (604_800, "setiap 7 hari"),
        ] {
            assert_eq!(describe(&interval(secs_in)), expected, "interval {secs_in}");
        }
        assert_eq!(
            describe(&spec(ScheduleKind::Interval)),
            "setiap (interval tidak valid)"
        );
        assert_eq!(describe(&interval(0)), "setiap (interval tidak valid)");
        assert_eq!(describe(&interval(-5)), "setiap (interval tidak valid)");
        let mut s = once(2026, 12, 19, 22, 30);
        s.until = Some(at(2026, 12, 20, 0, 0));
        assert_eq!(
            describe(&s),
            "sekali pada 2026-12-19 22:30; sampai 2026-12-20 00:00"
        );
    }

    #[test]
    fn describe_daily_weekly_weekdays_monthly_cron() {
        assert_eq!(describe(&daily("07:00")), "setiap hari pukul 07:00");
        assert_eq!(describe(&daily("7:05")), "setiap hari pukul 07:05");
        assert_eq!(describe(&daily("07:30:00")), "setiap hari pukul 07:30");
        assert_eq!(
            describe(&weekly("08:00", &[1, 3])),
            "setiap Senin, Rabu pukul 08:00"
        );
        // Urut & unik: [5,1,3,3] -> Senin, Rabu, Jumat.
        assert_eq!(
            describe(&weekly("08:00", &[5, 1, 3, 3])),
            "setiap Senin, Rabu, Jumat pukul 08:00"
        );
        assert_eq!(
            describe(&weekly("08:00", &[7])),
            "setiap Minggu pukul 08:00"
        );
        assert_eq!(
            describe(&weekdays("07:00")),
            "setiap hari kerja (Senin–Jumat) pukul 07:00"
        );
        assert_eq!(
            describe(&monthly("09:00", 1)),
            "setiap tanggal 1 pukul 09:00"
        );
        assert_eq!(
            describe(&monthly("09:00", 31)),
            "setiap tanggal 31 pukul 09:00"
        );
        assert_eq!(describe(&cron("0 7 * * 1-5")), "cron `0 7 * * 1-5`");
        assert_eq!(describe(&cron("  0  9  15 * 1 ")), "cron `0  9  15 * 1`");
    }

    #[test]
    fn describe_suffixes_and_missing_fields() {
        let mut s = daily("07:00");
        s.until = Some(at(2026, 12, 31, 23, 59));
        s.remaining = Some(5);
        assert_eq!(
            describe(&s),
            "setiap hari pukul 07:00; sampai 2026-12-31 23:59; sisa 5 kali"
        );
        let mut s = daily("07:00");
        s.remaining = Some(1);
        assert_eq!(describe(&s), "setiap hari pukul 07:00; sisa 1 kali");
        // Field kurang/tak valid: tidak panik, tetap menghasilkan string.
        for s in [
            ScheduleSpec::default(),
            spec(ScheduleKind::Daily),
            daily("bukan-jam"),
            spec(ScheduleKind::Weekly),
            weekly("08:00", &[0, 8, 99]),
            spec(ScheduleKind::Monthly),
            monthly("09:00", 0),
            spec(ScheduleKind::Cron),
            cron("   "),
            spec(ScheduleKind::Weekdays),
        ] {
            assert!(!describe(&s).is_empty(), "deskripsi kosong untuk {s:?}");
        }
        assert!(describe(&weekly("08:00", &[])).contains("belum diatur"));
        assert!(describe(&spec(ScheduleKind::Cron)).contains("`?`"));
    }

    // ----- DST & lintas zona -------------------------------------------------

    #[test]
    fn dst_transitions_do_not_panic_or_loop() {
        // 2026-03-08 (US spring-forward, 02:xx bisa hilang) dan 2026-11-01
        // (US fall-back, 01:xx bisa ambigu). Uji TZ-agnostik: hasil valid,
        // strictly after, jam benar, tidak loop.
        for base in [
            at(2026, 3, 7, 23, 30),
            at(2026, 3, 8, 1, 30),
            at(2026, 10, 31, 23, 30),
            at(2026, 11, 1, 0, 30),
        ] {
            // Daily 02:30: di zona gap bisa lompat ke besok; di WIB/UTC hari yang sama.
            let n = initial(&daily("02:30"), base);
            assert!(
                n > base
                    && n.format("%H:%M").to_string() == "02:30"
                    && n <= base + ChronoDuration::days(2),
                "daily 02:30 dari {base}: {n}"
            );
            // Daily 07:00: selalu ada di hari yang sama atau berikutnya.
            let n = initial(&daily("07:00"), base);
            assert!(
                n > base
                    && n.format("%H:%M").to_string() == "07:00"
                    && n <= base + ChronoDuration::days(1)
            );
            // Cron 07:00: sama.
            let n = initial(&cron("0 7 * * *"), base);
            assert!(
                n > base
                    && n.format("%H:%M").to_string() == "07:00"
                    && n <= base + ChronoDuration::days(1)
            );
            // Weekly Minggu 07:00 (8 Mar 2026 = Minggu): gap tidak boleh bikin loop.
            let n = initial(&weekly("07:00", &[7]), base);
            assert!(
                n > base && n <= base + ChronoDuration::days(8),
                "weekly Minggu dari {base}: {n}"
            );
        }
        // parse_datetime untuk waktu yang mungkin gap/ambigu tidak panik.
        for raw in [
            "2026-03-08 02:30:00",
            "2026-11-01 01:30:00",
            "2026-03-08T02:30:00",
            "2026-11-01T01:30:00",
        ] {
            let dt = parse_datetime(raw).unwrap_or_else(|e| panic!("parse {raw}: {e}"));
            assert_eq!(
                format_local(&parse_local(&format_local(&dt)).unwrap()),
                format_local(&dt)
            );
        }
    }
}
