import QtQuick

// Passive text / toast layerData (plan.md §5.3 F + toast).
// styles: banner (top-centre), pill (short text), card (max 420px summary),
// toast (bottom-right pill). position: top|center|bottom|at [x,y] or layerData.x/y.
Item {
    id: root
    property var app
    property var th
    property var layerData

    visible: !!layerData
    opacity: 0

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property bool isToast: layerData && layerData.type === "toast"
    readonly property string style: layerData && layerData.style ? layerData.style : (isToast ? "toast" : "banner")
    readonly property string titleText: layerData && layerData.title ? layerData.title : ""
    readonly property string bodyText: layerData && layerData.text ? layerData.text : ""
    readonly property var pos: {
        if (!layerData) return null
        if (layerData.position !== undefined && layerData.position !== null) {
            if (root.isList(layerData.position)) return layerData.position
            if (typeof layerData.position === "object") return [layerData.position.x || 0, layerData.position.y || 0]
            if (layerData.position === "at" && layerData.x !== undefined) return [layerData.x, layerData.y || 0]
            return layerData.position
        }
        if (layerData.x !== undefined && layerData.y !== undefined) return [layerData.x, layerData.y]
        return null
    }
    readonly property real lifeMs: (layerData && layerData.ttl_ms !== undefined) ? layerData.ttl_ms : (isToast ? 4000 : (style === "card" ? 8000 : 5000))

    readonly property real padH: style === "card" ? 18 : 16
    readonly property real padV: style === "card" ? 14 : 10
    readonly property real dotExtra: (style === "toast" || style === "banner") ? 8 : 0
    readonly property real maxW: style === "card" ? Math.min(420, sw - 48) : (style === "toast" ? Math.min(360, sw - 48) : sw * 0.7)
    readonly property real naturalW: Math.max(tmTitle.advanceWidth, tmBody.advanceWidth)
    readonly property real boxW: Math.max(style === "card" ? 280 : 0, Math.min(maxW, naturalW + padH * 2 + dotExtra))
    readonly property real boxH: col.implicitHeight + padV * 2

    x: {
        if (style === "card") {
            if (pos === "right") return sw - 24 - boxW
            return 24
        }
        if (style === "toast") return sw - 24 - boxW
        if (root.isList(pos)) return Math.max(12, Math.min(sw - 12 - boxW, pos[0]))
        if (style === "banner") return Math.max(12, Math.min(sw - 12 - boxW, (sw - boxW) / 2))
        return Math.max(12, Math.min(sw - 12 - boxW, (sw - boxW) / 2))
    }
    y: {
        if (style === "card") {
            if (root.isList(pos)) return Math.max(12, Math.min(sh - 12 - boxH, pos[1]))
            return 24
        }
        if (style === "toast") return sh - 24 - 44 - boxH + 8
        if (root.isList(pos)) return Math.max(12, Math.min(sh - 12 - boxH, pos[1]))
        if (pos === "bottom") return sh - 24 - 44 - boxH - 8
        if (pos === "center") return (sh - boxH) / 2
        if (pos === "top" || style === "banner") return 24
        return (sh - boxH) / 2
    }
    width: boxW
    height: boxH

    // intrinsic text measurement (avoids binding loops with wrapped Text)
    TextMetrics {
        id: tmTitle
        font.family: root.th.sans
        font.pixelSize: root.style === "card" ? 14.5 : 14
        font.weight: Font.DemiBold
        text: root.titleText
    }
    TextMetrics {
        id: tmBody
        font.family: root.th.sans
        font.pixelSize: root.style === "card" ? 12.5 : 13.5
        text: root.bodyText
    }

    function isList(v) { return v !== null && v !== undefined && typeof v === "object" && typeof v.length === "number" }

    Component.onCompleted: {
        enterAnim.restart()
        if (lifeMs > 0) lifeTimer.restart()
    }
    ParallelAnimation {
        id: enterAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 150; easing.type: Easing.OutCubic }
        NumberAnimation { target: slideTr; property: "y"; from: root.style === "banner" ? -8 : 8; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 150; easing.type: Easing.OutCubic }
    }
    Timer {
        id: lifeTimer
        interval: Math.max(200, root.lifeMs - (root.app && root.app.reducedMotion ? 100 : 240))
        repeat: false
        onTriggered: exitAnim.restart()
    }
    SequentialAnimation {
        id: exitAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 240; easing.type: Easing.InOutQuad }
        ScriptAction { script: { if (root.app && root.layerData) root.app.layerDone(root.layerData._key) } }
    }

    transform: Translate { id: slideTr; y: 0 }

    Rectangle {
        anchors.fill: parent
        radius: root.style === "card" ? 14 : (root.style === "toast" ? 12 : 14)
        color: root.th.surfaceGlass
        border.color: root.style === "toast" ? root.th.withAlpha(root.th.accent, 0.35) : root.th.border
        border.width: 1
    }
    Rectangle {
        visible: root.style === "toast" || root.style === "banner"
        x: root.padH - 4
        y: parent.height / 2 - 3
        width: 6; height: 6; radius: 3
        color: root.style === "toast" ? root.th.accent : root.th.accentBright
    }

    Column {
        id: col
        x: root.padH + root.dotExtra
        y: root.padV
        width: root.boxW - root.padH * 2 - root.dotExtra
        spacing: 4

        Text {
            visible: root.titleText.length > 0
            width: col.width
            text: root.titleText
            color: root.th.text
            font.family: root.th.sans
            font.pixelSize: root.style === "card" ? 14.5 : 14
            font.weight: Font.DemiBold
            wrapMode: Text.Wrap
            maximumLineCount: 2
            elide: Text.ElideRight
        }
        Text {
            visible: root.bodyText.length > 0
            width: col.width
            text: root.bodyText
            color: root.titleText.length > 0 && root.style === "card" ? root.th.muted : root.th.text
            font.family: root.th.sans
            font.pixelSize: root.style === "card" ? 12.5 : 13.5
            wrapMode: Text.Wrap
            lineHeight: 1.18
            maximumLineCount: root.style === "card" ? 5 : 3
            elide: Text.ElideRight
        }
    }
}
