#!/usr/bin/env python3
"""Xyrion built-in skill: jam dan tanggal lokal.

Kontrak: stdin = objek JSON argumen (boleh kosong / {}), stdout = teks hasil.
Tidak butuh jaringan dan tidak butuh paket di luar stdlib.
"""

import json
import sys
from datetime import datetime

HARI_ID = ["Senin", "Selasa", "Rabu", "Kamis", "Jumat", "Sabtu", "Minggu"]
BULAN_ID = [
    "Januari", "Februari", "Maret", "April", "Mei", "Juni",
    "Juli", "Agustus", "September", "Oktober", "November", "Desember",
]
HARI_EN = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"]
BULAN_EN = [
    "January", "February", "March", "April", "May", "June",
    "July", "August", "September", "October", "November", "December",
]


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
        fail('Argumen harus berupa objek JSON, misalnya {"format": "..."}.')
    return data


def tz_label(now):
    """Label zona waktu yang ramah: WIB/WITA/WIT atau singkatan lokal, selain itu UTC+HH:MM."""
    offset = now.utcoffset()
    if offset is None:
        return "waktu lokal"
    name = (now.tzname() or "").strip()
    # Singkatan seperti WIB, WITA, WIT, JST, CET dipakai apa adanya.
    if name and name[0] not in "+-" and name.upper() != "UTC":
        return name.upper() if len(name) <= 4 else name
    seconds = int(offset.total_seconds())
    if seconds == 0:
        return "UTC"
    sign = "+" if seconds >= 0 else "-"
    total = abs(seconds)
    return f"UTC{sign}{total // 3600:02d}:{(total % 3600) // 60:02d}"


def main():
    read_args()  # skill ini tidak punya parameter; tetap validasi kontrak stdin
    now = datetime.now().astimezone()
    label = tz_label(now)

    hari_id = HARI_ID[now.weekday()]
    bulan_id = BULAN_ID[now.month - 1]
    hari_en = HARI_EN[now.weekday()]
    bulan_en = BULAN_EN[now.month - 1]

    print(f"Sekarang: {hari_id}, {now.day} {bulan_id} {now.year}, pukul {now:%H.%M} {label}")
    print(f"Now: {hari_en}, {now.day} {bulan_en} {now.year}, {now:%H:%M} {label}")
    print(f"ISO 8601: {now.isoformat(timespec='seconds')}")


if __name__ == "__main__":
    main()
