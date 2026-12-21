import QtQuick

// Passive draw/ink layerData (plan.md §5.3 E): freehand strokes (smoothed, glow,
// draw-on, arrow/close), shapes (line/arrow/rect/ellipse/underline) and
// `write` callout texts. One Canvas for ink + QML texts for write.
Item {
    id: root
    property var app
    property var th
    property var layerData

    anchors.fill: parent
    visible: !!layerData

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property var strokes: (layerData && layerData.strokes) ? layerData.strokes : []
    readonly property var shapes: (layerData && layerData.shapes) ? layerData.shapes : []
    readonly property var writes: (layerData && layerData.write) ? layerData.write : []
    readonly property real lifeMs: (layerData && layerData.ttl_ms !== undefined) ? layerData.ttl_ms : 12000

    property real progress: 0
    property bool ready: false
    property real totalWeight: 1

    function isList(v) { return v !== null && v !== undefined && typeof v === "object" && typeof v.length === "number" }
    function clamp01(v) { return v < 0 ? 0 : (v > 1 ? 1 : v) }

    function pointsOf(stroke) {
        var raw = stroke.points || []
        var pts = []
        for (var i = 0; i < raw.length; i++) {
            var p = raw[i]
            if (root.isList(p)) pts.push([p[0], p[1]])
            else if (p && p.x !== undefined) pts.push([p.x, p.y])
        }
        return pts
    }
    function lenOf(pts) {
        var s = 0
        for (var i = 1; i < pts.length; i++) {
            var dx = pts[i][0] - pts[i - 1][0], dy = pts[i][1] - pts[i - 1][1]
            s += Math.sqrt(dx * dx + dy * dy)
        }
        return s
    }
    function computeWeights() {
        var total = 0
        for (var i = 0; i < strokes.length; i++) total += Math.max(24, lenOf(pointsOf(strokes[i])))
        total += shapes.length * 90
        root.totalWeight = Math.max(1, total)
        return total
    }
    readonly property real drawDur: {
        var total = 0
        for (var i = 0; i < strokes.length; i++) total += lenOf(pointsOf(strokes[i]))
        total += shapes.length * 120
        if (total <= 0) return 160
        return Math.min(700, Math.max(300, 240 + total * 0.32))
    }

    Component.onCompleted: {
        computeWeights()
        if (app && app.reducedMotion) {
            progress = 1
            ready = true
            opacity = 0
            fadeInFast.restart()
        } else {
            progress = 0
            ready = true
            opacity = 0
            fadeInAnim.restart()
            drawAnim.restart()
        }
        if (lifeMs > 0) lifeTimer.restart()
    }

    ParallelAnimation {
        id: fadeInAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: 160; easing.type: Easing.OutCubic }
    }
    NumberAnimation { id: fadeInFast; target: root; property: "opacity"; from: 0; to: 1; duration: 100; running: false }
    NumberAnimation {
        id: drawAnim
        target: root; property: "progress"; from: 0; to: 1; duration: root.drawDur; easing.type: Easing.OutCubic; running: false
    }
    Timer {
        id: lifeTimer
        interval: Math.max(250, root.lifeMs - (root.app && root.app.reducedMotion ? 100 : 320))
        repeat: false
        onTriggered: fadeOutAnim.restart()
    }
    SequentialAnimation {
        id: fadeOutAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 320; easing.type: Easing.InOutQuad }
        ScriptAction { script: { if (root.app && root.layerData) root.app.layerDone(root.layerData._key) } }
    }

    function strokeColor(c, def) {
        if (!c) return def
        if (c === "accent") return root.th.accent
        if (c === "attention") return root.th.attention
        if (c === "error") return root.th.error
        if (c === "success") return root.th.success
        if (c === "text") return root.th.text
        return c
    }
    function rgbaStr(c, a) {
        return "rgba(" + Math.round(c.r * 255) + "," + Math.round(c.g * 255) + "," + Math.round(c.b * 255) + "," + a + ")"
    }

    Canvas {
        id: canvas
        anchors.fill: parent
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var totalW = root.totalWeight
            var acc = 0
            var gp = root.progress

            // ── strokes ──
            for (var si = 0; si < root.strokes.length; si++) {
                var st = root.strokes[si]
                var pts = root.pointsOf(st)
                if (pts.length < 2) continue
                var sw0 = Math.max(24, root.lenOf(pts))
                var lp = root.clamp01((gp * totalW - acc) / sw0)
                acc += sw0
                if (lp <= 0) continue
                var col = root.strokeColor(st.color, root.th.accent)
                var lw = st.width || 4
                lw = Math.max(2.5, Math.min(7, lw))
                // partial polyline by cumulative length
                var cum = 0
                var target = root.lenOf(pts) * lp
                var draw = [pts[0]]
                for (var pi = 1; pi < pts.length; pi++) {
                    var dx = pts[pi][0] - pts[pi - 1][0], dy = pts[pi][1] - pts[pi - 1][1]
                    var segL = Math.sqrt(dx * dx + dy * dy)
                    if (cum + segL <= target) {
                        draw.push(pts[pi]); cum += segL
                    } else {
                        var f = segL > 0 ? (target - cum) / segL : 0
                        if (f > 0.02) draw.push([pts[pi - 1][0] + dx * f, pts[pi - 1][1] + dy * f])
                        break
                    }
                }
                if (draw.length >= 2) {
                    // smoothed path (quadratic midpoint)
                    var path = function() {
                        ctx.beginPath()
                        ctx.moveTo(draw[0][0], draw[0][1])
                        if (draw.length === 2) {
                            ctx.lineTo(draw[1][0], draw[1][1])
                            return
                        }
                        for (var k = 1; k < draw.length - 1; k++) {
                            var mx = (draw[k][0] + draw[k + 1][0]) / 2
                            var my = (draw[k][1] + draw[k + 1][1]) / 2
                            ctx.quadraticCurveTo(draw[k][0], draw[k][1], mx, my)
                        }
                        var last = draw[draw.length - 1]
                        ctx.lineTo(last[0], last[1])
                    }
                    ctx.lineCap = "round"
                    ctx.lineJoin = "round"
                    if (st.close && lp >= 0.999) {
                        ctx.beginPath()
                        ctx.moveTo(draw[0][0], draw[0][1])
                        if (draw.length === 2) ctx.lineTo(draw[1][0], draw[1][1])
                        else {
                            for (var k2 = 1; k2 < draw.length - 1; k2++) {
                                var mx2 = (draw[k2][0] + draw[k2 + 1][0]) / 2
                                var my2 = (draw[k2][1] + draw[k2 + 1][1]) / 2
                                ctx.quadraticCurveTo(draw[k2][0], draw[k2][1], mx2, my2)
                            }
                            ctx.lineTo(draw[draw.length - 1][0], draw[draw.length - 1][1])
                        }
                        ctx.closePath()
                    } else {
                        path()
                    }
                    // glow pass
                    ctx.strokeStyle = root.rgbaStr(col, 0.20)
                    ctx.lineWidth = lw + 7
                    ctx.stroke()
                    // main pass
                    ctx.strokeStyle = root.rgbaStr(col, 0.96)
                    ctx.lineWidth = lw
                    if (st.close && lp >= 0.999) { ctx.fillStyle = root.rgbaStr(col, 0.10); ctx.fill() }
                    ctx.stroke()
                    // arrowhead pop
                    if (st.arrow && lp > 0.72) {
                        var pop = root.clamp01((lp - 0.72) / 0.28)
                        var a = draw[draw.length - 1]
                        var b = draw[Math.max(0, draw.length - 2)]
                        var ang = Math.atan2(a[1] - b[1], a[0] - b[0])
                        var asz = (11 + lw * 1.7) * (0.5 + 0.5 * pop)
                        ctx.fillStyle = root.rgbaStr(col, 0.96)
                        ctx.beginPath()
                        ctx.moveTo(a[0] + Math.cos(ang) * asz * 0.7, a[1] + Math.sin(ang) * asz * 0.7)
                        ctx.lineTo(a[0] + Math.cos(ang + 2.5) * asz, a[1] + Math.sin(ang + 2.5) * asz)
                        ctx.lineTo(a[0] + Math.cos(ang - 2.5) * asz, a[1] + Math.sin(ang - 2.5) * asz)
                        ctx.closePath(); ctx.fill()
                    }
                }
            }

            // ── shapes ──
            for (var hi = 0; hi < root.shapes.length; hi++) {
                var sh = root.shapes[hi]
                var wgt = 90
                var lp2 = root.clamp01((gp * totalW - acc) / wgt)
                acc += wgt
                if (lp2 <= 0) continue
                var col2 = root.strokeColor(sh.color, root.th.accent)
                var lw2 = Math.max(2.5, Math.min(7, sh.width || 3.5))
                var type = sh.type || "line"
                var rect = null
                if (sh.rect) {
                    rect = root.isList(sh.rect)
                        ? {x: sh.rect[0], y: sh.rect[1], w: sh.rect[2], h: sh.rect[3]}
                        : {x: sh.rect.x || 0, y: sh.rect.y || 0, w: sh.rect.w !== undefined ? sh.rect.w : (sh.rect.width || 0), h: sh.rect.h !== undefined ? sh.rect.h : (sh.rect.height || 0)}
                } else if (sh.x !== undefined && sh.y !== undefined) {
                    rect = {x: sh.x, y: sh.y, w: sh.w || 0, h: sh.h || 0}
                }
                var from = sh.from || (sh.x1 !== undefined ? [sh.x1, sh.y1] : null)
                var to = sh.to || (sh.x2 !== undefined ? [sh.x2, sh.y2] : null)
                if (root.isList(from)) from = {x: from[0], y: from[1]}
                if (root.isList(to)) to = {x: to[0], y: to[1]}
                if (rect && (type === "rect" || type === "box" || type === "ellipse" || type === "circle")) {
                    var x = rect.x, y = rect.y, rw = rect.w, rh = rect.h
                    if (type === "ellipse" || type === "circle") {
                        var cx = x + rw / 2, cy = y + rh / 2
                        ctx.strokeStyle = root.rgbaStr(col2, 0.20); ctx.lineWidth = lw2 + 7
                        ctx.beginPath(); ctx.ellipse(cx, cy, rw / 2, rh / 2, 0, -Math.PI / 2, -Math.PI / 2 + Math.PI * 2 * lp2); ctx.stroke()
                        ctx.strokeStyle = root.rgbaStr(col2, 0.96); ctx.lineWidth = lw2
                        ctx.beginPath(); ctx.ellipse(cx, cy, rw / 2, rh / 2, 0, -Math.PI / 2, -Math.PI / 2 + Math.PI * 2 * lp2); ctx.stroke()
                    } else {
                        var rr = Math.min(10, rw / 2, rh / 2)
                        // perimeter polyline for draw-on
                        var q = []
                        function crn(ccx, ccy, a0, a1) {
                            for (var kk = 0; kk <= 6; kk++) {
                                var aa = a0 + (a1 - a0) * (kk / 6)
                                q.push([ccx + Math.cos(aa) * rr, ccy + Math.sin(aa) * rr])
                            }
                        }
                        q.push([x + rr, y]); q.push([x + rw - rr, y]); crn(x + rw - rr, y + rr, -Math.PI / 2, 0)
                        q.push([x + rw, y + rh - rr]); crn(x + rw - rr, y + rh - rr, 0, Math.PI / 2)
                        q.push([x + rr, y + rh]); crn(x + rr, y + rh - rr, Math.PI / 2, Math.PI)
                        q.push([x, y + rr]); crn(x + rr, y + rr, Math.PI, Math.PI * 1.5); q.push([x + rr, y])
                        var nn = Math.max(2, Math.floor(q.length * lp2))
                        ctx.lineCap = "round"; ctx.lineJoin = "round"
                        ctx.strokeStyle = root.rgbaStr(col2, 0.20); ctx.lineWidth = lw2 + 7
                        ctx.beginPath(); ctx.moveTo(q[0][0], q[0][1]); for (var q1 = 1; q1 < nn; q1++) ctx.lineTo(q[q1][0], q[q1][1]); ctx.stroke()
                        ctx.strokeStyle = root.rgbaStr(col2, 0.96); ctx.lineWidth = lw2
                        ctx.beginPath(); ctx.moveTo(q[0][0], q[0][1]); for (var q2 = 1; q2 < nn; q2++) ctx.lineTo(q[q2][0], q[q2][1]); ctx.stroke()
                    }
                } else if (from && to) {
                    var x1 = from.x, y1 = from.y, x2 = to.x, y2 = to.y
                    var ex = x1 + (x2 - x1) * lp2, ey = y1 + (y2 - y1) * lp2
                    ctx.lineCap = "round"
                    ctx.strokeStyle = root.rgbaStr(col2, 0.20); ctx.lineWidth = lw2 + 7
                    ctx.beginPath(); ctx.moveTo(x1, y1); ctx.lineTo(ex, ey); ctx.stroke()
                    ctx.strokeStyle = root.rgbaStr(col2, 0.96); ctx.lineWidth = lw2
                    ctx.beginPath(); ctx.moveTo(x1, y1); ctx.lineTo(ex, ey); ctx.stroke()
                    if ((type === "arrow" || sh.arrow) && lp2 > 0.72) {
                        var pop2 = root.clamp01((lp2 - 0.72) / 0.28)
                        var ang2 = Math.atan2(y2 - y1, x2 - x1)
                        var asz2 = (12 + lw2 * 1.8) * (0.5 + 0.5 * pop2)
                        ctx.fillStyle = root.rgbaStr(col2, 0.96)
                        ctx.beginPath()
                        ctx.moveTo(x2 + Math.cos(ang2) * asz2 * 0.6, y2 + Math.sin(ang2) * asz2 * 0.6)
                        ctx.lineTo(x2 + Math.cos(ang2 + 2.5) * asz2, y2 + Math.sin(ang2 + 2.5) * asz2)
                        ctx.lineTo(x2 + Math.cos(ang2 - 2.5) * asz2, y2 + Math.sin(ang2 - 2.5) * asz2)
                        ctx.closePath(); ctx.fill()
                    }
                } else if (rect && type === "underline") {
                    var ux = rect.x, uy = rect.y, uw = rect.w
                    ctx.lineCap = "round"
                    ctx.strokeStyle = root.rgbaStr(col2, 0.20); ctx.lineWidth = lw2 + 7
                    ctx.beginPath(); ctx.moveTo(ux, uy); ctx.lineTo(ux + uw * lp2, uy); ctx.stroke()
                    ctx.strokeStyle = root.rgbaStr(col2, 0.96); ctx.lineWidth = lw2
                    ctx.beginPath(); ctx.moveTo(ux, uy); ctx.lineTo(ux + uw * lp2, uy); ctx.stroke()
                }
            }
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
    }
    Connections {
        target: root
        function onProgressChanged() { canvas.requestPaint() }
    }

    // ── write callouts (QML text pills, fade/slide 160 ms, stagger 40 ms) ──
    Repeater {
        model: root.writes
        delegate: Item {
            id: wr
            required property var modelData
            required property int index
            visible: root.ready
            readonly property real wx: Math.max(12, Math.min(root.sw - 12 - wr.width, (modelData.x !== undefined ? modelData.x : (root.isList(modelData.pos) ? modelData.pos[0] : 0))))
            readonly property real wy: Math.max(12, Math.min(root.sh - 12 - wr.height, (modelData.y !== undefined ? modelData.y : (root.isList(modelData.pos) ? modelData.pos[1] : 0))))
            x: wx
            y: wy
            width: wtxt.implicitWidth + 24
            height: wtxt.implicitHeight + 14
            opacity: 0
            transform: Translate { id: wrTr; y: 6 }
            Rectangle {
                anchors.fill: parent
                radius: 9
                color: root.th.withAlpha(root.th.surface, 0.90)
                border.color: root.th.withAlpha(root.th.attention, 0.28)
                border.width: 1
            }
            Text {
                id: wtxt
                x: 12
                y: 7
                text: wr.modelData.text || ""
                color: {
                    var c = wr.modelData.color
                    if (!c) return root.th.text
                    if (c === "accent") return root.th.accentBright
                    if (c === "attention") return root.th.attention
                    return c
                }
                font.family: root.th.sans
                font.pixelSize: wr.modelData.size || 15
                font.weight: Font.Medium
            }
            SequentialAnimation {
                running: true
                PauseAnimation { duration: root.app && root.app.reducedMotion ? 0 : wr.index * 40 + 120 }
                ParallelAnimation {
                    NumberAnimation { target: wr; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 160; easing.type: Easing.OutCubic }
                    NumberAnimation { target: wrTr; property: "y"; from: 6; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 160; easing.type: Easing.OutCubic }
                }
            }
        }
    }
}
