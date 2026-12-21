import QtQuick

// Passive HUD / progress pill (plan.md §5.3 F): bottom-centre, thin progress
// bar + label; auto-hide.
Item {
    id: root
    property var app
    property var th
    property var layerData

    visible: !!layerData
    opacity: 0

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property real val: {
        if (!layerData) return -1
        if (layerData.progress !== undefined && layerData.progress !== null) return Math.max(0, Math.min(1, Number(layerData.progress)))
        if (layerData.value !== undefined && layerData.value !== null) return Math.max(0, Math.min(1, Number(layerData.value)))
        return -1
    }
    readonly property bool hasProgress: val >= 0
    readonly property string labelText: layerData && layerData.text ? layerData.text : ""
    readonly property real lifeMs: (layerData && layerData.ttl_ms !== undefined) ? layerData.ttl_ms : 5000
    readonly property real boxW: Math.min(Math.max(280, hudTxt.implicitWidth + 36), sw * 0.7)
    readonly property real boxH: hasProgress ? 52 : 40

    x: (sw - boxW) / 2
    y: sh - 24 - 44 - boxH + 4
    width: boxW
    height: boxH

    Component.onCompleted: {
        enterAnim.restart()
        if (lifeMs > 0) lifeTimer.restart()
    }
    ParallelAnimation {
        id: enterAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 150; easing.type: Easing.OutCubic }
        NumberAnimation { target: slideTr; property: "y"; from: 8; to: 0; duration: root.app && root.app.reducedMotion ? 100 : 150; easing.type: Easing.OutCubic }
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
        radius: 14
        color: root.th.surfaceGlass2
        border.color: root.th.border
        border.width: 1
    }

    Row {
        id: topRow
        x: 16
        y: root.hasProgress ? 10 : (root.height - 20) / 2
        width: root.boxW - 32
        spacing: 8
        Rectangle {
            width: 6; height: 6; radius: 3
            color: root.th.accent
            anchors.verticalCenter: parent.verticalCenter
        }
        Text {
            id: hudTxt
            width: Math.min(implicitWidth, root.boxW - 32 - 14 - 44)
            text: root.labelText
            color: root.th.text
            font.family: root.th.sans
            font.pixelSize: 12
            elide: Text.ElideRight
            anchors.verticalCenter: parent.verticalCenter
        }
        Text {
            visible: root.hasProgress
            text: root.hasProgress ? Math.round(root.val * 100) + "%" : ""
            color: root.th.accentBright
            font.family: root.th.mono
            font.pixelSize: 12
            anchors.verticalCenter: parent.verticalCenter
        }
    }

    Rectangle {
        visible: root.hasProgress
        x: 16
        y: root.height - 18
        width: root.boxW - 32
        height: 4
        radius: 2
        color: root.th.withAlpha("#ffffff", 0.10)
        Rectangle {
            width: parent.width * Math.max(0, Math.min(1, root.val))
            height: parent.height
            radius: 2
            color: root.th.accent
            Behavior on width { NumberAnimation { duration: 240; easing.type: Easing.Linear } }
        }
    }
}
