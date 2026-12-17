#!/usr/bin/env python3
"""Xyrion built-in skill: cuaca terkini dan suhu harian (Open-Meteo, tanpa API key).

Kontrak: stdin = objek JSON argumen, stdout = teks hasil, exit != 0 + stderr = error.
Hanya memakai stdlib. Parameter:
  kota (string, opsional; default "Jakarta")
"""

import json
import sys
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime

GEOCODE_API = "https://geocoding-api.open-meteo.com/v1/search"
FORECAST_API = "https://api.open-meteo.com/v1/forecast"
HTTP_TIMEOUT_S = 12
DEFAULT_KOTA = "Jakarta"

# Kode cuaca WMO (weather_code Open-Meteo) -> deskripsi singkat Indonesia.
WMO = {
    0: "Cerah",
    1: "Sebagian besar cerah",
    2: "Berawan sebagian",
    3: "Mendung",
    45: "Berkabut",
    48: "Kabut beku",
    51: "Gerimis ringan",
    53: "Gerimis sedang",
    55: "Gerimis lebat",
    56: "Gerimis beku ringan",
    57: "Gerimis beku lebat",
    61: "Hujan ringan",
    63: "Hujan sedang",
    65: "Hujan lebat",
    66: "Hujan beku ringan",
    67: "Hujan beku lebat",
    71: "Salju ringan",
    73: "Salju sedang",
    75: "Salju lebat",
    77: "Butiran salju",
    80: "Hujan shower ringan",
    81: "Hujan shower sedang",
    82: "Hujan shower lebat",
    85: "Hujan salju shower ringan",
    86: "Hujan salju shower lebat",
    95: "Badai petir",
    96: "Badai petir dengan hujan es ringan",
    99: "Badai petir dengan hujan es lebat",
}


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


def http_get_json(url, label, hint=""):
    req = urllib.request.Request(
        url,
        headers={
            "User-Agent": "Xyrion/0.1 (built-in skill cuaca)",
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
            detail = as_text(payload.get("reason") or payload.get("message") or payload.get("error"))
        except Exception:
            detail = ""
        fail(f"Layanan {label} mengembalikan HTTP {exc.code}: {detail or exc.reason}. {hint}".strip())
    except urllib.error.URLError as exc:
        fail(
            f"Tidak dapat terhubung ke {label}: {exc.reason}. "
            "Periksa koneksi internet lalu coba lagi."
        )
    except (TimeoutError, OSError) as exc:
        fail(f"Waktu habis atau gangguan jaringan saat menghubungi {label}: {exc}. Coba lagi.")
    try:
        payload = json.loads(body)
    except json.JSONDecodeError:
        fail(f"Respons {label} bukan JSON yang valid (mungkin layanan sedang gangguan). Coba lagi nanti.")
    if isinstance(payload, dict) and payload.get("error"):
        reason = as_text(payload.get("reason")) or "permintaan ditolak"
        fail(f"Layanan {label} menolak permintaan: {reason}. {hint}".strip())
    return payload


def fmt_num(value, digits=1):
    """Format angka dengan koma desimal gaya Indonesia, tanpa nol ekor."""
    if value is None:
        return "-"
    try:
        text = f"{float(value):.{digits}f}"
    except (TypeError, ValueError):
        return as_text(value) or "-"
    if "." in text:
        text = text.rstrip("0").rstrip(".")
    return text.replace(".", ",")


def describe(code):
    try:
        code_int = int(code)
    except (TypeError, ValueError):
        return "Tidak diketahui"
    return WMO.get(code_int, f"Kode cuaca {code_int}")


WIB_ZONES = {"Asia/Jakarta", "Asia/Pontianak"}
WITA_ZONES = {"Asia/Makassar", "Asia/Ujung_Pandang"}
WIT_ZONES = {"Asia/Jayapura"}


def tz_label(offset_seconds, tz_name):
    """Label zona waktu: WIB/WITA/WIT hanya untuk zona Indonesia, selain itu UTC+HH:MM."""
    name = as_text(tz_name)
    if name in WIB_ZONES:
        return "WIB"
    if name in WITA_ZONES:
        return "WITA"
    if name in WIT_ZONES:
        return "WIT"
    try:
        seconds = int(offset_seconds)
    except (TypeError, ValueError):
        return name or "waktu setempat"
    if seconds == 0:
        return "UTC"
    sign = "+" if seconds >= 0 else "-"
    total = abs(seconds)
    return f"UTC{sign}{total // 3600:02d}:{(total % 3600) // 60:02d}"


def format_time(raw, label):
    raw = as_text(raw)
    if not raw:
        return f"waktu setempat ({label})"
    try:
        dt = datetime.fromisoformat(raw)
        return f"{dt:%d-%m-%Y %H:%M} {label}"
    except ValueError:
        return f"{raw} {label}"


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

    # 1) Geocoding: nama kota -> koordinat.
    geo_url = GEOCODE_API + "?" + urllib.parse.urlencode(
        {"name": kota, "count": 1, "language": "id", "format": "json"}
    )
    geo = http_get_json(geo_url, "Open-Meteo Geocoding")
    results = geo.get("results") if isinstance(geo, dict) else None
    if not results:
        fail(
            f"Kota '{kota}' tidak ditemukan. Coba nama kota lain (mis. 'Jakarta', 'Bandung', "
            "'Surabaya') atau tambahkan nama negara, mis. 'Springfield, USA'."
        )
    place = results[0]
    latitude = place.get("latitude")
    longitude = place.get("longitude")
    if latitude is None or longitude is None:
        fail(f"Koordinat untuk kota '{kota}' tidak tersedia dari Open-Meteo.")

    name = as_text(place.get("name")) or kota
    admin1 = as_text(place.get("admin1"))
    country = as_text(place.get("country"))
    parts = [name]
    if admin1 and admin1.lower() != name.lower():
        parts.append(admin1)
    if country:
        parts.append(country)
    lokasi = ", ".join(parts)

    # 2) Forecast: cuaca saat ini + suhu maks/min hari ini.
    forecast_url = FORECAST_API + "?" + urllib.parse.urlencode(
        {
            "latitude": f"{float(latitude):.4f}",
            "longitude": f"{float(longitude):.4f}",
            "current": "temperature_2m,relative_humidity_2m,weather_code,wind_speed_10m",
            "daily": "temperature_2m_max,temperature_2m_min",
            "timezone": "auto",
            "forecast_days": 1,
        }
    )
    forecast = http_get_json(
        forecast_url,
        "Open-Meteo Forecast",
        hint="Coba lagi beberapa saat atau gunakan kota lain.",
    )
    current = forecast.get("current") if isinstance(forecast, dict) else None
    if not isinstance(current, dict):
        fail("Open-Meteo tidak mengembalikan data cuaca saat ini. Coba lagi nanti.")

    tz_name = as_text(forecast.get("timezone"))
    tz_short = tz_label(forecast.get("utc_offset_seconds"), tz_name)
    waktu = format_time(current.get("time"), tz_short)

    temp = current.get("temperature_2m")
    humidity = current.get("relative_humidity_2m")
    code = current.get("weather_code")
    wind = current.get("wind_speed_10m")

    lines = [f"Cuaca {lokasi} — {waktu}"]
    cuaca_text = describe(code)
    if code is not None:
        cuaca_text += f" (kode WMO {code})"
    lines.append(f"Sekarang  : {fmt_num(temp)}°C, {cuaca_text}")
    detail_bits = []
    if humidity is not None:
        detail_bits.append(f"kelembapan {fmt_num(humidity, 0)}%")
    if wind is not None:
        detail_bits.append(f"angin {fmt_num(wind)} km/jam")
    if detail_bits:
        lines.append("Detail    : " + ", ".join(detail_bits))

    daily = forecast.get("daily") or {}
    try:
        highs = daily.get("temperature_2m_max") or []
        lows = daily.get("temperature_2m_min") or []
        high = highs[0] if highs else None
        low = lows[0] if lows else None
        if high is not None or low is not None:
            lines.append(f"Hari ini  : maks {fmt_num(high)}°C / min {fmt_num(low)}°C")
    except (AttributeError, IndexError, TypeError):
        pass

    lines.append("")
    if kota_default:
        lines.append("Catatan: kota tidak disebutkan, jadi dipakai Jakarta sebagai default.")
    lines.append("Sumber: Open-Meteo (open-meteo.com), data gratis tanpa API key.")
    print("\n".join(lines))


if __name__ == "__main__":
    main()
