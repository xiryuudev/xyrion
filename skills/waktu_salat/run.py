#!/usr/bin/env python3
"""Xyrion built-in skill: jadwal salat lima waktu (Aladhan API, metode Kemenag RI).

Kontrak: stdin = objek JSON argumen, stdout = teks hasil, exit != 0 + stderr = error.
Hanya memakai stdlib. Parameter:
  kota    (string, opsional; default "Jakarta")
  negara  (string, opsional; default "Indonesia")
  tanggal (string "DD-MM-YYYY", opsional; default hari ini)
"""

import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime

API = "https://api.aladhan.com/v1/timingsByCity"
HTTP_TIMEOUT_S = 12
DEFAULT_KOTA = "Jakarta"
DEFAULT_NEGARA = "Indonesia"
METHOD = "20"  # 20 = Kementerian Agama Republik Indonesia (Kemenag)

HARI_ID = ["Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu", "Minggu"]
BULAN_ID = [
    "Januari", "Februari", "Maret", "April", "Mei", "Juni",
    "Juli", "Agustus", "September", "Oktober", "November", "Desember",
]
PRAYERS = [
    ("Subuh", "Fajr"),
    ("Dzuhur", "Dhuhr"),
    ("Ashar", "Asr"),
    ("Maghrib", "Maghrib"),
    ("Isya", "Isha"),
]
TANGGAL_RE = re.compile(r"^\d{2}-\d{2}-\d{4}$")


def fail(message):
    print(message, file=sys.stderr)
    sys.exit(1)


def read_args():
    raw = sys.stdin.read()
    if not raw.strip():
        return {}
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        fail(f"Argumen bukan JSON yang valid: {exc}")
    if not isinstance(data, dict):
        fail('Argumen harus berupa objek JSON, misalnya {"kota": "Jakarta"}.')
    return data


def as_text(value):
    if value is None:
        return ""
    return str(value).strip()


def http_get_json(url, label):
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "Xyrion/0.1 (built-in skill waktu_salat)",
            "Accept": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT_S) as resp:
            body = resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as exc:
        detail = ""
        try:
            payload = json.loads(exc.read().decode("utf-8", "replace"))
            raw_detail = payload.get("data") or payload.get("status") or ""
            detail = raw_detail if isinstance(raw_detail, str) else str(raw_detail)
        except Exception:
            detail = ""
        if exc.code == 503 or "geocod" in detail.lower():
            fail(
                f"Kota tidak ditemukan oleh layanan {label}, atau layanan geocoding-nya sedang sibuk "
                f"(HTTP {exc.code}). Periksa ejaan nama kota (mis. 'Jakarta', 'Bandung', 'Surabaya') "
                "lalu coba lagi beberapa saat."
            )
        fail(f"Layanan {label} mengembalikan HTTP {exc.code}: {detail or exc.reason}")
    except urllib.error.URLError as exc:
        fail(
            f"Tidak dapat terhubung ke {label}: {exc.reason}. "
            "Periksa koneksi internet lalu coba lagi."
        )
    except (TimeoutError, OSError) as exc:
        fail(f"Waktu habis atau gangguan jaringan saat menghubungi {label}: {exc}. Coba lagi.")
    try:
        return json.loads(body)
    except json.JSONDecodeError:
        fail(f"Respons {label} bukan JSON yang valid (mungkin layanan sedang gangguan). Coba lagi nanti.")


def format_tanggal_lengkap(day):
    return f"{HARI_ID[day.weekday()]}, {day.day} {BULAN_ID[day.month - 1]} {day.year}"


def prettify_city(name):
    if any(ch.isupper() for ch in name):
        return name
    return " ".join(part.capitalize() for part in name.split())


def main():
    args = read_args()
    kota_default = False
    kota = as_text(args.get("kota"))
    if not kota:
        kota = DEFAULT_KOTA
        kota_default = True
    negara = as_text(args.get("negara")) or DEFAULT_NEGARA
    tanggal = as_text(args.get("tanggal"))

    tanggal_obj = None
    path = API
    if tanggal:
        tanggal = tanggal.replace("/", "-")
        if not TANGGAL_RE.match(tanggal):
            fail('Format "tanggal" harus DD-MM-YYYY, misalnya "17-12-2026".')
        try:
            tanggal_obj = datetime.strptime(tanggal, "%d-%m-%Y").date()
        except ValueError:
            fail(f"Tanggal '{tanggal}' tidak valid. Gunakan format DD-MM-YYYY, misalnya \"17-12-2026\".")
        path = f"{API}/{tanggal}"

    url = path + "?" + urllib.parse.urlencode(
        {"city": kota, "country": negara, "method": METHOD}
    )
    payload = http_get_json(url, "Aladhan API")

    if not isinstance(payload, dict) or payload.get("code") not in (200, "200"):
        detail = payload.get("data") if isinstance(payload, dict) else payload
        fail(f"Aladhan API menolak permintaan (kode {payload.get('code') if isinstance(payload, dict) else '?'}): {detail}")

    data = payload.get("data") or {}
    timings = data.get("timings") or {}
    if not isinstance(timings, dict) or not timings:
        fail("Aladhan API tidak mengembalikan data jadwal salat untuk kota tersebut. Coba kota lain.")

    meta = data.get("meta") or {}
    tz = as_text(meta.get("timezone")) or "zona waktu setempat"
    method_name = ""
    method_info = meta.get("method")
    if isinstance(method_info, dict):
        method_name = as_text(method_info.get("name"))

    date_info = data.get("date") or {}
    readable = as_text(date_info.get("readable"))
    if readable:
        try:
            tanggal_obj = datetime.strptime(readable, "%d %b %Y").date()
        except ValueError:
            pass
    if tanggal_obj is None:
        tanggal_obj = datetime.now().astimezone().date()

    hijri = date_info.get("hijri") or {}
    hijri_text = ""
    try:
        hijri_day = as_text(hijri.get("day")).lstrip("0") or as_text(hijri.get("day"))
        hijri_month = as_text((hijri.get("month") or {}).get("en"))
        hijri_year = as_text(hijri.get("year"))
        if hijri_day and hijri_month and hijri_year:
            hijri_text = f" ({hijri_day} {hijri_month} {hijri_year} H)"
    except Exception:
        hijri_text = ""

    lines = [
        f"Jadwal Salat — {prettify_city(kota)}, {prettify_city(negara)}",
        f"Tanggal: {format_tanggal_lengkap(tanggal_obj)}{hijri_text} · zona waktu {tz}",
        "",
    ]
    for label, key in PRAYERS:
        raw_time = as_text(timings.get(key))
        clock = raw_time.split(" ")[0] if raw_time else "-"
        lines.append(f"{label:<8}: {clock}")
    lines.append("")
    if kota_default:
        lines.append("Catatan: kota tidak disebutkan, jadi dipakai Jakarta sebagai default.")
    source = "Aladhan API (api.aladhan.com)"
    if method_name:
        lines.append(f"Sumber: {source}, metode {METHOD} — {method_name}.")
    else:
        lines.append(f"Sumber: {source}, metode {METHOD} (Kemenag RI).")
    print("\n".join(lines))


if __name__ == "__main__":
    main()
