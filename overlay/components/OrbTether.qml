import QtQuick

// Overlay canvas for the AI cursor: tether (orb -> target) with draw-on,
// gradient + glow, travelling pulse, arrival ripple and motion trail.
// Everything is hidden/cleared under reduced motion (root drives the props).
Item {
    id: root
    property var app
    property var th

    anchors.fill: parent

    property bool tetherActive: false
    property real fromX: 0
    property real fromY: 0
    property real toX: 0
    property real toY: 0
    property real progress: 1.0
    property real pulseT: 0.0
    property var trail: []
    property real rippleT: -1.0
    property real rippleX: 0
    property real rippleY: 0
    property color accent: th ? th.accent : "#22d3ee"
    property bool active: tetherActive || (trail && trail.length > 0) || rippleT >= 0

    onTetherActiveChanged: canvas.requestPaint()
    onFromXChanged: canvas.requestPaint()
    onFromYChanged: canvas.requestPaint()
    onToXChanged: canvas.requestPaint()
    onToYChanged: canvas.requestPaint()
    onProgressChanged: canvas.requestPaint()
    onPulseTChanged: canvas.requestPaint()
    onTrailChanged: canvas.requestPaint()
    onRippleTChanged: canvas.requestPaint()
    onRippleXChanged: canvas.requestPaint()
    onRippleYChanged: canvas.requestPaint()

    Canvas {
        id: canvas
        anchors.fill: parent
        visible: root.active
        renderStrategy: Canvas.Cooperative
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var c = root.accent
            var cr = Math.round(c.r * 255), cg = Math.round(c.g * 255), cb = Math.round(c.b * 255)
            var acc = "rgba(" + cr + "," + cg + "," + cb + ","
            var white = "rgba(235,252,255,"

            // ── trail: fading dots behind the moving orb ──
            var tr = root.trail || []
            for (var ti = 0; ti < tr.length; ti++) {
                var p = tr[ti]
                var a = p.a * 0.55
                if (a <= 0.01) continue
                var rr = 3.0 + 5.0 * p.a
                var gg = ctx.createRadialGradient(p.x, p.y, 0, p.x, p.y, rr * 2.6)
                gg.addColorStop(0, white + (a * 0.8) + ")")
                gg.addColorStop(0.4, acc + (a * 0.7) + ")")
                gg.addColorStop(1, acc + "0)")
                ctx.fillStyle = gg
                ctx.beginPath(); ctx.arc(p.x, p.y, rr * 2.6, 0, Math.PI * 2); ctx.fill()
            }

            // ── arrival ripples (2 staggered rings) ──
            if (root.rippleT >= 0) {
                for (var k = 0; k < 2; k++) {
                    var rt = root.rippleT - k * 0.32
                    if (rt < 0 || rt > 1) continue
                    var rad = 16 + 58 * rt
                    var ra = (1 - rt) * (k === 0 ? 0.85 : 0.55)
                    ctx.strokeStyle = acc + ra + ")"
                    ctx.lineWidth = 2.2 - 1.0 * rt
                    ctx.beginPath(); ctx.arc(root.rippleX, root.rippleY, rad, 0, Math.PI * 2); ctx.stroke()
                    // soft glow ring
                    ctx.strokeStyle = acc + (ra * 0.22) + ")"
                    ctx.lineWidth = 7
                    ctx.beginPath(); ctx.arc(root.rippleX, root.rippleY, rad, 0, Math.PI * 2); ctx.stroke()
                }
            }

            // ── tether: cubic-ish bezier with a gentle arc ──
            if (root.tetherActive && root.progress > 0.001) {
                var x0 = root.fromX, y0 = root.fromY, x1 = root.toX, y1 = root.toY
                var dx = x1 - x0, dy = y1 - y0
                var dist = Math.sqrt(dx * dx + dy * dy)
                if (dist > 1) {
                    var nx = -dy / dist, ny = dx / dist
                    var arc = Math.min(70, dist * 0.22)
                    // control points: lift away from the orb toward the target
                    var c1x = x0 + dx * 0.32 + nx * arc
                    var c1y = y0 + dy * 0.32 + ny * arc
                    var c2x = x0 + dx * 0.68 + nx * arc * 0.55
                    var c2y = y0 + dy * 0.68 + ny * arc * 0.55
                    var N = 48
                    var pts = []
                    var maxI = Math.max(1, Math.floor(N * root.progress))
                    for (var i = 0; i <= maxI; i++) {
                        var t = (i / N)
                        var u = 1 - t
                        var px = u * u * u * x0 + 3 * u * u * t * c1x + 3 * u * t * t * c2x + t * t * t * x1
                        var py = u * u * u * y0 + 3 * u * u * t * c1y + 3 * u * t * t * c2y + t * t * t * y1
                        pts.push([px, py])
                    }
                    if (pts.length >= 2) {
                        var grad = ctx.createLinearGradient(x0, y0, x1, y1)
                        grad.addColorStop(0.0, acc + "0.96)")
                        grad.addColorStop(0.6, acc + "0.72)")
                        grad.addColorStop(1.0, acc + "0.22)")
                        ctx.lineCap = "round"
                        ctx.lineJoin = "round"
                        // glow pass
                        ctx.strokeStyle = grad
                        ctx.globalAlpha = 0.30
                        ctx.lineWidth = 8
                        ctx.beginPath()
                        ctx.moveTo(pts[0][0], pts[0][1])
                        for (var q = 1; q < pts.length; q++) ctx.lineTo(pts[q][0], pts[q][1])
                        ctx.stroke()
                        // crisp pass
                        ctx.globalAlpha = 1.0
                        ctx.lineWidth = 2.6
                        ctx.beginPath()
                        ctx.moveTo(pts[0][0], pts[0][1])
                        for (var q2 = 1; q2 < pts.length; q2++) ctx.lineTo(pts[q2][0], pts[q2][1])
                        ctx.stroke()
                        // travelling pulse head
                        if (root.progress >= 0.999) {
                            var pt = root.pulseT
                            var tt = pt
                            var uu = 1 - tt
                            var hx = uu * uu * uu * x0 + 3 * uu * uu * tt * c1x + 3 * uu * tt * tt * c2x + tt * tt * tt * x1
                            var hy = uu * uu * uu * y0 + 3 * uu * uu * tt * c1y + 3 * uu * tt * tt * c2y + tt * tt * tt * y1
                            var hg = ctx.createRadialGradient(hx, hy, 0, hx, hy, 14)
                            hg.addColorStop(0, white + "0.95)")
                            hg.addColorStop(0.35, acc + "0.75)")
                            hg.addColorStop(1, acc + "0)")
                            ctx.fillStyle = hg
                            ctx.beginPath(); ctx.arc(hx, hy, 14, 0, Math.PI * 2); ctx.fill()
                        }
                    }
                }
            }
        }
    }
}
