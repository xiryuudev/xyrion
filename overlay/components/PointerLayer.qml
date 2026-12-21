import QtQuick

// Passive pointer layerData (plan.md §5.3 C): ring / pulse / arrow / spotlight + label,
// optional multi-step tour. Click-through (root keeps the mask empty for passive).
Item {
    id: root
    property var app
    property var th
    property var layerData

    anchors.fill: parent
    visible: !!layerData
    opacity: 0

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property var steps: (layerData && layerData.steps && layerData.steps.length) ? layerData.steps : []
    readonly property bool hasSteps: steps.length > 0
    readonly property string style: layerData && layerData.style ? layerData.style : "ring"
    readonly property real ringD: (layerData && layerData.radius) ? layerData.radius : 48
    readonly property string labelText: {
        if (hasSteps) return (steps[stepIdx] && steps[stepIdx].label) ? steps[stepIdx].label : ""
        return (layerData && layerData.label) ? layerData.label : ""
    }
    readonly property color col: {
        if (!layerData || !layerData.color) return th ? th.accent : "#22d3ee"
        if (layerData.color === "attention") return th.attention
        if (layerData.color === "accent") return th.accent
        if (layerData.color === "error") return th.error
        return layerData.color
    }

    property int stepIdx: 0
    property real px: sw / 2
    property real py: sh / 2
    property bool ready: false
    property real ttlLeft: 0

    Behavior on px { enabled: root.ready && root.app && !root.app.reducedMotion; NumberAnimation { duration: 260; easing.type: Easing.OutCubic } }
    Behavior on py { enabled: root.ready && root.app && !root.app.reducedMotion; NumberAnimation { duration: 260; easing.type: Easing.OutCubic } }
    onPxChanged: arrowCanvas.requestPaint()
    onPyChanged: arrowCanvas.requestPaint()

    function pointFor(obj) {
        if (!obj) return {x: sw / 2, y: sh / 2}
        if (obj.steps && obj.steps.length) {
            var s = obj.steps[root.stepIdx] || obj.steps[0]
            return pointFor(s)
        }
        if (obj.anchor) {
            if (obj.anchor.region && obj.anchor.region.length >= 4) {
                return {x: obj.anchor.region[0] + obj.anchor.region[2] / 2, y: obj.anchor.region[1] + obj.anchor.region[3] / 2}
            }
            if (obj.anchor.x !== undefined && obj.anchor.y !== undefined) return {x: obj.anchor.x, y: obj.anchor.y}
        }
        if (obj.rect && obj.rect.length >= 4) {
            return {x: obj.rect[0] + obj.rect[2] / 2, y: obj.rect[1] + obj.rect[3] / 2}
        }
        return {x: obj.x !== undefined ? obj.x : sw / 2, y: obj.y !== undefined ? obj.y : sh / 2}
    }
    function clampToScreen(p) {
        var m = 20 + root.ringD / 2
        return {x: Math.max(m, Math.min(sw - m, p.x)), y: Math.max(m, Math.min(sh - m, p.y))}
    }
    function applyStep(i, instant) {
        var p
        if (hasSteps) {
            stepIdx = Math.max(0, Math.min(steps.length - 1, i))
            p = clampToScreen(pointFor(steps[stepIdx]))
        } else {
            p = clampToScreen(pointFor(layerData))
        }
        if (instant || (app && app.reducedMotion)) { ready = false; px = p.x; py = p.y; ready = true }
        else { px = p.x; py = p.y }
    }

    readonly property real lifeMs: {
        if (hasSteps) {
            var total = 0
            for (var i = 0; i < steps.length; i++) total += (steps[i].duration_ms || 3500)
            total += 1200
            return (layerData && layerData.ttl_ms !== undefined && layerData.ttl_ms > 0) ? layerData.ttl_ms : total
        }
        if (layerData && layerData.duration_ms !== undefined) return layerData.duration_ms
        if (layerData && layerData.ttl_ms !== undefined) return layerData.ttl_ms
        return 8000
    }

    Component.onCompleted: {
        root.applyStep(0, true)
        enterAnim.restart()
        if (root.lifeMs > 0) lifeTimer.restart()
        if (root.hasSteps && root.steps.length > 1) stepTimer.restart()
    }

    // ── step timers ────────────────────────────────────────────────────────
    Timer {
        id: stepTimer
        interval: root.hasSteps ? (root.steps[Math.min(root.stepIdx, root.steps.length - 1)].duration_ms || 3500) : 3500
        repeat: false
        onTriggered: {
            if (root.stepIdx < root.steps.length - 1) {
                root.applyStep(root.stepIdx + 1, false)
                stepTimer.restart()
            }
        }
    }
    Timer {
        id: lifeTimer
        interval: Math.max(300, root.lifeMs)
        repeat: false
        onTriggered: fadeAnim.restart()
    }
    SequentialAnimation {
        id: enterAnim
        running: false
        ParallelAnimation {
            NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 220; easing.type: Easing.OutCubic }
            NumberAnimation { target: ringBox; property: "scale"; from: 0.82; to: 1.0; duration: root.app && root.app.reducedMotion ? 100 : 240; easing.type: Easing.OutCubic }
        }
    }
    SequentialAnimation {
        id: fadeAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 400; easing.type: Easing.InOutQuad }
        ScriptAction { script: { if (root.app && root.layerData) root.app.layerDone(root.layerData._key) } }
    }

    // ── arrow style: connector from the label to the point ─────────────────
    Canvas {
        id: arrowCanvas
        anchors.fill: parent
        z: -1
        visible: root.style === "arrow" && root.ready
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var c = root.col
            var acc = "rgba(" + Math.round(c.r * 255) + "," + Math.round(c.g * 255) + "," + Math.round(c.b * 255) + ","
            var sx = root.px, sy = root.py - root.ringD / 2 - 8
            var ex = root.px, ey = root.py - root.ringD / 2 - 2
            // short chevron/handle above the ring
            ctx.strokeStyle = acc + "0.85)"
            ctx.lineWidth = 2
            ctx.lineCap = "round"
            ctx.beginPath()
            ctx.moveTo(sx, sy - 26)
            ctx.lineTo(ex, ey)
            ctx.stroke()
            ctx.beginPath()
            ctx.moveTo(ex - 5, ey - 6)
            ctx.lineTo(ex, ey)
            ctx.lineTo(ex + 5, ey - 6)
            ctx.stroke()
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
    }

    // ── ring / pulse / dot ─────────────────────────────────────────────────
    Item {
        id: ringBox
        x: root.px - root.ringD / 2 - 8
        y: root.py - root.ringD / 2 - 8
        width: root.ringD + 16
        height: root.ringD + 16
        visible: root.ready

        // glow ring
        Rectangle {
            anchors.centerIn: parent
            width: root.ringD + 10
            height: width
            radius: width / 2
            color: "transparent"
            border.color: root.th.withAlpha(root.col, 0.22)
            border.width: 7
        }
        // main ring
        Rectangle {
            anchors.centerIn: parent
            width: root.ringD
            height: width
            radius: width / 2
            color: root.th.withAlpha(root.col, 0.06)
            border.color: root.col
            border.width: 2
        }
        // pulse ripples (style "pulse", or always subtle for ring? ring has 2 pulses per spec)
        Repeater {
            model: root.app && root.app.reducedMotion ? 0 : 2
            delegate: Rectangle {
                required property int index
                anchors.centerIn: parent
                width: root.ringD
                height: width
                radius: width / 2
                color: "transparent"
                border.color: root.col
                border.width: 2
                opacity: 0
                SequentialAnimation on scale {
                    running: true
                    loops: Animation.Infinite
                    PauseAnimation { duration: index * 550 }
                    NumberAnimation { from: 1.0; to: 1.55; duration: 1100; easing.type: Easing.OutCubic }
                }
                SequentialAnimation on opacity {
                    running: true
                    loops: Animation.Infinite
                    PauseAnimation { duration: index * 550 }
                    NumberAnimation { from: 0.55; to: 0.0; duration: 1100; easing.type: Easing.OutCubic }
                    PauseAnimation { duration: index === 0 ? 0 : 550 }
                }
            }
        }
        // centre dot
        Rectangle {
            anchors.centerIn: parent
            width: 6
            height: 6
            radius: 3
            color: root.col
        }
    }

    // ── label pill ─────────────────────────────────────────────────────────
    Rectangle {
        id: labelPill
        visible: root.labelText.length > 0 && root.ready
        readonly property real pillW: Math.min(labelTxt.implicitWidth + 26, root.sw * 0.7)
        width: pillW
        height: 31
        x: Math.max(12, Math.min(root.sw - width - 12, root.px - width / 2))
        y: {
            var above = root.py - root.ringD / 2 - 14 - height
            if (above >= 12) return above
            return Math.min(root.sh - 12 - height, root.py + root.ringD / 2 + 14)
        }
        radius: 10
        color: root.th.withAlpha(root.th.surface, 0.92)
        border.color: root.th.withAlpha(root.col, 0.35)
        border.width: 1
        clip: true
        Text {
            id: labelTxt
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
