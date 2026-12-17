// Xyrion built-in skill: dadu (Rhai, sandbox — tanpa akses OS/jaringan).
// Host function yang disediakan Xyrion: random_int(min, max) -> int (inklusif).
//
// Kontrak: fn run(args) menerima map argumen (dari JSON object).
// Argumen opsional: sisi (integer 2..=1000, default 6).
// Mengembalikan string: "Dadu 6 sisi: 4".
//
// Catatan: sengaja memakai `if` terpisah (bukan rantai `else if` + try/catch)
// agar aman di parser Rhai 1.x dan tetap defensif terhadap tipe argumen.

fn run(args) {
    let sides = 6;
    if args.contains("sisi") {
        let raw = args["sisi"];
        let kind = type_of(raw);
        if kind == "i64" {
            sides = raw;
        }
        if kind == "f64" {
            sides = raw.to_int();
        }
        if kind == "string" {
            try {
                sides = parse_int(raw);
            } catch (err) {
                // String bukan angka: pakai default 6.
            }
        }
    }

    // Jaga batas aman walau argumen di luar skema.
    if sides < 2 {
        sides = 2;
    }
    if sides > 1000 {
        sides = 1000;
    }

    let roll = random_int(1, sides);
    `Dadu ${sides} sisi: ${roll}`
}
