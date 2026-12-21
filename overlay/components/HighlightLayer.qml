import QtQuick

// Passive highlight layerData (plan.md §5.3 D): box / ellipse stroke draw-on,
// 10% fill, thin glow, label pill, auto-fade.
Item {
    id: root
    property var app
    property var th
    property var layerData

    anchors.fill: parent
    visible: !!layerData

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property string shape: layerData && layerData.shape ? layerData.shape : "box"
    readonly property color col: {
        if (!layerData || !layerData.color) return th ? th.attention : "#fff59b"
        if (layerData.color === "attention") return th.attention
        if (layerData.color === "accent") return th.accent
        if (layerData.color === "success") return th.success
        if (layerData.color === "error") return th.error
        return layerData.color
    }

    // rect: [x,y,w,h] or {x,y,w,h} or anchor.region
    readonly property var rect: {
        if (!layerData) return [0, 0, 0, 0]
        if (layerData.rect) {
            if (root.isList(layerData.rect)) return layerData.rect
            return [layerData.rect.x || 0, layerData.rect.y || 0, layerData.rect.w !== undefined ? layerData.rect.w : (layerData.rect.width || 0), layerData.rect.h !== undefined ? layerData.rect.h : (layerData.rect.height || 0)]
        }
        if (layerData.anchor && layerData.anchor.region && layerData.anchor.region.length >= 4) return layerData.anchor.region
        if (layerData.x !== undefined) return [layerData.x, layerData.y || 0, layerData.w || 0, layerData.h || 0]
        return [0, 0, 0, 0]
    }
    readonly property real rx: rect[0] || 0
    readonly property real ry: rect[1] || 0
    readonly property real rw: rect[2] || 0
    readonly property real rh: rect[3] || 0
    readonly property string labelText: layerData && layerData.label ? layerData.label : ""
    readonly property real lifeMs: (layerData && layerData.ttl_ms !== undefined) ? layerData.ttl_ms : 6000

    property real progress: 0
    property bool ready: false

    function isList(v) { return v !== null && v !== undefined && typeof v === "object" && typeof v.length === "number" }

    Component.onCompleted: {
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
    NumberAnimation {
        id: fadeInFast
        target: root; property: "opacity"; from: 0; to: 1; duration: 100; running: false
    }
    NumberAnimation {
        id: drawAnim
        target: root; property: "progress"; from: 0; to: 1; duration: 240; easing.type: Easing.OutCubic; running: false
    }
    Timer {
        id: lifeTimer
        interval: Math.max(200, root.lifeMs - (root.app && root.app.reducedMotion ? 100 : 320))
        repeat: false
        onTriggered: fadeAnim.restart()
    }
    SequentialAnimation {
        id: fadeAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 320; easing.type: Easing.InOutQuad }
        ScriptAction { script: { if (root.app && root.layerData) root.app.layerDone(root.layerData._key) } }
    }

    Canvas {
        id: canvas
        anchors.fill: parent
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var x = root.rx, y = root.ry, rw = root.rw, rh = root.rh
            if (rw <= 0 || rh <= 0) return
            var c = root.col
            var acc = "rgba(" + Math.round(c.r * 255) + "," + Math.round(c.g * 255) + "," + Math.round(c.b * 255) + ","
            var p = Math.max(0, Math.min(1, root.progress))
            var pts = []
            var i, a
            if (root.shape === "ellipse") {
                var cx = x + rw / 2, cy = y + rh / 2
                for (i = 0; i <= 72; i++) {
                    a = -Math.PI / 2 + (i / 72) * Math.PI * 2
                    pts.push([cx + Math.cos(a) * rw / 2, cy + Math.sin(a) * rh / 2])
                }
            } else {
                // rounded rect (r=10) perimeter, clockwise from top-left
                var rr = Math.min(10, rw / 2, rh / 2)
                var seg = 7
                function corner(cx, cy, a0, a1) {
                    for (var k = 0; k <= 6; k++) {
                        var aa = a0 + (a1 - a0) * (k / 6)
                        pts.push([cx + Math.cos(aa) * rr, cy + Math.sin(aa) * rr])
                    }
                }
                pts.push([x + rr, y])
                pts.push([x + rw - rr, y])
                corner(x + rw - rr, y + rr, -Math.PI / 2, 0)
                pts.push([x + rw, y + rh - rr])
                corner(x + rw - rr, y + rh - rr, 0, Math.PI / 2)
                pts.push([x + rr, y + rh])
                corner(x + rr, y + rh - rr, Math.PI / 2, Math.PI)
                pts.push([x, y + rr])
                corner(x + rr, y + rr, Math.PI, Math.PI * 1.5)
                pts.push([x + rr, y])
            }
            var n = Math.max(2, Math.floor(pts.length * p))
            // fill (10%) fades in after a third of the draw-on
            if (p > 0.12) {
                ctx.beginPath()
                ctx.moveTo(pts[0][0], pts[0][1])
                for (i = 1; i < n; i++) ctx.lineTo(pts[i][0], pts[i][1])
                ctx.closePath()
                ctx.fillStyle = acc + (0.10 * Math.min(1, (p - 0.12) / 0.4)) + ")"
                ctx.fill()
            }
            // stroke draw-on with glow
            ctx.lineCap = "round"
            ctx.lineJoin = "round"
            function strokePath() {
                ctx.beginPath()
                ctx.moveTo(pts[0][0], pts[0][1])
                for (i = 1; i < n; i++) ctx.lineTo(pts[i][0], pts[i][1])
            }
            ctx.strokeStyle = acc + "0.18)"
            ctx.lineWidth = 9
            strokePath(); ctx.stroke()
            ctx.strokeStyle = acc + "0.96)"
            ctx.lineWidth = 2.2
            strokePath(); ctx.stroke()
            // bright tip while drawing
            if (p < 0.999 && n >= 2) {
                var tip = pts[n - 1]
                var g = ctx.createRadialGradient(tip[0], tip[1], 0, tip[0], tip[1], 12)
                g.addColorStop(0, "rgba(255,255,255,0.85)")
                g.addColorStop(0.4, acc + "0.6)")
                g.addColorStop(1, acc + "0)")
                ctx.fillStyle = g
                ctx.beginPath(); ctx.arc(tip[0], tip[1], 12, 0, Math.PI * 2); ctx.fill()
            }
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
    }
    Connections {
        target: root
        function onProgressChanged() { canvas.requestPaint() }
        function onRxChanged() { canvas.requestPaint() }
        function onRyChanged() { canvas.requestPaint() }
        function onRwChanged() { canvas.requestPaint() }
        function onRhChanged() { canvas.requestPaint() }
    }

    // label pill
    Rectangle {
        visible: root.labelText.length > 0
        readonly property real pillW: Math.min(lbl.implicitWidth + 26, root.sw * 0.7)
        width: pillW
        height: 31
        x: Math.max(12, Math.min(root.sw - width - 12, root.rx + root.rw / 2 - width / 2))
        y: {
            var above = root.ry - 12 - height
            if (above >= 12) return above
            return Math.min(root.sh - 12 - height, root.ry + root.rh + 12)
        }
        radius: 10
        color: root.th.withAlpha(root.th.surface, 0.92)
        border.color: root.th.withAlpha(root.col, 0.4)
        border.width: 1
        clip: true
        Text {
            id: lbl
            x: 13
            anchors.verticalCenter: parent.verticalCenter
            width: Math.min(implicitWidth, root.sw * 0.7 - 26)
            text: root.labelText
            color: root.th.text
            font.family: root.th.sans
            font.pixelSize: 12
            font.weight: Font.Medium
            elide: Text.ElideRight
        }
    }
}
