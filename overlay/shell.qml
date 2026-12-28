import QtQuick
import Quickshell
import Quickshell.Wayland
import Quickshell.Io
import "theme"
import "components"

// Xyrion Overlay 2.0 + Orb host (Quickshell / QML).
//
//   qs -p <this dir> --allow-duplicate
//
// Single layer-shell PanelWindow on the focused output (layer=Overlay,
// exclusionMode=Ignore, dynamic keyboardFocus + dynamic input mask).
// JSON-lines IPC on $XDG_RUNTIME_DIR/xyrion-overlay.sock (0600, stale removed
// on start). See scripts/overlay_smoke.py for the protocol smoke test.
ShellRoot {
    id: root

    // ── constants / environment ────────────────────────────────────────────
    readonly property string sockPath: (Quickshell.env("XDG_RUNTIME_DIR") || "/tmp") + "/xyrion-overlay.sock"
    readonly property bool envReduced: Quickshell.env("XYRION_OVERLAY_REDUCED_MOTION") === "1"
    readonly property string homeDir: Quickshell.env("HOME") || ""
    readonly property real sw: win.width > 200 ? win.width : (Quickshell.screens.length > 0 ? Quickshell.screens[0].width : 1536)
    readonly property real sh: win.height > 200 ? win.height : (Quickshell.screens.length > 0 ? Quickshell.screens[0].height : 864)

    Theme { id: theme }

    property var client: null
    property var pendingReadySock: null

    // ── config ─────────────────────────────────────────────────────────────
    property bool cfgReduced: false
    property bool sceneReduced: false
    readonly property bool reducedMotion: envReduced || cfgReduced || sceneReduced
    property real orbFps: 60
    property real orbBaseSize: 64
    property color orbAccent: "#22d3ee"
    property bool suspended: false

    // ── scene state ────────────────────────────────────────────────────────
    property bool sceneOpen: false
    property bool closing: false
    property string closeReason: "clear"
    property string lastShowId: ""
    property int sceneSeq: 0
    property int layerSeq: 0
    property var sceneLayers: []
    property var expiredKeys: ({})
    property var errorSeen: ({})
    property var meta: ({
        id: "", reqId: "", mode: "passive", dim: 0, close_on_click_outside: true,
        watchdog_ms: 600000, clear_on_new_turn: true, title: "", caption: "",
        actions: [], interactive: false
    })
    readonly property bool sceneInteractive: !!(meta && meta.interactive)

    // card entrance / exit animation values (bound by ImageViewer/GalleryViewer)
    property real cardScale: 1
    property real cardOpacity: 1
    property real cardOffsetY: 0
    property var cardRect: ({x: 0, y: 0, w: 0, h: 0})

    // chrome timers
    property bool showIndicator: false
    property bool showHint: false

    // ── orb state ──────────────────────────────────────────────────────────
    property bool orbVisible: false
    property string orbState: "hidden"
    property bool orbPinned: false
    property real autoHideMs: 6000
    property string orbSay: ""
    // v0.13 animated orb caption/transcript bubble (see components/OrbCaption.qml)
    property var orbCaption: ({visible: false, role: "", text: "", seq: 0})
    property int captionSeq: 0
    property string actLabel: ""
    property bool actActive: false
    property bool actChasing: false
    property bool actArrived: false
    property var actTarget: ({x: 0, y: 0})
    property real orbBaseX: -1
    property real orbBaseY: -1
    property real orbPx: 0
    property real orbPy: 0
    property real orbVX: 0
    property real orbVY: 0
    property real orbTargetX: 0
    property real orbTargetY: 0
    property real orbTime: 0
    property real orbLevel: 0
    property real orbBob: 0
    property real orbScale: 1
    property real orbOpacity: 1
    property bool labelVisible: false
    property bool tooltipVisible: false
    property bool dragging: false
    property bool pullActive: false
    property bool pullHolding: false
    // tether / trail / ripple
    property bool tetherActive: false
    property real tetherFromX: 0
    property real tetherFromY: 0
    property real tetherToX: 0
    property real tetherToY: 0
    property real tetherProgress: 1
    property real tetherPulseT: 0
    property var trail: []
    property real rippleT: -1
    property real rippleX: 0
    property real rippleY: 0
    // bubble / menu
    property bool bubbleOpen: false
    property bool menuOpen: false
    property int menuIndex: 0
    property var bubbleRect: ({x: 0, y: 0, w: 0, h: 0})
    property var menuRect: ({x: 0, y: 0, w: 0, h: 0})

    readonly property var menuItems: [
        {id: "stop", label: "Stop / Batalkan", icon: "\u25A0"},
        {id: "wrong", label: "Salah deteksi", icon: "\u25CE"},
        {id: "miss", label: "Tadi aku panggil", icon: "\u21BA"},
        {id: "pin", label: orbPinned ? "Unpin orb" : "Pin orb", icon: "\u25C9"},
        {id: "dashboard", label: "Buka dashboard", icon: "\u25A3"},
        {id: "clear", label: "Tutup overlay", icon: "\u2715"},
        {id: "quit", label: "Keluar", icon: "\u23FB"}
    ]

    readonly property real orbSize: {
        if (!orbVisible) return orbBaseSize
        if (sceneOpen && sceneInteractive) return 48
        if (orbState === "idle" || orbState === "arriving") return orbBaseSize
        if (orbState === "acting") return Math.max(80, orbBaseSize)
        return Math.max(88, orbBaseSize)
    }
    readonly property int orbShaderState: {
        var st = 1
        switch (orbState) {
        case "listening": st = 2; break
        case "thinking": st = 3; break
        case "executing": st = 4; break
        case "speaking": st = 5; break
        case "awaiting": st = 6; break
        case "error": st = 7; break
        case "offline": st = 8; break
        case "acting": st = 4; break
        default: st = 1
        }
        if ((orbState === "idle" || orbState === "arriving") && pullActive) st = 4
        return st
    }
    readonly property color orbStateColor: {
        switch (orbState) {
        case "listening": return orbAccent
        case "thinking": return "#b39cff"
        case "speaking": return "#8ff2ff"
        case "executing": return "#ffb338"
        case "acting": return "#ffb338"
        case "awaiting": return theme.attention
        case "error": return theme.error
        case "offline": return theme.muted
        default: return orbAccent
        }
    }
    readonly property string orbLabelText: {
        if (orbSay.length > 0) return orbSay
        switch (orbState) {
        case "arriving": return "Halo!"
        case "idle": return "Siap"
        case "listening": return "Mendengarkan\u2026"
        case "thinking": return "Mikir\u2026"
        case "speaking": return "Ngobrol\u2026"
        case "executing": return "Mengerjakan\u2026"
        case "acting": return actLabel.length > 0 ? actLabel : "Mengerjakan\u2026"
        case "awaiting": return "Butuh jawabanmu"
        case "error": return "Error"
        case "offline": return "Offline"
        default: return ""
        }
    }

    // ── derived scene helpers ──────────────────────────────────────────────
    readonly property var actionList: {
        if (meta && meta.actions && meta.actions.length) return meta.actions
        for (var i = 0; i < sceneLayers.length; i++) {
            var l = sceneLayers[i]
            if (l.actions && l.actions.length) return normalizeActions(l.actions)
            if (l.type === "actions" && l.items && l.items.length) return normalizeActions(l.items)
        }
        return []
    }
    readonly property real dimValue: {
        if (!sceneOpen) return 0
        var d = meta && meta.dim !== undefined ? Number(meta.dim) : 0
        if (isNaN(d)) d = 0
        return Math.max(0, Math.min(0.8, d))
    }
    readonly property bool hasGallery: {
        for (var i = 0; i < sceneLayers.length; i++) {
            if (sceneLayers[i].type === "gallery" || sceneLayers[i].type === "slides") return true
        }
        return false
    }
    readonly property bool hasDoc: {
        for (var i = 0; i < sceneLayers.length; i++) {
            var l = sceneLayers[i]
            if ((l.type === "gallery" || l.type === "slides") && l.doc_id) return true
        }
        return false
    }
    readonly property string hintText: hasGallery
        ? (hasDoc ? "Esc tutup \u00B7 scroll zoom \u00B7 drag geser \u00B7 \u2190/\u2192 ganti halaman \u00B7 0 fit"
                  : "Esc tutup \u00B7 \u2190/\u2192 ganti slide \u00B7 klik panah")
        : "Esc tutup \u00B7 scroll zoom \u00B7 drag geser \u00B7 0 fit"

    // spotlight pointer -> dim with a transparent hole, rendered by BackdropLayer
    readonly property var spotlight: {
        for (var i = 0; i < sceneLayers.length; i++) {
            var l = sceneLayers[i]
            if (l.type !== "pointer" || l.style !== "spotlight") continue
            var src = (l.steps && l.steps.length) ? l.steps[0] : l
            var x = sw / 2, y = sh / 2
            if (src) {
                if (src.anchor && src.anchor.region && src.anchor.region.length >= 4) {
                    x = src.anchor.region[0] + src.anchor.region[2] / 2
                    y = src.anchor.region[1] + src.anchor.region[3] / 2
                } else if (src.x !== undefined && src.y !== undefined) {
                    x = Number(src.x)
                    y = Number(src.y)
                }
            }
            return {x: x, y: y, radius: ((l.radius || 48) + 92)}
        }
        return null
    }

    // ── keyboard / mask ────────────────────────────────────────────────────
    readonly property bool needKeyboard: !suspended && (((sceneOpen && sceneInteractive) && !closing) || bubbleOpen || menuOpen)
    readonly property var maskRects: {
        if (suspended) return []
        if ((sceneOpen && sceneInteractive) || bubbleOpen || menuOpen) return [{x: 0, y: 0, w: sw, h: sh}]
        if (!orbVisible) return []
        var s = orbSize + 16
        return [{x: Math.round(orbPx - s / 2), y: Math.round(orbPy - s / 2), w: s, h: s}]
    }

    // ── tiny helpers ───────────────────────────────────────────────────────
    function clamp(v, lo, hi) { return v < lo ? lo : (v > hi ? hi : v) }
    function clampX(x, size) { var m = 24 + size / 2; return clamp(x, m, Math.max(m, sw - m)) }
    function clampY(y, size) { var m = 24 + size / 2; return clamp(y, m, Math.max(m, sh - m)) }
    function clampBaseX(x) { return clampX(x, orbBaseSize) }
    function clampBaseY(y) { return clampY(y, orbBaseSize) }

    function fileUrl(src) {
        if (!src) return ""
        var s = String(src)
        if (s.indexOf("file://") === 0 || s.indexOf("qrc:") === 0 || s.indexOf("http://") === 0 || s.indexOf("https://") === 0) return s
        if (s.indexOf("~/") === 0 && homeDir.length > 0) s = homeDir + s.substring(1)
        if (s.charAt(0) === "/") return "file://" + s
        return s
    }

    function send(obj) {
        if (!client) return false
        try {
            client.write(JSON.stringify(obj) + "\n")
            client.flush()
            return true
        } catch (e) {
            console.log("xyrion-overlay: send failed: " + e)
            return false
        }
    }
    function emit(obj) { send(obj) }
    function replyOk(msg, extra) {
        var o = {id: msg && msg.id !== undefined ? msg.id : undefined, ok: true}
        if (o.id === undefined) delete o.id
        if (extra) {
            for (var k in extra) o[k] = extra[k]
        }
        send(o)
    }
    function replyErr(msg, message) {
        var o = {ok: false, error: message}
        if (msg && msg.id !== undefined) o.id = msg.id
        send(o)
    }
    function replyOrb(msg, extra) {
        var o = {visible: orbVisible, state: orbState, pinned: orbPinned, x: orbBaseX, y: orbBaseY, bubble: bubbleOpen, menu: menuOpen}
        if (extra) for (var k in extra) o[k] = extra[k]
        replyOk(msg, o)
    }

    function defaultMeta() {
        return {
            id: "", reqId: "", mode: "passive", dim: 0, close_on_click_outside: true,
            watchdog_ms: 600000, clear_on_new_turn: true, title: "", caption: "",
            actions: [], interactive: false
        }
    }
    function normalizeActions(list) {
        var out = []
        if (!list) return out
        for (var i = 0; i < list.length; i++) {
            var a = list[i]
            if (!a) continue
            if (typeof a === "string") out.push({id: a, label: a})
            else out.push({id: a.id !== undefined ? String(a.id) : ("act-" + i), label: a.label !== undefined ? String(a.label) : (a.id !== undefined ? String(a.id) : ("Aksi " + (i + 1))), role: a.role})
        }
        return out
    }
    function normalizeLayers(raw) {
        var out = []
        if (!raw || !raw.length) return out
        for (var i = 0; i < raw.length; i++) {
            var l = raw[i]
            if (!l || !l.type) continue
            var o = {}
            for (var k in l) o[k] = l[k]
            layerSeq += 1
            o._key = "L" + layerSeq + "_" + (l.id !== undefined ? String(l.id) : String(l.type))
            o._born = Date.now()
            out.push(o)
        }
        return out
    }
    function computeInteractive(sc, layers) {
        var m = sc.mode
        if (m === "interactive") return true
        if (m === "passive") return false
        if (sc.actions && sc.actions.length) return true
        for (var i = 0; i < layers.length; i++) {
            var l = layers[i]
            var t = l.type
            if (l.interactive === false) continue
            if (t === "image" || t === "gallery" || t === "slides" || t === "actions") return true
            if ((t === "gallery" || t === "slides" || t === "image") && l.actions && l.actions.length) return true
        }
        return false
    }
    function isGalleryLayer(l) { return l && (l.type === "gallery" || l.type === "slides") }
    function layersOf(group) {
        var out = []
        for (var i = 0; i < sceneLayers.length; i++) {
            var l = sceneLayers[i]
            var t = l.type
            if (group === "gallery") { if (t === "gallery" || t === "slides") out.push(l) }
            else if (group === "text") { if (t === "text" || t === "toast") out.push(l) }
            else if (t === group) out.push(l)
        }
        return out
    }

    // ── scene open / close ─────────────────────────────────────────────────
    function handleShow(msg) {
        var sc = msg.scene && typeof msg.scene === "object" ? msg.scene : {}
        if (msg.id !== undefined && lastShowId === String(msg.id) && sceneOpen && !closing && meta.reqId === String(msg.id)) {
            replyOk(msg, {mode: meta.mode, scene_id: meta.id, interactive: sceneInteractive, layers: sceneLayers.length, idempotent: true})
            return
        }
        if (closing) {
            cardFadeOut.stop()
            cardInAnim.stop()
            cardInDelay.stop()
            finishClose()
        }
        if (msg.id !== undefined) lastShowId = String(msg.id)
        sceneReduced = !!(sc.reduced_motion || msg.reduced_motion)

        var layers = normalizeLayers(sc.layers || [])
        var inter = computeInteractive(sc, layers)
        var bd = null
        for (var i = 0; i < layers.length; i++) {
            if (layers[i].type === "backdrop") { bd = layers[i]; break }
        }
        sceneSeq += 1
        var m = defaultMeta()
        m.id = sc.id !== undefined ? String(sc.id) : (msg.id !== undefined ? String(msg.id) : ("scene-" + sceneSeq))
        m.reqId = msg.id !== undefined ? String(msg.id) : ""
        m.mode = sc.mode || (inter ? "interactive" : "passive")
        m.interactive = inter
        m.dim = sc.dim !== undefined ? clamp(Number(sc.dim) || 0, 0, 0.8) : (inter ? 0.55 : 0)
        if (bd && bd.dim !== undefined) m.dim = clamp(Number(bd.dim) || 0, 0, 0.8)
        m.close_on_click_outside = sc.close_on_click_outside !== false
        m.watchdog_ms = sc.watchdog_ms !== undefined ? Number(sc.watchdog_ms) : 600000
        m.clear_on_new_turn = sc.clear_on_new_turn !== false
        m.title = sc.title !== undefined ? String(sc.title) : ""
        m.caption = sc.caption !== undefined ? String(sc.caption) : ""
        m.actions = normalizeActions(sc.actions || [])
        meta = m
        sceneLayers = layers
        expiredKeys = ({})
        for (var ei = 0; ei < layers.length; ei++) {
            var et = layers[ei].type
            if (et === "backdrop" || et === "actions") expiredKeys[layers[ei]._key] = true
        }
        errorSeen = ({})
        sceneOpen = true
        closing = false
        tooltipVisible = false

        // reset visual state
        cardScale = 1; cardOpacity = 1; cardOffsetY = 0
        cardRect = ({x: 0, y: 0, w: 0, h: 0})
        closeBubble("scene", true)
        closeMenu(true)
        autoHideTimer.stop()

        if (inter) {
            showIndicator = true
            indicatorTimer.restart()
            showHint = true
            hintTimer.restart()
            if (m.watchdog_ms > 0) watchdog.restart()
            startCardPull()
        } else {
            showIndicator = false
            showHint = false
            watchdog.stop()
            stopPull(false)
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
        replyOk(msg, {mode: m.mode, scene_id: m.id, interactive: inter, layers: layers.length})
    }

    function startCardPull() {
        // reset
        pullActive = false
        pullHolding = false
        pullSettleTimer.stop()
        pullEndTimer.stop()
        tetherAnim.stop()
        if (reducedMotion) {
            cardScale = 1; cardOffsetY = 0; cardOpacity = 0
            cardInFast.restart()
            stopTether()
            return
        }
        // (1) card appears quickly: scale 0.86->1, translate 12->0, opacity 0->1
        cardScale = 0.86; cardOffsetY = 12; cardOpacity = 0
        cardInDelay.restart()
        // (2) orb flies to anchor, tether draws on, then settles at the card corner
        if (orbVisible) {
            var cr = cardRect
            var ax = (cr && cr.w > 0) ? (cr.x + cr.w / 2) : (sw / 2)
            var ay = (cr && cr.h > 0) ? Math.max(48, cr.y + 14) : (sh * 0.34)
            pullActive = true
            orbTargetX = clampX(ax, orbSize)
            orbTargetY = clampY(ay, orbSize)
            tetherFromX = orbPx; tetherFromY = orbPy
            tetherToX = ax; tetherToY = ay
            tetherActive = true
            tetherProgress = 0
            tetherPulseT = 0
            tetherAnim.restart()
            pullSettleTimer.restart()
            pullEndTimer.restart()
        }
    }
    function stopPull(returnToBase) {
        pullActive = false
        pullHolding = false
        pullSettleTimer.stop()
        pullEndTimer.stop()
        if (!actActive && !actChasing) stopTether()
        if (returnToBase && orbVisible && !actChasing && !dragging) {
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
    }
    function stopTether() {
        tetherActive = false
        tetherProgress = 1
        trail = []
    }

    function requestClose(reason) {
        if (!sceneOpen || closing) return
        if (bubbleOpen || menuOpen) {
            closeMenu(true)
            closeBubble("scene", true)
        }
        closing = true
        closeReason = reason || "clear"
        tooltipVisible = false
        watchdog.stop()
        if (reducedMotion || !sceneInteractive) {
            finishClose()
        } else {
            cardFadeOut.restart()
        }
    }
    function finishClose() {
        if (!sceneOpen && !closing) return
        var was = sceneOpen
        var scid = meta.id
        var reason = closeReason
        closing = false
        sceneOpen = false
        sceneLayers = []
        expiredKeys = ({})
        errorSeen = ({})
        meta = defaultMeta()
        watchdog.stop()
        showIndicator = false
        showHint = false
        indicatorTimer.stop()
        hintTimer.stop()
        stopPull(false)
        stopTether()
        cardScale = 1; cardOpacity = 1; cardOffsetY = 0
        cardRect = ({x: 0, y: 0, w: 0, h: 0})
        if (!actChasing && !dragging) {
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
        if (orbState === "acting" && !actActive) {
            orbState = "idle"
            updateLabel()
        }
        restartAutoHide()
        if (was) emit({event: "closed", reason: reason, scene_id: scid})
    }
    function clearScene(reason) {
        if (!sceneOpen) return
        closeReason = reason || "clear"
        closing = false
        cardFadeOut.stop()
        cardInAnim.stop()
        cardInDelay.stop()
        finishClose()
    }
    function removeLayer(key) {
        var out = []
        var removed = false
        for (var i = 0; i < sceneLayers.length; i++) {
            var l = sceneLayers[i]
            if (l._key === key || (key !== undefined && l.id !== undefined && String(l.id) === String(key))) removed = true
            else out.push(l)
        }
        if (!removed) return false
        if (out.length === 0) {
            clearScene("clear")
        } else {
            sceneLayers = out
            var inter = computeInteractive({mode: meta.mode === "mixed" ? "mixed" : undefined, actions: meta.actions}, out)
            if (meta.mode === "interactive" || meta.mode === "passive") inter = meta.interactive
            if (inter !== meta.interactive) {
                var m = {}
                for (var k in meta) m[k] = meta[k]
                m.interactive = inter
                meta = m
            }
        }
        return true
    }
    function layerDone(key) {
        if (!sceneOpen || closing) return
        expiredKeys[key] = true
        var all = sceneLayers.length > 0
        for (var i = 0; i < sceneLayers.length; i++) {
            if (!expiredKeys[sceneLayers[i]._key]) { all = false; break }
        }
        if (all && !sceneInteractive) {
            closeReason = "timeout"
            closing = false
            finishClose()
        }
    }
    function triggerAction(action) {
        if (!action) return
        emit({event: "action", id: action.id !== undefined ? String(action.id) : "", label: action.label !== undefined ? String(action.label) : ""})
        if (action.role === "close") requestClose("action")
    }
    function imageError(src) {
        var key = String(src || "")
        if (errorSeen[key]) return
        errorSeen[key] = true
        emit({event: "error", message: "image not found or unreadable: " + key, scene_id: meta.id})
    }
    function setCardRect(x, y, w, h) {
        cardRect = {x: x, y: y, w: w, h: h}
        if (w <= 0) return
        if (pullSettleTimer.running) {
            // keep the tether pointing at the card while it appears
            tetherToX = x + w / 2
            tetherToY = Math.max(48, y + 14)
        } else if (pullHolding) {
            // the card got measured after the settle timer (slow first image
            // load): park the orb at the card corner and aim the tether there
            orbTargetX = clampX(x + 22, orbSize)
            orbTargetY = clampY(y - 8, orbSize)
            tetherToX = x + w / 2
            tetherToY = Math.max(48, y + 18)
        }
    }
    function touchHint() {
        if (sceneOpen && sceneInteractive && !showHint) {
            showHint = true
            hintTimer.restart()
        }
    }

    // ── orb lifecycle ──────────────────────────────────────────────────────
    function initOrbBase() {
        if (orbBaseX < 0 || orbBaseX !== orbBaseX) {
            orbBaseX = clampBaseX(sw - 24 - orbBaseSize / 2)
            orbBaseY = clampBaseY(sh - 24 - orbBaseSize / 2)
        }
    }
    function isActiveLabelState() {
        return orbState === "listening" || orbState === "thinking" || orbState === "speaking"
            || orbState === "executing" || orbState === "acting" || orbState === "awaiting"
            || orbState === "error" || orbState === "offline"
    }
    function updateLabel() {
        labelVisible = orbLabelText.length > 0
        if (orbSay.length > 0) {
            labelTimer.interval = 3200
            labelTimer.restart()
        } else if (orbState === "idle" || orbState === "arriving") {
            labelTimer.interval = 2000
            labelTimer.restart()
        } else {
            labelTimer.stop()
        }
    }
    function setSay(text) {
        orbSay = text ? String(text) : ""
        updateLabel()
    }
    function startAutoHide() {
        if (!orbVisible || orbPinned || bubbleOpen || menuOpen || actActive || actChasing || dragging) return
        if (autoHideMs <= 0) { autoHideTimer.stop(); return }
        if (orbState === "idle" || orbState === "arriving") {
            autoHideTimer.interval = autoHideMs
            autoHideTimer.restart()
        } else {
            autoHideTimer.stop()
        }
    }
    function restartAutoHide() {
        autoHideTimer.stop()
        startAutoHide()
    }
    function flyIn() {
        initOrbBase()
        orbTargetX = clampX(orbBaseX, orbSize)
        orbTargetY = clampY(orbBaseY, orbSize)
        if (reducedMotion) {
            orbPx = orbTargetX; orbPy = orbTargetY
            orbVX = 0; orbVY = 0
            orbScale = 1; orbOpacity = 1
            return
        }
        var fromRight = orbBaseX > sw / 2
        orbPx = fromRight ? sw + 46 : -46
        orbPy = orbBaseY + 22
        orbVX = 0; orbVY = 0
        orbScale = 0.6; orbOpacity = 0
        flyAnim.restart()
    }
    function orbShow(msg) {
        msg = msg || {}
        var was = orbVisible
        if (msg.pinned !== undefined) orbPinned = !!msg.pinned
        if (msg.auto_hide_ms !== undefined && msg.auto_hide_ms !== null) autoHideMs = Number(msg.auto_hide_ms)
        var st = msg.state !== undefined ? String(msg.state) : (was ? orbState : "idle")
        if (st === "hidden" || st === "hide") { orbHide(); return }
        if (msg.say !== undefined) orbSay = msg.say ? String(msg.say) : ""
        initOrbBase()
        if (msg.x !== undefined && msg.y !== undefined && msg.x !== null && msg.y !== null) {
            orbBaseX = clampBaseX(Number(msg.x))
            orbBaseY = clampBaseY(Number(msg.y))
        }
        if (!was) {
            orbVisible = true
            orbPx = orbBaseX
            orbPy = orbBaseY
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
        orbState = st
        if (!was) flyIn()
        updateLabel()
        startAutoHide()
    }
    function orbHide() {
        var wasBubble = bubbleOpen
        orbVisible = false
        orbState = "hidden"
        labelVisible = false
        tooltipVisible = false
        autoHideTimer.stop()
        labelTimer.stop()
        holdTimer.stop()
        actActive = false; actChasing = false; actArrived = false
        stopPull(false)
        stopTether()
        rippleT = -1
        menuOpen = false
        menuRect = ({x: 0, y: 0, w: 0, h: 0})
        bubbleOpen = false
        bubbleRect = ({x: 0, y: 0, w: 0, h: 0})
        hideCaption()
        if (wasBubble) emit({event: "orb_bubble_close", reason: "hide"})
    }
    function orbSetState(st) {
        st = st ? String(st) : "idle"
        if (st === "hidden") { orbHide(); return }
        if (!orbVisible) { orbShow({state: st}); return }
        var prev = orbState
        orbState = st
        if (st !== "acting" && (actChasing || actActive)) releaseAct(false)
        if (prev !== st) updateLabel()
        if (st === "idle" || st === "arriving") startAutoHide()
        else autoHideTimer.stop()
    }
    function orbSetPos(x, y) {
        if (x === undefined || y === undefined || x === null || y === null) return false
        initOrbBase()
        orbBaseX = clampBaseX(Number(x))
        orbBaseY = clampBaseY(Number(y))
        if (!orbVisible) {
            orbPx = orbBaseX; orbPy = orbBaseY
        } else if (!actChasing && !dragging) {
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
            if (sceneOpen && sceneInteractive) {
                // keep orb parked at the card corner while the card is open
                var cr = cardRect
                if (cr && cr.w > 0) {
                    orbTargetX = clampX(cr.x + 22, orbSize)
                    orbTargetY = clampY(cr.y - 8, orbSize)
                }
            }
        }
        return true
    }
    function orbAct(msg) {
        var x = Number(msg.x), y = Number(msg.y)
        if (isNaN(x) || isNaN(y)) return false
        if (msg.label !== undefined) actLabel = msg.label ? String(msg.label) : ""
        else actLabel = ""
        actTarget = {x: clamp(x, 24, sw - 24), y: clamp(y, 24, sh - 24)}
        actActive = true
        actArrived = false
        actChasing = true
        tooltipVisible = false
        holdTimer.stop()
        autoHideTimer.stop()
        if (!orbVisible) {
            orbShow({state: "acting"})
        }
        orbState = "acting"
        // Stop ~54 px away from the target (up-left, flipped near edges) so the
        // tether, target ripple and label all stay visible on arrival.
        var offX = -54, offY = -54
        if (actTarget.x + offX < 24 + orbSize / 2) offX = 54
        if (actTarget.y + offY < 24 + orbSize / 2) offY = 54
        orbTargetX = clampX(actTarget.x + offX, orbSize)
        orbTargetY = clampY(actTarget.y + offY, orbSize)
        if (!reducedMotion) {
            tetherActive = true
            tetherProgress = 0
            tetherPulseT = 0
            tetherFromX = orbPx; tetherFromY = orbPy
            tetherToX = actTarget.x; tetherToY = actTarget.y
            tetherAnim.restart()
        } else {
            tetherActive = false
        }
        rippleT = -1
        updateLabel()
        return true
    }
    function releaseAct(emitIdle) {
        if (!actActive && !actChasing && !actArrived) return
        actActive = false
        actChasing = false
        actArrived = false
        holdTimer.stop()
        stopTether()
        if (orbVisible) {
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
        if (emitIdle !== false && orbState === "acting") {
            orbState = "idle"
            updateLabel()
            startAutoHide()
        }
    }
    function orbUser() {
        releaseAct(true)
        if (orbVisible && !actChasing && !dragging) {
            orbTargetX = clampX(orbBaseX, orbSize)
            orbTargetY = clampY(orbBaseY, orbSize)
        }
    }
    function beginOrbDrag() {
        closeMenu(true)
        closeBubble("button", true)
        tooltipVisible = false
        dragging = true
        autoHideTimer.stop()
        if (actActive || actChasing) releaseAct(false)
        if (pullActive) stopPull(false)
    }
    function dragOrbTo(x, y) {
        dragging = true
        orbTargetX = clamp(x, 24 + orbSize / 2, sw - 24 - orbSize / 2)
        orbTargetY = clamp(y, 24 + orbSize / 2, sh - 24 - orbSize / 2)
        pullHolding = false
    }
    function endOrbDrag() {
        dragging = false
        orbBaseX = clampBaseX(orbPx)
        orbBaseY = clampBaseY(orbPy)
        orbTargetX = clampX(orbBaseX, orbSize)
        orbTargetY = clampY(orbBaseY, orbSize)
        emit({event: "orb_moved", x: Math.round(orbBaseX), y: Math.round(orbBaseY)})
        startAutoHide()
    }

    // ── bubble / menu ──────────────────────────────────────────────────────
    function setCaption(text, role, ttlMs) {
        var t = text === undefined || text === null ? "" : String(text)
        if (t.length === 0) { hideCaption(); return }
        if (!orbVisible) {
            orbShow({state: orbState === "hidden" ? "idle" : orbState})
        }
        captionSeq += 1
        var r = role === undefined || role === null ? "interim" : String(role)
        orbCaption = {visible: true, role: r, text: t, seq: captionSeq}
        var ttl = Number(ttlMs)
        if (!isFinite(ttl) || ttl <= 0) {
            if (r === "interim") ttl = 2000
            else if (r === "user") ttl = 8000
            else ttl = 0
        }
        if (ttl > 0) { captionHideTimer.interval = ttl; captionHideTimer.restart() }
        else captionHideTimer.stop()
    }
    function hideCaption() {
        captionHideTimer.stop()
        if (orbCaption && orbCaption.visible) {
            orbCaption = {visible: false, role: orbCaption.role, text: orbCaption.text, seq: captionSeq}
        }
    }
    function closeCaption() {
        hideCaption()
        emit({event: "orb_caption_close"})
    }
    function openBubble() {
        tooltipVisible = false
        if (menuOpen) closeMenu(true)
        if (!orbVisible) orbShow({state: "idle"})
        if (bubbleOpen) return
        bubbleOpen = true
        autoHideTimer.stop()
    }
    function closeBubble(reason, silent) {
        if (!bubbleOpen) return
        bubbleOpen = false
        bubbleRect = ({x: 0, y: 0, w: 0, h: 0})
        tooltipVisible = false
        if (!silent) emit({event: "orb_bubble_close", reason: reason || "close"})
        if (needKeyboard) keyFocusTimer.restart()
        restartAutoHide()
    }
    // v0.12: also called from child components (e.g. GalleryViewer lazy doc
    // pages); `emit` is kept private here so children call this stable wrapper.
    function emitDocPage(docId, index) {
        emit({event: "doc_page", doc_id: String(docId), index: Number(index) || 0})
    }
    function sendBubble(text) {
        var t = String(text === undefined ? "" : text).trim()
        if (t.length === 0) return
        emit({event: "orb_bubble_send", text: t})
        closeBubble("send")
    }
    function toggleMic() {
        var listening = orbState === "listening"
        emit({event: "orb_bubble_mic", listening: !listening})
    }
    // v0.18: Stop/Cancel from the orb bubble.
    function stopTurn() {
        emit({event: "orb_bubble_stop"})
    }
    function openDashboard() {
        emit({event: "orb_bubble_dashboard"})
        closeBubble("button")
    }
    function openMenu() {
        if (!orbVisible) return
        if (bubbleOpen) closeBubble("button", true)
        tooltipVisible = false
        menuIndex = 0
        menuOpen = true
        autoHideTimer.stop()
    }
    function closeMenu(silent) {
        if (!menuOpen) return
        menuOpen = false
        menuRect = ({x: 0, y: 0, w: 0, h: 0})
        if (needKeyboard) keyFocusTimer.restart()
        restartAutoHide()
    }
    function clickOrb() {
        tooltipVisible = false
        emit({event: "orb_click"})
        if (bubbleOpen) closeBubble("button")
        else if (menuOpen) { closeMenu(true); openBubble() }
        else openBubble()
    }
    function rightClickOrb() {
        tooltipVisible = false
        emit({event: "orb_right_click"})
        if (menuOpen) closeMenu()
        else openMenu()
    }
    function doubleClickOrb() {
        tooltipVisible = false
        if (bubbleOpen) closeBubble("button", true)
        if (menuOpen) closeMenu(true)
        emit({event: "orb_double_click"})
    }
    function activateMenuItem(idx) {
        var item = menuItems[idx]
        if (!item) return
        var id = item.id
        closeMenu(true)
        if (id === "pin") {
            orbPinned = !orbPinned
            if (orbPinned) autoHideTimer.stop()
            else startAutoHide()
        }
        emit({event: "orb_menu", item: id})
    }
    function setBubbleRect(x, y, w, h) { bubbleRect = {x: x, y: y, w: w, h: h} }
    function setMenuRect(x, y, w, h) { menuRect = {x: x, y: y, w: w, h: h} }

    // ── outside click / keyboard ───────────────────────────────────────────
    function handleOutsideClick() {
        if (menuOpen) { closeMenu(); return }
        if (bubbleOpen) { closeBubble("outside"); return }
        if (sceneOpen && sceneInteractive && !closing) {
            if (meta.close_on_click_outside === false) return
            requestClose("click_outside")
        }
    }
    function handleKey(e) {
        var k = e.key
        if (k === Qt.Key_Escape) {
            if (menuOpen) { closeMenu(); e.accepted = true; return }
            if (bubbleOpen) { closeBubble("escape"); e.accepted = true; return }
            if (sceneOpen && sceneInteractive && !closing) { requestClose("escape"); e.accepted = true; return }
            return
        }
        if (menuOpen) {
            if (k === Qt.Key_Down) { menuIndex = (menuIndex + 1) % menuItems.length; e.accepted = true; return }
            if (k === Qt.Key_Up) { menuIndex = (menuIndex - 1 + menuItems.length) % menuItems.length; e.accepted = true; return }
            if (k === Qt.Key_Return || k === Qt.Key_Enter || k === Qt.Key_Space) { activateMenuItem(menuIndex); e.accepted = true; return }
            return
        }
        if (bubbleOpen) return
        if (sceneOpen && sceneInteractive && !closing) {
            if (k === Qt.Key_Left || k === Qt.Key_Right) {
                if (hasGallery) {
                    galleryNavigate(k === Qt.Key_Left ? -1 : 1)
                    e.accepted = true
                }
                return
            }
            if (k === Qt.Key_Plus || k === Qt.Key_Equal) { zoomRequest("in"); e.accepted = true; return }
            if (k === Qt.Key_Minus) { zoomRequest("out"); e.accepted = true; return }
            if (k === Qt.Key_0) { zoomRequest("fit"); e.accepted = true; return }
        }
    }
    signal galleryNavigate(int dir)
    signal zoomRequest(string action)

    // ── spring tick (orb motion + trail + ripple + tether follow) ──────────
    readonly property int tickInterval: {
        if (!orbVisible) return 1000
        var fps = orbFps > 0 ? orbFps : 60
        var active = (orbState !== "idle" && orbState !== "arriving") || actChasing || dragging || pullActive || (trail && trail.length > 0) || rippleT >= 0
        return Math.max(8, Math.round(1000 / (active ? fps : Math.min(30, fps))))
    }
    property real _lastTick: 0
    function tick() {
        var now = Date.now()
        var dt = _lastTick > 0 ? Math.min(0.06, (now - _lastTick) / 1000) : tickInterval / 1000
        _lastTick = now
        if (dt <= 0) return
        orbTime += dt

        var size = orbSize
        var m = 24 + size / 2
        var cardMode = sceneOpen && sceneInteractive && orbVisible
        if (!actChasing && !dragging && !cardMode) {
            orbTargetX = clampX(orbBaseX, size)
            orbTargetY = clampY(orbBaseY, size)
        }
        var tx = clamp(orbTargetX, m, Math.max(m, sw - m))
        var ty = clamp(orbTargetY, m, Math.max(m, sh - m))
        if (reducedMotion) {
            orbPx = tx; orbPy = ty
            orbVX = 0; orbVY = 0
        } else {
            // spring (stiffness 460, damping ratio 0.86); integrate with fixed
            // substeps <= 16.7 ms so a long frame (interval switch, screenshot
            // stall) can never make the spring explode.
            var k = 460, c = 36.9
            var steps = Math.max(1, Math.min(8, Math.ceil(dt / 0.0167)))
            var h = dt / steps
            for (var si = 0; si < steps; si++) {
                orbVX += (k * (tx - orbPx) - c * orbVX) * h
                orbVY += (k * (ty - orbPy) - c * orbVY) * h
                orbPx += orbVX * h
                orbPy += orbVY * h
            }
            // safety clamps (never park the orb off-screen)
            orbPx = Math.max(-120, Math.min(sw + 120, orbPx))
            orbPy = Math.max(-120, Math.min(sh + 120, orbPy))
        }

        // idle bob +-3px / 4s (not while acting / dragging / reduced motion)
        if (!reducedMotion && !actChasing && !dragging && (orbState === "idle" || orbState === "arriving")) {
            orbBob = 3 * Math.sin(orbTime * Math.PI * 2 / 4)
        } else {
            orbBob = 0
        }

        // trail + arrival detection while chasing a target
        if (actChasing && !dragging) {
            var dx = tx - orbPx, dy = ty - orbPy
            var dist = Math.sqrt(dx * dx + dy * dy)
            var speed = Math.sqrt(orbVX * orbVX + orbVY * orbVY)
            if (!reducedMotion && speed > 170) {
                var tr = []
                for (var i = 0; i < trail.length; i++) {
                    var p = trail[i]
                    var a = p.a - dt / 0.24
                    if (a > 0.02) tr.push({x: p.x, y: p.y, a: a})
                }
                tr.push({x: orbPx, y: orbPy, a: 1.0})
                while (tr.length > 6) tr.shift()
                trail = tr
            }
            if (!actArrived && dist < 9 && speed < 280) onActArrived()
        } else if (trail.length > 0) {
            var tr2 = []
            for (var j = 0; j < trail.length; j++) {
                var q = trail[j]
                var a2 = q.a - dt / 0.24
                if (a2 > 0.02) tr2.push({x: q.x, y: q.y, a: a2})
            }
            trail = tr2
        }

        // tether follows the orb while active
        if (tetherActive) {
            tetherFromX = orbPx
            tetherFromY = orbPy
            if (!reducedMotion && tetherProgress >= 0.999) {
                tetherPulseT += dt / 0.5
                if (tetherPulseT > 1) tetherPulseT = 0
            }
        }

        // arrival ripple (two staggered rings over ~0.62 s each)
        if (rippleT >= 0) {
            rippleT += dt / 0.62
            if (rippleT > 1.38) rippleT = -1
        }
    }
    function onActArrived() {
        actArrived = true
        rippleX = actTarget.x
        rippleY = actTarget.y
        rippleT = 0
        holdTimer.restart()
    }

    // ── window ─────────────────────────────────────────────────────────────
    readonly property bool winVisible: !suspended && (sceneOpen || orbVisible)

    PanelWindow {
        id: win
        visible: root.winVisible
        anchors { top: true; left: true; right: true; bottom: true }
        WlrLayershell.layer: WlrLayer.Overlay
        WlrLayershell.namespace: "xyrion-overlay"
        WlrLayershell.keyboardFocus: root.needKeyboard ? WlrKeyboardFocus.Exclusive : WlrKeyboardFocus.None
        WlrLayershell.exclusionMode: ExclusionMode.Ignore
        color: "transparent"
        mask: Region {
            x: root.maskRects.length > 0 ? root.maskRects[0].x : 0
            y: root.maskRects.length > 0 ? root.maskRects[0].y : 0
            width: root.maskRects.length > 0 ? root.maskRects[0].w : 0
            height: root.maskRects.length > 0 ? root.maskRects[0].h : 0
        }

        // scene: backdrop (z 0) -> draw/highlight (16-18) -> pointer (20) -> text/hud (22-24) -> controls (40)
        BackdropLayer { app: root; th: theme; z: 0 }

        Repeater {
            model: root.sceneOpen ? root.layersOf("image") : []
            delegate: ImageViewer { app: root; th: theme; layerData: modelData; z: 10 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("gallery") : []
            delegate: GalleryViewer { app: root; th: theme; layerData: modelData; z: 10 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("draw") : []
            delegate: DrawLayer { app: root; th: theme; layerData: modelData; z: 16 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("highlight") : []
            delegate: HighlightLayer { app: root; th: theme; layerData: modelData; z: 18 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("pointer") : []
            delegate: PointerLayer { app: root; th: theme; layerData: modelData; z: 20 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("text") : []
            delegate: TextLayer { app: root; th: theme; layerData: modelData; z: 22 }
        }
        Repeater {
            model: root.sceneOpen ? root.layersOf("hud") : []
            delegate: HudLayer { app: root; th: theme; layerData: modelData; z: 24 }
        }

        ControlsBar { app: root; th: theme; z: 40 }
        OrbLayer { app: root; th: theme; z: 100 }

        // keyboard handler (focus only while interactive / bubble / menu)
        Item {
            id: keyCatcher
            anchors.fill: parent
            z: 200
            focus: root.needKeyboard && !root.bubbleOpen
            Keys.onPressed: (event) => root.handleKey(event)
        }
    }

    // ── animations ─────────────────────────────────────────────────────────
    ParallelAnimation {
        id: flyAnim
        running: false
        NumberAnimation { target: root; property: "orbScale"; from: 0.6; to: 1.0; duration: 260; easing.type: Easing.OutCubic }
        NumberAnimation { target: root; property: "orbOpacity"; from: 0; to: 1; duration: 240; easing.type: Easing.OutCubic }
    }
    NumberAnimation {
        id: tetherAnim
        target: root; property: "tetherProgress"; from: 0; to: 1; duration: 180; easing.type: Easing.OutCubic; running: false
    }
    ParallelAnimation {
        id: cardInAnim
        running: false
        NumberAnimation { target: root; property: "cardOpacity"; from: 0; to: 1; duration: 280; easing.type: Easing.OutCubic }
        NumberAnimation { target: root; property: "cardScale"; from: 0.86; to: 1.0; duration: 280; easing.type: Easing.OutCubic }
        NumberAnimation { target: root; property: "cardOffsetY"; from: 12; to: 0; duration: 280; easing.type: Easing.OutCubic }
    }
    NumberAnimation { id: cardInFast; target: root; property: "cardOpacity"; from: 0; to: 1; duration: 100; running: false }
    NumberAnimation {
        id: cardFadeOut
        target: root; property: "cardOpacity"; to: 0; duration: root.reducedMotion ? 80 : 140; easing.type: Easing.InOutQuad; running: false
        onFinished: root.finishClose()
    }

    // ── timers ─────────────────────────────────────────────────────────────
    Timer { id: tickTimer; interval: root.tickInterval; repeat: true; running: root.orbVisible && !root.suspended; onTriggered: root.tick() }
    Timer {
        id: captionHideTimer
        repeat: false
        onTriggered: root.hideCaption()
    }
    Timer { id: autoHideTimer; interval: root.autoHideMs > 0 ? root.autoHideMs : 6000; repeat: false; onTriggered: { if (!root.orbPinned && !root.bubbleOpen && !root.menuOpen && !root.actActive && !root.actChasing && (root.orbState === "idle" || root.orbState === "arriving")) root.orbHide() } }
    Timer { id: labelTimer; interval: 2000; repeat: false; onTriggered: { if (root.orbSay.length > 0) { root.orbSay = ""; root.labelVisible = root.isActiveLabelState() } else { root.labelVisible = false } } }
    Timer { id: holdTimer; interval: 2600; repeat: false; onTriggered: { if (root.actChasing || root.actActive) root.releaseAct(true) } }
    Timer { id: watchdog; interval: root.meta && root.meta.watchdog_ms > 0 ? root.meta.watchdog_ms : 600000; repeat: false; onTriggered: root.requestClose("timeout") }
    Timer { id: indicatorTimer; interval: 2000; repeat: false; onTriggered: root.showIndicator = false }
    Timer { id: hintTimer; interval: 3000; repeat: false; onTriggered: root.showHint = false }
    Timer { id: keyFocusTimer; interval: 40; repeat: false; onTriggered: { if (root.needKeyboard && !root.bubbleOpen) keyCatcher.forceActiveFocus() } }
    Timer { id: pullSettleTimer; interval: 340; repeat: false; onTriggered: {
        var cr = root.cardRect
        var tx, ty
        if (cr && cr.w > 0) { tx = cr.x + 22; ty = cr.y - 8 }
        else { tx = root.sw / 2 - 150; ty = root.sh * 0.18 }
        root.pullHolding = true
        root.orbTargetX = root.clampX(tx, root.orbSize)
        root.orbTargetY = root.clampY(ty, root.orbSize)
        if (cr && cr.w > 0) {
            root.tetherToX = cr.x + cr.w / 2
            root.tetherToY = cr.y + 18
        } else {
            root.tetherToX = root.orbTargetX
            root.tetherToY = root.orbTargetY
        }
    } }
    Timer { id: pullEndTimer; interval: 640; repeat: false; onTriggered: {
        root.pullActive = false
        if (!root.actActive && !root.actChasing) root.stopTether()
    } }
    Timer { id: cardInDelay; interval: 40; repeat: false; onTriggered: cardInAnim.restart() }
    Timer { id: suspendTimer; interval: 1500; repeat: false; onTriggered: { root.suspended = false } }
    Timer { id: shutdownTimer; interval: 90; repeat: false; onTriggered: Qt.quit() }

    // ── IPC socket ─────────────────────────────────────────────────────────
    function handleLine(line) {
        var s = String(line || "").trim()
        if (s.length === 0) return
        var msg
        try {
            msg = JSON.parse(s)
        } catch (e) {
            emit({event: "error", message: "invalid json: " + s.substring(0, 80)})
            return
        }
        if (!msg || typeof msg !== "object") return
        handleMessage(msg)
    }

    function handleMessage(msg) {
        var op = msg.op
        if (op === "ping") {
            replyOk(msg, {
                pong: true, v: 1, reduced_motion: reducedMotion,
                scene: meta.id, scene_open: sceneOpen, interactive: sceneInteractive,
                layers: sceneLayers.length, orb_visible: orbVisible, orb_state: orbState,
                orb_px: Math.round(orbPx), orb_py: Math.round(orbPy),
                orb_base_x: Math.round(orbBaseX), orb_base_y: Math.round(orbBaseY),
                orb_pinned: orbPinned, orb_act: actChasing, orb_tether: tetherActive,
                tether_to_x: Math.round(tetherToX), tether_to_y: Math.round(tetherToY),
                tether_prog: Math.round(tetherProgress * 100) / 100,
                bubble_open: bubbleOpen, menu_open: menuOpen,
                sw: sw, sh: sh, t: Date.now()
            })
            return
        }
        if (op === "show") { handleShow(msg); return }
        if (op === "update") { handleUpdate(msg); return }
        if (op === "append") { handleAppend(msg); return }
        if (op === "clear") { handleClear(msg); return }
        if (op === "suspend") {
            var ms = msg.ms !== undefined ? Number(msg.ms) : 1500
            if (isNaN(ms) || ms <= 0) ms = 1500
            suspendTimer.stop()
            suspended = true
            suspendTimer.interval = Math.round(ms)
            suspendTimer.restart()
            replyOk(msg, {suspended: true, ms: Math.round(ms)})
            return
        }
        if (op === "config") {
            if (msg.reduced_motion !== undefined) cfgReduced = !!msg.reduced_motion
            if (msg.orb_fps !== undefined) orbFps = clamp(Number(msg.orb_fps) || 60, 10, 120)
            if (msg.orb_size !== undefined) orbBaseSize = clamp(Number(msg.orb_size) || 64, 40, 120)
            if (msg.accent !== undefined) orbAccent = msg.accent
            replyOk(msg, {reduced_motion: reducedMotion, orb_fps: orbFps, orb_size: orbBaseSize})
            return
        }
        if (op === "shutdown") {
            replyOk(msg)
            shutdownTimer.restart()
            return
        }
        if (op === "orb") { handleOrb(msg); return }
        replyErr(msg, "unknown op: " + op)
    }

    function handleUpdate(msg) {
        if (!sceneOpen) { replyOk(msg, {scene_id: ""}); return }
        var patch = {}
        var src = msg.patch && typeof msg.patch === "object" ? msg.patch : (msg.scene && typeof msg.scene === "object" ? msg.scene : null)
        if (src) { for (var k in src) patch[k] = src[k] }
        // flat fields on the message itself (except protocol keys)
        for (var k2 in msg) {
            if (k2 === "v" || k2 === "id" || k2 === "op" || k2 === "scene" || k2 === "patch" || k2 === "layer_id" || k2 === "layer") continue
            patch[k2] = msg[k2]
        }
        var m = {}
        for (var mk in meta) m[mk] = meta[mk]
        var touchedLayers = false
        if (patch.layers !== undefined) {
            sceneLayers = normalizeLayers(patch.layers || [])
            expiredKeys = ({})
            touchedLayers = true
        } else if (patch.layer && msg.layer_id !== undefined) {
            replaceLayer(msg.layer_id, patch.layer)
            touchedLayers = true
        }
        for (var pk in patch) {
            if (pk === "layers" || pk === "layer" || pk === "mode") continue
            if (pk === "dim") m.dim = clamp(Number(patch.dim) || 0, 0, 0.8)
            else if (pk === "close_on_click_outside") m.close_on_click_outside = patch.close_on_click_outside !== false
            else if (pk === "watchdog_ms") m.watchdog_ms = Number(patch.watchdog_ms)
            else if (pk === "title") m.title = String(patch.title)
            else if (pk === "caption") m.caption = String(patch.caption)
            else if (pk === "actions") m.actions = normalizeActions(patch.actions || [])
            else if (pk === "clear_on_new_turn") m.clear_on_new_turn = patch.clear_on_new_turn !== false
            else if (pk === "reduced_motion") sceneReduced = !!patch.reduced_motion
        }
        if (patch.mode !== undefined || touchedLayers || patch.actions !== undefined) {
            var newInter = computeInteractive({mode: patch.mode !== undefined ? patch.mode : (m.mode === "mixed" ? "mixed" : m.mode), actions: m.actions}, sceneLayers)
            if (m.mode === "interactive" || m.mode === "passive") newInter = m.mode === "interactive"
            if (patch.mode !== undefined) m.mode = patch.mode
            m.interactive = newInter
        }
        meta = m
        if (m.interactive && m.watchdog_ms > 0) watchdog.restart()
        replyOk(msg, {scene_id: m.id, mode: m.mode, interactive: m.interactive, layers: sceneLayers.length})
    }

    function replaceLayer(id, layer) {
        var l = normalizeLayers([layer])[0]
        if (!l) return false
        var out = []
        var replaced = false
        for (var i = 0; i < sceneLayers.length; i++) {
            if (sceneLayers[i]._key === id || (sceneLayers[i].id !== undefined && String(sceneLayers[i].id) === String(id))) {
                out.push(l)
                replaced = true
            } else out.push(sceneLayers[i])
        }
        if (!replaced) out.push(l)
        sceneLayers = out
        delete expiredKeys[id]
        return true
    }

    function handleAppend(msg) {
        var raw = []
        if (msg.layer) raw.push(msg.layer)
        if (msg.layers && msg.layers.length) raw = raw.concat(msg.layers)
        var fresh = normalizeLayers(raw)
        if (fresh.length === 0) { replyOk(msg, {layers: sceneLayers.length, appended: 0}); return }
        if (!sceneOpen) {
            // open a new scene with these layers
            handleShow({id: msg.id, scene: {mode: msg.mode, dim: msg.dim, layers: raw, actions: msg.actions, close_on_click_outside: msg.close_on_click_outside, watchdog_ms: msg.watchdog_ms, title: msg.title, caption: msg.caption}})
            return
        }
        var out = []
        var replacedIds = {}
        for (var i = 0; i < fresh.length; i++) {
            if (fresh[i].id !== undefined) replacedIds[String(fresh[i].id)] = true
        }
        for (var j = 0; j < sceneLayers.length; j++) {
            var ex = sceneLayers[j]
            if (ex.id !== undefined && replacedIds[String(ex.id)]) continue
            out.push(ex)
        }
        for (var f = 0; f < fresh.length; f++) out.push(fresh[f])
        sceneLayers = out
        // recompute interactivity if the scene is mixed/auto
        if (meta.mode !== "interactive" && meta.mode !== "passive") {
            var newInter = computeInteractive({mode: "mixed", actions: meta.actions}, out)
            if (newInter !== meta.interactive) {
                var m = {}
                for (var mk in meta) m[mk] = meta[mk]
                m.interactive = newInter
                meta = m
                if (newInter) {
                    showIndicator = true; indicatorTimer.restart()
                    showHint = true; hintTimer.restart()
                    if (m.watchdog_ms > 0) watchdog.restart()
                    startCardPull()
                }
            }
        } else if (meta.interactive && sceneInteractive) {
            // card already open: keep pull settled; no restart
        }
        replyOk(msg, {appended: fresh.length, layers: out.length, scene_id: meta.id, interactive: sceneInteractive})
    }

    function handleClear(msg) {
        var all = msg.all === true || (msg.layer_id === undefined && msg.layer === undefined && msg.layers === undefined)
        if (all) {
            if (!sceneOpen) { replyOk(msg, {cleared: 0}); return }
            var n = sceneLayers.length
            clearScene("clear")
            replyOk(msg, {cleared: n, all: true})
            return
        }
        if (msg.layers && msg.layers.length) {
            var removedN = 0
            for (var q = 0; q < msg.layers.length; q++) {
                var key = msg.layers[q]
                var out = []
                for (var i = 0; i < sceneLayers.length; i++) {
                    var l = sceneLayers[i]
                    if (l._key === key || (l.id !== undefined && String(l.id) === String(key))) removedN += 1
                    else out.push(l)
                }
                sceneLayers = out
            }
            if (sceneLayers.length === 0 && sceneOpen) clearScene("clear")
            else if (removedN > 0) expireIfAllDone()
            replyOk(msg, {cleared: removedN, layers: sceneLayers.length})
            return
        }
        var lid = msg.layer_id !== undefined ? msg.layer_id : msg.layer
        if (!sceneOpen || lid === undefined) { replyOk(msg, {cleared: 0}); return }
        var ok = removeLayer(lid)
        replyOk(msg, {cleared: ok ? 1 : 0, layers: sceneLayers.length, scene_id: meta.id})
    }
    function expireIfAllDone() {
        if (!sceneOpen) return
        var all = sceneLayers.length > 0
        for (var i = 0; i < sceneLayers.length; i++) if (!expiredKeys[sceneLayers[i]._key]) { all = false; break }
        if (all && !sceneInteractive) { closeReason = "timeout"; finishClose() }
    }

    function handleOrb(msg) {
        var action = msg.action || msg.op2 || ""
        if (action === "show") { orbShow(msg); replyOrb(msg); return }
        if (action === "hide") { orbHide(); replyOrb(msg); return }
        if (action === "toggle") { if (orbVisible) orbHide(); else orbShow(msg); replyOrb(msg); return }
        if (action === "state") {
            if (msg.state === undefined) { replyErr(msg, "orb state: missing state"); return }
            if (msg.say !== undefined) orbSay = msg.say ? String(msg.say) : ""
            orbSetState(msg.state)
            replyOrb(msg); return
        }
        if (action === "pos") {
            if (!orbSetPos(msg.x, msg.y)) { replyErr(msg, "orb pos: missing x/y"); return }
            replyOrb(msg); return
        }
        if (action === "pin") {
            orbPinned = msg.pinned !== undefined ? !!msg.pinned : !orbPinned
            if (orbPinned) autoHideTimer.stop()
            else startAutoHide()
            replyOrb(msg); return
        }
        if (action === "bubble") {
            if (msg.say !== undefined) orbSay = msg.say ? String(msg.say) : ""
            openBubble()
            replyOrb(msg); return
        }
        if (action === "bubble_close") { closeBubble("op", true); replyOrb(msg); return }
        if (action === "menu_close") { closeMenu(true); replyOrb(msg); return }
        if (action === "menu") { openMenu(); replyOrb(msg); return }
        if (action === "say") { setSay(msg.say !== undefined ? msg.say : msg.text); replyOrb(msg); return }
        if (action === "caption") {
            setCaption(msg.text, msg.role, msg.ttl_ms)
            replyOrb(msg); return
        }
        if (action === "caption_hide") {
            var delay = Number(msg.delay_ms)
            if (isFinite(delay) && delay > 0) {
                captionHideTimer.interval = delay
                captionHideTimer.restart()
            } else {
                hideCaption()
            }
            replyOrb(msg); return
        }
        if (action === "act") {
            if (!orbAct(msg)) { replyErr(msg, "orb act: missing x/y"); return }
            replyOrb(msg); return
        }
        if (action === "user") { orbUser(); replyOrb(msg); return }
        replyErr(msg, "unknown orb action: " + action)
    }

    // ── socket server ──────────────────────────────────────────────────────
    Process {
        id: prep
        command: ["sh", "-c", "rm -f '" + root.sockPath + "'"]
        onExited: server.active = true
    }
    Process {
        id: chmodOnConnect
        command: ["sh", "-c", "chmod 600 '" + root.sockPath + "' 2>/dev/null; true"]
        onExited: {
            if (root.pendingReadySock) {
                root.client = root.pendingReadySock
                root.send({event: "ready", v: 1})
                root.pendingReadySock = null
            }
        }
    }

    SocketServer {
        id: server
        active: false
        path: root.sockPath
        handler: Component {
            Socket {
                id: sock
                parser: SplitParser {
                    onRead: (line) => {
                        root.client = sock
                        root.handleLine(line)
                    }
                }
                onConnectionStateChanged: {
                    if (connected) {
                        root.client = sock
                        // chmod 0600 first, then announce ready (no race for clients
                        // that wait for the handshake before checking the socket mode)
                        root.pendingReadySock = sock
                        chmodOnConnect.running = true
                        console.log("xyrion-overlay: client connected")
                    } else {
                        if (root.client === sock) root.client = null
                        if (root.pendingReadySock === sock) root.pendingReadySock = null
                        console.log("xyrion-overlay: client disconnected")
                    }
                }
                onError: (e) => console.log("xyrion-overlay: socket error " + e)
            }
        }
    }

    // ── bootstrap ──────────────────────────────────────────────────────────
    Component.onCompleted: {
        console.log("xyrion-overlay: booting (sock=" + sockPath + ", reduced=" + reducedMotion + ")")
        initOrbBase()
        prep.running = true
        // ensure the socket is 0600 as soon as it appears
        Quickshell.execDetached(["sh", "-c",
            "for i in $(seq 1 300); do if [ -S '" + sockPath + "' ]; then chmod 600 '" + sockPath + "' 2>/dev/null; break; fi; sleep 0.01; done"])
    }
    onSwChanged: {
        if (orbBaseX < 0) initOrbBase()
        else {
            orbBaseX = clampBaseX(orbBaseX)
            orbBaseY = clampBaseY(orbBaseY)
        }
    }
    onNeedKeyboardChanged: {
        if (needKeyboard && !bubbleOpen) keyFocusTimer.restart()
    }
    onBubbleOpenChanged: {
        if (!bubbleOpen && needKeyboard) keyFocusTimer.restart()
    }
}
