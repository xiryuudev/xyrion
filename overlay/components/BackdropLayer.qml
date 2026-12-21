import QtQuick

// Dim layer + soft vignette behind interactive cards; for pointer
// style="spotlight" it renders the dim with a transparent hole around the
// pointer (below ink/highlight/text so annotations stay readable).
// Also owns the "click outside" handler while a scene or popup is open.
Item {
    id: root
    property var app
    property var th
    property real dim: app ? app.dimValue : 0
    readonly property var spot: app ? app.spotlight : null

    anchors.fill: parent
    visible: app ? (app.sceneOpen || app.bubbleOpen || app.menuOpen) : false
    opacity: app && app.sceneOpen ? 1 : 0
    Behavior on opacity {
        NumberAnimation { duration: app && app.reducedMotion ? 100 : 180; easing.type: Easing.OutCubic }
    }

    // flat backdrop dim (used when there is no spotlight pointer)
    Rectangle {
        anchors.fill: parent
        visible: !root.spot
        color: th ? th.dim : "#02060c"
        opacity: root.dim
    }

    // spotlight: transparent ellipse-ish hole around the pointer, dim outside
    Canvas {
        id: spotCanvas
        anchors.fill: parent
        visible: root.spot !== null
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var s = root.spot
            if (!s) return
            var hole = s.radius || 150
            var g = ctx.createRadialGradient(s.x, s.y, hole * 0.55, s.x, s.y, hole * 1.9)
            g.addColorStop(0.0, "rgba(2,6,12,0)")
            g.addColorStop(0.42, "rgba(2,6,12,0.42)")
            g.addColorStop(0.72, "rgba(2,6,12,0.60)")
            g.addColorStop(1.0, "rgba(2,6,12,0.68)")
            ctx.fillStyle = g
            ctx.fillRect(0, 0, w, h)
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
        Connections {
            target: root
            function onSpotChanged() { spotCanvas.requestPaint() }
        }
    }

    // Vignette: transparent centre, darker edges (only for non-spotlight dim).
    Canvas {
        id: vignette
        anchors.fill: parent
        opacity: (root.dim > 0 && !root.spot) ? 0.9 : 0
        onPaint: {
            var ctx = getContext("2d")
            var w = width, h = height
            if (w <= 0 || h <= 0) return
            ctx.clearRect(0, 0, w, h)
            var g = ctx.createRadialGradient(w / 2, h / 2, Math.min(w, h) * 0.24,
                                              w / 2, h / 2, Math.max(w, h) * 0.74)
            g.addColorStop(0.0, "rgba(0,0,0,0)")
            g.addColorStop(0.55, "rgba(0,0,0,0.10)")
            g.addColorStop(1.0, "rgba(0,0,0,0.52)")
            ctx.fillStyle = g
            ctx.fillRect(0, 0, w, h)
        }
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
    }

    MouseArea {
        anchors.fill: parent
        enabled: root.app ? (root.app.bubbleOpen || root.app.menuOpen
                              || (root.app.sceneOpen && root.app.sceneInteractive)) : false
        acceptedButtons: Qt.LeftButton
        onClicked: root.app.handleOutsideClick()
    }
}
