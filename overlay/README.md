# Xyrion Overlay 2.0 + Orb (Quickshell/QML)

Visual layer for Xyrion: layer-shell overlay cards (image viewer, gallery/slides,
pointer, highlight, draw/ink, text, HUD, toast) plus the persistent holographic
orb with AI cursor, mini input bubble, context menu and card-pull choreography.
Lives in a separate `qs` process; the Rust core talks to it over JSON-lines on
`$XDG_RUNTIME_DIR/xyrion-overlay.sock` (0600).

## Run

```sh
# from the repo (lead spawns this lazily / prewarmed for window_mode="orb")
qs -p overlay --allow-duplicate
# or a materialized copy:  qs -p ~/.local/share/xyrion/tools/overlay --allow-duplicate
```

Requirements: `noctalia-qs` (Quickshell 0.0.12), Qt 6 Quick, niri (layer-shell;
wlr-layer-shell). Shader: Qt 6.12 requires precompiled `.qsb`; the compiled
`components/orb.frag.qsb` is committed next to `orb.frag`. Rebuild with
`./build_shaders.sh` (needs `qsb` from `qt6-shadertools`). If the `.qsb` is
missing or fails to load, `OrbVisual.qml` falls back to a Canvas ring renderer
(orb still works, just without the full reactor shader).

Smoke test (live niri session, takes ~45 s, restores the screen):

```sh
python3 scripts/overlay_smoke.py                  # full run + screenshots
python3 scripts/overlay_smoke.py --no-screenshots
python3 scripts/overlay_smoke.py --force          # kill other `qs -p overlay` first
```

It refuses to run while another `qs -p overlay` is alive (two layer-shell
instances fight over the socket and keyboard focus). Evidence screenshots go to
`/tmp/xyrion-v010-shots/overlay-qml/`. Input for the live test uses
`xyrion-absptr` (move/click/drag/scroll) and `ydotool` (key/type).

Env: `WAYLAND_DISPLAY` (default `wayland-1`), `NIRI_SOCKET` (auto-detected),
`XYRION_OVERLAY_REDUCED_MOTION=1` forces reduced motion at boot.

## Files

| File | Purpose |
|---|---|
| `shell.qml` | `ShellRoot` + single `PanelWindow` (layer Overlay, exclusion Ignore, dynamic `keyboardFocus` + `mask`), `SocketServer`, scene store, orb state machine/spring, card-pull choreography, key handling, timers |
| `theme/Theme.qml` | design tokens (§5.2): bg/surface/border/text/muted/accent/attention/success/error, radius, fonts, durations |
| `components/BackdropLayer.qml` | dim + vignette + spotlight-hole + click-outside catcher |
| `components/ImageViewer.qml` | interactive image viewer: wheel zoom 1–5× (cursor-anchored), drag pan, double-click / `0` / Fit reset, `+`/`−`/Fit/zoom% pill, caption, error card, card rect reporting |
| `components/GalleryViewer.qml` | gallery/slides: arrows, dots+counter, thumbnails, auto-advance (`interval_ms`), loop, progress bar, crossfade+slide+scale, `←/→`, horizontal scroll, actions via scene; **document pages (`doc_id`) add wheel zoom 1–5× cursor-anchored, drag pan, double-click/`0`/Fit reset, `+`/`−`/Fit/% pill, clipped viewport** |
| `components/PointerLayer.qml` | ring/pulse/arrow/spotlight (+ label pill, `steps` tour, `duration_ms`, clamp) |
| `components/HighlightLayer.qml` | box/ellipse stroke draw-on + 10% fill + glow + label, auto-fade |
| `components/DrawLayer.qml` | freehand strokes (smoothed, glow, draw-on, arrow, close), shapes (line/arrow/rect/ellipse/underline), `write` callouts |
| `components/TextLayer.qml` | `text` + `toast`: banner / pill / card / toast, position top/center/bottom/at, title+body, ttl |
| `components/HudLayer.qml` | bottom-centre HUD pill with label + progress bar |
| `components/ControlsBar.qml` | × close (36px), "Overlay interaktif" indicator (2 s), hint bar (3 s, re-shows on bottom hover), action buttons (≤3) |
| `components/OrbVisual.qml` | glow Canvas + reactor `ShaderEffect` (`orb.frag.qsb`) + Canvas ring fallback |
| `components/OrbTether.qml` | tether bezier (draw-on, gradient, glow, travelling pulse), 6-dot trail, 2× arrival ripple |
| `components/OrbLayer.qml` | orb hit area (orb+8px), status label pill, hover tooltip, drag/click/right-click/double-click, bubble + menu |
| `components/OrbBubble.qml` | mini input: auto-grow 1–4 line TextEdit, Mic/Stop, Kirim (disabled when empty), Buka dashboard, listening chip |
| `components/OrbMenu.qml` | right-click menu: Salah deteksi / Tadi aku panggil / Pin orb / Buka dashboard / Tutup overlay / Keluar, keyboard ↑/↓/Enter/Esc |
| `components/orb.frag` + `orb.frag.qsb` | port of the WGSL `reactor` preset (mood palettes, reactor, HUD ticks/arcs, dust, scanline, grain) to Vulkan GLSL / QSB |
| `build_shaders.sh` | compiles `orb.frag` → `orb.frag.qsb` |

## Protocol (JSON-lines, v1) — final

Core → overlay:

- `{"v":1,"id":"..","op":"ping"}` → `{id, ok:true, pong:true, v:1, reduced_motion, scene, scene_open, interactive, layers, orb_visible, orb_state, sw, sh, t}`
- `show` — `{"op":"show","scene":{mode:"interactive|passive|mixed", dim, close_on_click_outside, watchdog_ms, clear_on_new_turn, title, caption, actions:[{id,label,role?}], reduced_motion?, layers:[...]}}`
  Reply: `{id, ok:true, mode, scene_id, interactive, layers}`. Replaces any current scene (no `closed` for the replaced one). Idempotent by request `id` (same `id` while open → `idempotent:true`).
- `update` — patch scene fields from `patch` / `scene` / top-level; `layers` replaces the layer list, `layer_id`+`layer` replaces one layer. Reply `{id, ok:true, scene_id, mode, interactive, layers}`.
- `append` — `layer` (object) or `layers` (array); a layer with an `id` already present replaces it (idempotent). Reply `{id, ok:true, appended, layers, scene_id, interactive}`.
- `clear` — `all:true` (or no `layer_id`/`layer`/`layers`) closes the scene and emits `closed` reason `clear`; `layer_id:"<layer id or internal key>"` / `layers:[...]` removes layers, closing the scene with `clear` when none remain. Reply `{id, ok:true, cleared, ...}`.
- `suspend` — `{ms}` hides window+orb (and stops animation/timers) for `ms` (default 1500), then restores. Reply `{id, ok:true, suspended:true, ms}`.
- `config` — `{reduced_motion?, orb_fps?, orb_size?, accent?}`. Reply `{id, ok:true, reduced_motion, orb_fps, orb_size}`.
- `shutdown` — reply `{id, ok:true}` then quits after ~90 ms.
- `orb` — `{"op":"orb","action": ...}`:
  - `show` — `state?`, `pinned?`, `auto_hide_ms?`, `say?`, `x?`,`y?` (center), `label?`
  - `hide` / `toggle`
  - `state` — `state`: `idle|listening|thinking|speaking|executing|awaiting|error|offline|acting|arriving` (`hidden` ≡ hide); optional `say`
  - `pos` — `x`,`y` (center, clamped to 24 px safe area)
  - `pin` — `pinned?` (omit = toggle)
  - `bubble` (opens; implies `show` when hidden), `bubble_close`, `menu`, `menu_close`, `say` (`say`/`text`)
  - `act` — `x`,`y` target (logical), `label?`: shows orb if hidden, sets state `acting`, springs to target with tether/trail/ripple, holds ~2.6 s then returns to base
  - `user` — stop chasing: tether fades, orb returns to base, state `acting` → `idle`
  All orb ops reply with `{id, ok:true, visible, state, pinned, x, y, bubble, menu}` (`x`,`y` = persisted base center).

Overlay → core events:

- `{"event":"ready","v":1}` — sent on every new connection, after the socket has been chmod'ed 0600.
- `{"event":"closed","reason":"escape|click_outside|close_button|timeout|clear|action","scene_id":".."}`
- `{"event":"action","id":"..","label":".."}` (followed by `closed` reason `action` when `role:"close"`)
- `{"event":"error","message":"..","scene_id":".."}` — e.g. `image not found or unreadable: <src>`; also `invalid json: ..`
- `{"event":"orb_click"}` — left-click orb (bubble opens/closes locally too)
- `{"event":"orb_double_click"}` — double-click orb (bubble/menu closed; core opens dashboard)
- `{"event":"orb_right_click"}` — right-click orb (menu opens locally)
- `{"event":"orb_moved","x":..,"y":..}` — after drag release; center coordinates; core persists
- `{"event":"orb_bubble_send","text":".."}` — Enter or Kirim (bubble closes, `orb_bubble_close` reason `send` follows)
- `{"event":"orb_bubble_mic","listening":true|false}` — Mic/Stop clicked (button label follows `orb.state === "listening"`; bubble stays open)
- `{"event":"orb_bubble_dashboard"}` — "Buka dashboard" clicked (bubble closes, reason `button`)
- `{"event":"orb_bubble_close","reason":"escape|outside|button|send|hide|scene|close|op"}`
- `{"event":"orb_menu","item":"wrong|miss|pin|dashboard|clear|quit"}`

## Layer parameters

`image`: `src` (absolute path or `file://`), `title?`, `caption?`, `fit` (`contain|cover|actual`), `controls?` (false hides zoom pill), `interactive?` (false = passive image), `actions?`.
`gallery` / `slides`: `items:[{src,title?,caption?}]` or `paths:[..]`, `index?`, `interval_ms?` (>0 = auto-advance + progress bar), `loop?` (default true), `thumbnails?`, `actions?`.
`pointer`: `x`,`y` or `anchor.region` or `steps:[{x,y,label,duration_ms?}]`, `label?`, `style` (`ring|pulse|arrow|spotlight`), `radius?` (ring diameter, default 48), `color?` (`accent|attention|error|#hex`), `duration_ms?` (default 8000; steps default 3500/step + 1.2 s hold).
`highlight`: `rect:[x,y,w,h]` / `{x,y,w,h}` / `anchor.region`, `shape` (`box|ellipse`), `label?`, `color?` (default attention), `ttl_ms?` (default 6000).
`draw`: `strokes:[{points:[[x,y]..],color?,width?,arrow?,close?,smooth?}]`, `shapes:[{type:"line|arrow|rect|ellipse|underline", rect?/from?/to?, color?, width?}]`, `write:[{x,y,text,size?,color?}]`, `ttl_ms?` (default 12000; 0 = persistent).
`text`: `text`, `title?`, `position` (`top|center|bottom|"at"` with `x,y`, or `[x,y]`), `style` (`banner|pill|card`), `ttl_ms?` (default 5000; 0 = persistent).
`toast`: `text`, `ttl_ms?` (default 4000).
`hud`: `text`, `progress` (0..1), `ttl_ms?` (default 5000).
`backdrop`: `dim` 0..0.8 (also accepted as scene `dim`).
`actions`: `items`/`actions` array.
`orb` is persistent, not a scene layer.

Passive scenes close with `closed` reason `timeout` when all layers with a TTL have expired (layers with `ttl_ms:0` never expire). Interactive scenes close on Esc / outside click (`close_on_click_outside !== false`) / × / action with `role:"close"` / `watchdog_ms` (default 600000).

## Input / mask / focus

- `passive` with no popup: `mask` = orb hit only (orb + 8 px), or empty when the orb is hidden → clicks pass through; `keyboardFocus=None`.
- `interactive` scene: full-screen mask, `keyboardFocus=Exclusive`; Esc/←/→/`+`/`-`/`0` handled while open.
- Bubble/menu open: full-screen mask (so click-outside closes the popup; the click is consumed), `keyboardFocus=Exclusive`; TextEdit takes focus only while the bubble is open.
- Orb hit area = orb + 8 px; the rest of the orb layer is click-through when no card/popup is open.
- While an interactive card is open, clicking the orb opens the bubble above the card; clicking elsewhere closes the popup first (card stays).
- Cannot hide the OS cursor on niri/Wayland (by design); the orb is an independent AI actor, not a replacement cursor.

## Reduced motion

`config.reduced_motion`, `scene.reduced_motion`, or env `XYRION_OVERLAY_REDUCED_MOTION=1`:
fade 80–120 ms only; no idle bob, no draw-on (strokes/highlight jump to final), no pulse/trail/tether/ripple, no card scale/translate (fade only), orb moves without spring, bubble/menu fade only.

## Known limitations / notes

- Qt 6.12 `ShaderEffect` only accepts `.qsb`; rebuild with `build_shaders.sh` if Qt changes. If the `.qsb` file is not copied when materializing the overlay, the orb still renders via the Canvas fallback.
- The overlay detects the real mouse only via core (`orb action=user`); it does not watch the global pointer itself.
- `orb show`/`orb act` positions are logical coordinates of the single focused output (niri: 1536×864); multi-output is not implemented (one PanelWindow on the focused/single output).
- Gallery `hud`/`pointer` progress updates recreate the layer when the scene is patched (`update` with a `layer` replaces it), so HUD progress jumps to the new value instead of interpolating from the old one; `update` with `patch` on other fields keeps layers intact.
- Spotlight pointer uses the first step position for the backdrop hole when `steps` is combined with `style:"spotlight"`.
- `stt`/send failures inside the bubble ("Gagal mengirim") are not shown because the protocol has no send-ack from core; the bubble closes on send and reopens on the next click.
- Real-window gesture (niri `window-open`/`move-floating-window`) is core's job; the overlay only animates the orb/tether for card pull.
