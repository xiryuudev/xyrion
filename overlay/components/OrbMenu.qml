import QtQuick

// Right-click context menu for the orb (plan.md §5.7.3).
// Items come from root.menuItems; root.menuIndex tracks hover/keyboard selection.
Item {
    id: root
    property var app
    property var th

    visible: app ? app.menuOpen : false
    z: 430

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property real menuW: 226
    readonly property int itemH: 34
    readonly property real menuH: 8 + (app ? app.menuItems.length : 0) * itemH + 9 + 8

    readonly property real mx: {
        if (!app) return 0
        return Math.max(12, Math.min(sw - menuW - 12, app.orbPx - menuW / 2))
    }
    readonly property real my: {
        if (!app) return 0
        var above = app.orbPy - app.orbSize / 2 - 10 - menuH
        if (above >= 12) return above
        var below = app.orbPy + app.orbSize / 2 + 10
        return Math.max(12, Math.min(sh - menuH - 12, below))
    }

    x: mx
    y: my
    width: menuW
    height: menuH
    opacity: 0
    scale: 0.96
    transformOrigin: Item.Center

    onXChanged: report()
    onYChanged: report()
    onWidthChanged: report()
    onHeightChanged: report()
    onVisibleChanged: {
        if (visible) {
            report()
            openAnim.restart()
        } else {
            app.setMenuRect(0, 0, 0, 0)
        }
    }
    function report() {
        if (app && visible) app.setMenuRect(x, y, width, height)
    }
    Connections {
        target: root.app
        function onMenuOpenChanged() {
            if (root.app.menuOpen) {
                root.report()
                openAnim.restart()
            }
        }
        function onOrbPxChanged() { root.report() }
        function onOrbPyChanged() { root.report() }
        function onOrbSizeChanged() { root.report() }
    }

    ParallelAnimation {
        id: openAnim
        running: false
        NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 140; easing.type: Easing.OutCubic }
        NumberAnimation { target: root; property: "scale"; from: 0.96; to: 1.0; duration: root.app && root.app.reducedMotion ? 100 : 140; easing.type: Easing.OutCubic }
    }

    Rectangle {
        anchors.fill: parent
        anchors.margins: -3
        radius: 15
        color: "transparent"
        border.color: root.th.withAlpha(root.th.dim, 0.55)
        border.width: 6
        z: -1
    }

    Rectangle {
        anchors.fill: parent
        radius: 12
        color: root.th.surfaceGlass2
        border.color: root.th.borderStrong
        border.width: 1

        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            onWheel: (wheel) => { wheel.accepted = true }
        }

        Column {
            x: 0
            y: 8
            width: parent.width
            spacing: 0

            Repeater {
                model: root.app ? root.app.menuItems : []
                delegate: Item {
                    id: item
                    required property var modelData
                    required property int index
                    width: root.menuW
                    height: root.itemH

                    readonly property bool selected: root.app.menuIndex === index
                    readonly property bool danger: modelData.id === "quit"

                    // separator before pin
                    Rectangle {
                        visible: item.index === 2
                        x: 10
                        y: 0
                        width: root.menuW - 20
                        height: 1
                        color: root.th.border
                    }

                    Rectangle {
                        x: 6
                        y: 3
                        width: parent.width - 12
                        height: parent.height - 6
                        radius: 8
                        color: item.selected ? root.th.withAlpha(root.th.accent, 0.16) : "transparent"
                        Behavior on color { ColorAnimation { duration: 90 } }
                    }
                    Row {
                        x: 16
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: 9
                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: item.modelData.icon || "\u2022"
                            color: item.danger ? root.th.error : (item.selected ? root.th.accentBright : root.th.muted)
                            font.family: root.th.sans
                            font.pixelSize: 13
                            width: 18
                            horizontalAlignment: Text.AlignHCenter
                        }
                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: item.modelData.label
                            color: item.danger ? root.th.error : (item.selected ? root.th.text : root.th.text)
                            font.family: root.th.sans
                            font.pixelSize: 13
                            font.weight: item.selected ? Font.Medium : Font.Normal
                        }
                    }
                    MouseArea {
                        anchors.fill: parent
                        hoverEnabled: true
                        cursorShape: Qt.PointingHandCursor
                        onEntered: root.app.menuIndex = item.index
                        onClicked: root.app.activateMenuItem(item.index)
                    }
                }
            }
        }
    }
}
