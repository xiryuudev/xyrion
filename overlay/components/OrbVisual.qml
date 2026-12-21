import QtQuick

// Holographic orb visual:
//  1. soft outer glow (Canvas, cached radial gradient)
//  2. reactor shader ported from src/ui/orb.wgsl -> orb.frag.qsb (ShaderEffect)
//  3. Canvas ring fallback if the .qsb is missing / fails to load
Item {
    id: root
    property var app
    property var th
    property real uTime: 0
    property real uState: 1       // 0 booting, 1 idle, 2 listening, 3 thinking, 4 executing, 5 speaking, 6 awaiting, 7 error, 8 offline
    property real uLevel: 0.0
    property real uIntensity: 1.0
    property real orbSize: 64
    property real reduced: app ? (app.reducedMotion ? 1 : 0) : 0

    implicitWidth: orbSize
    implicitHeight: orbSize

    readonly property color accent: app && app.orbAccent ? app.orbAccent : (th ? th.accent : "#22d3ee")
    readonly property color stateColor: {
        switch (Math.round(uState)) {
        case 2: return accent
        case 3: return "#b39cff"
        case 4: return "#ffb338"
        case 5: return "#8ff2ff"
        case 6: return "#ffb338"
        case 7: return "#fd4663"
        case 8: return "#3a7b85"
        default: return accent
        }
    }
    readonly property real glowStrength: {
        switch (Math.round(uState)) {
        case 7: return 0.95
        case 6: return 0.85
        case 3: return 0.8
        case 8: return 0.3
        case 1: return 0.62
        default: return 0.8
        }
    }
    readonly property bool shaderFailed: shader.status !== 0 && shader.status !== 1

    // ── outer glow ──────────────────────────────────────────────────────────
    Canvas {
        id: glow
        anchors.centerIn: parent
        width: root.orbSize * 2.4
        height: width
        opacity: root.glowStrength
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var c = root.stateColor
            var r = Math.round(c.r * 255), g = Math.round(c.g * 255), b = Math.round(c.b * 255)
            var cx = w / 2, cy = h / 2
            var rad = w * 0.5
            var grd = ctx.createRadialGradient(cx, cy, rad * 0.12, cx, cy, rad)
            grd.addColorStop(0.0, "rgba(" + r + "," + g + "," + b + ",0.50)")
            grd.addColorStop(0.35, "rgba(" + r + "," + g + "," + b + ",0.22)")
            grd.addColorStop(0.65, "rgba(" + r + "," + g + "," + b + ",0.07)")
            grd.addColorStop(1.0, "rgba(" + r + "," + g + "," + b + ",0)")
            ctx.fillStyle = grd
            ctx.fillRect(0, 0, w, h)
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
    }
    Connections {
        target: root
        function onStateColorChanged() { glow.requestPaint() }
    }

    // ── reactor shader (primary) ────────────────────────────────────────────
    ShaderEffect {
        id: shader
        anchors.centerIn: parent
        width: root.orbSize
        height: root.orbSize
        visible: status === 0
        // NOTE: property names must match the uniform block member names in orb.frag.
        property real uTime: root.uTime
        property real uState: root.uState
        property real uLevel: root.uLevel
        property color uAccent: root.accent
        property real uIntensity: root.uIntensity
        fragmentShader: "orb.frag.qsb"
    }

    // ── Canvas fallback (ring + arcs) ───────────────────────────────────────
    Canvas {
        id: fb
        anchors.centerIn: parent
        width: root.orbSize * 1.16
        height: width
        visible: root.shaderFailed
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var c = root.stateColor
            var r = Math.round(c.r * 255), g = Math.round(c.g * 255), b = Math.round(c.b * 255)
            var white = "rgba(240,252,255,"
            var cx = w / 2, cy = h / 2, R = w / 2
            var t = root.uTime
            var st = Math.round(root.uState)
            var speed = st === 3 ? 2.0 : (st === 4 ? 1.7 : (st === 5 ? 1.5 : (st === 7 ? 2.2 : 0.7)))
            var spin = t * (0.4 + 0.45 * speed)

            // Core glow.
            var core = ctx.createRadialGradient(cx, cy, 0, cx, cy, R * 0.62)
            core.addColorStop(0.0, white + "0.95)")
            core.addColorStop(0.22, "rgba(" + r + "," + g + "," + b + ",0.92)")
            core.addColorStop(0.55, "rgba(" + r + "," + g + "," + b + ",0.34)")
            core.addColorStop(1.0, "rgba(" + r + "," + g + "," + b + ",0)")
            ctx.fillStyle = core
            ctx.beginPath(); ctx.arc(cx, cy, R * 0.62, 0, Math.PI * 2); ctx.fill()

            // Cross flare.
            ctx.save()
            ctx.globalCompositeOperation = "lighter"
            var fx = ctx.createLinearGradient(cx - R * 0.9, cy, cx + R * 0.9, cy)
            fx.addColorStop(0, "rgba(" + r + "," + g + "," + b + ",0)")
            fx.addColorStop(0.5, "rgba(235,250,255,0.55)")
            fx.addColorStop(1, "rgba(" + r + "," + g + "," + b + ",0)")
            ctx.fillStyle = fx
            ctx.fillRect(cx - R * 0.9, cy - 1, R * 1.8, 2)
            var fy = ctx.createLinearGradient(cx, cy - R * 0.9, cx, cy + R * 0.9)
            fy.addColorStop(0, "rgba(" + r + "," + g + "," + b + ",0)")
            fy.addColorStop(0.5, "rgba(235,250,255,0.45)")
            fy.addColorStop(1, "rgba(" + r + "," + g + "," + b + ",0)")
            ctx.fillStyle = fy
            ctx.fillRect(cx - 1, cy - R * 0.9, 2, R * 1.8)

            // Rotating segmented ring.
            ctx.lineCap = "butt"
            ctx.strokeStyle = "rgba(" + r + "," + g + "," + b + ",0.95)"
            ctx.lineWidth = Math.max(2, R * 0.055)
            for (var i = 0; i < 6; i++) {
                var a0 = spin * 1.15 + i * (Math.PI * 2 / 6)
                ctx.beginPath()
                ctx.arc(cx, cy, R * 0.68, a0, a0 + 0.56)
                ctx.stroke()
            }
            // Counter-rotating fine dashes.
            ctx.strokeStyle = "rgba(210,245,255,0.62)"
            ctx.lineWidth = Math.max(1, R * 0.02)
            for (var j = 0; j < 30; j++) {
                var a1 = -spin * 1.9 + j * (Math.PI * 2 / 30)
                ctx.beginPath()
                ctx.arc(cx, cy, R * 0.79, a1, a1 + 0.11)
                ctx.stroke()
            }
            // Outer thin ring.
            ctx.strokeStyle = "rgba(" + r + "," + g + "," + b + ",0.52)"
            ctx.lineWidth = Math.max(1, R * 0.018)
            ctx.beginPath(); ctx.arc(cx, cy, R * 0.86, 0, Math.PI * 2); ctx.stroke()
            ctx.restore()
        }
        property real time: root.uTime
        property real state: root.uState
        onTimeChanged: requestPaint()
        onStateChanged: requestPaint()
        onWidthChanged: requestPaint()
    }
    Connections {
        target: root
        function onUStateChanged() { fb.requestPaint() }
        function onStateColorChanged() { fb.requestPaint() }
        function onULevelChanged() { glow.requestPaint() }
    }
}
