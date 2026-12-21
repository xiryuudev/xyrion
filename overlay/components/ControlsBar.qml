import QtQuick

// Interactive chrome: close button (×), "Overlay interaktif" indicator,
// hint bar, action buttons. Sits above the card content.
Item {
    id: root
    property var app
    property var th

    anchors.fill: parent
    visible: app ? (app.sceneOpen || app.bubbleOpen || app.menuOpen) : false
    enabled: app ? (!app.bubbleOpen && !app.menuOpen) : true

    // ── close button (top-right, 36px, always available while interactive) ──
    Rectangle {
        id: closeBtn
        visible: root.app && root.app.sceneOpen && root.app.sceneInteractive
        x: root.width - 24 - width
        y: 24
        width: 36
        height: 36
        radius: 18
        color: closeMouse.containsMouse ? th.withAlpha(th.accent, 0.22) : th.surfaceGlass
        border.color: closeMouse.containsMouse ? th.accentBright : th.border
        border.width: 1
        Behavior on color { ColorAnimation { duration: 120 } }
        Text {
            anchors.centerIn: parent
            text: "\u2715"
            color: closeMouse.containsMouse ? th.accentBright : th.text
            font.family: th.sans
            font.pixelSize: 15
            font.weight: Font.DemiBold
        }
        MouseArea {
            id: closeMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.app.requestClose("close_button")
        }
        ScaleAnimator on scale {
            from: 0.9; to: 1.0; duration: 140; easing.type: Easing.OutCubic
        }
    }

    // ── "Overlay interaktif" indicator (top-left, 2 s) ──
    Rectangle {
        visible: root.app && root.app.sceneOpen && root.app.sceneInteractive && root.app.showIndicator
        x: 24
        y: 24
        width: indRow.implicitWidth + 22
        height: 30
        radius: 15
        color: th.surfaceGlass
        border.color: th.border
        border.width: 1
        opacity: visible ? 1 : 0
        Row {
            id: indRow
            anchors.centerIn: parent
            spacing: 7
            Rectangle {
                width: 6; height: 6; radius: 3
                color: th.accent
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: "Overlay interaktif"
                color: th.muted
                font.family: th.sans
                font.pixelSize: 11
                anchors.verticalCenter: parent.verticalCenter
            }
        }
    }

    // ── action buttons (above the hint bar, max 3) ──
    Row {
        id: actionRow
        visible: root.app && root.app.sceneOpen && root.app.actionList.length > 0
        anchors.horizontalCenter: parent.horizontalCenter
        y: root.height - 24 - 32 - 10 - 36
        spacing: 10
        Repeater {
            model: root.app ? root.app.actionList.slice(0, 3) : []
            delegate: Rectangle {
                id: actBtn
                required property var modelData
                required property int index
                readonly property bool primary: modelData.role === "primary" || (index === 0 && modelData.role !== "close")
                readonly property bool ghost: modelData.role === "close"
                width: actLabel.implicitWidth + 34
                height: 36
                radius: 18
                color: primary
                    ? (actMouse.containsMouse ? th.accentBright : th.accent)
                    : (actMouse.containsMouse ? th.withAlpha(th.accent, 0.22) : th.surfaceGlass)
                border.color: primary ? "transparent" : th.border
                border.width: 1
                Behavior on color { ColorAnimation { duration: 120 } }
                Text {
                    id: actLabel
                    anchors.centerIn: parent
                    text: actBtn.modelData.label || actBtn.modelData.id || "Aksi"
                    color: actBtn.primary ? "#04121a" : (actBtn.ghost ? th.muted : th.text)
                    font.family: th.sans
                    font.pixelSize: 13
                    font.weight: actBtn.primary ? Font.DemiBold : Font.Medium
                }
                MouseArea {
                    id: actMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.triggerAction(actBtn.modelData)
                }
            }
        }
    }

    // ── hint bar (bottom-centre, auto-hide 3 s, re-appears on hover) ──
    Rectangle {
        id: hintPill
        visible: root.app && root.app.sceneOpen && root.app.sceneInteractive && root.app.showHint
        anchors.horizontalCenter: parent.horizontalCenter
        y: root.height - 24 - 32
        width: hintText.implicitWidth + 28
        height: 32
        radius: 16
        color: th.withAlpha(th.surface, 0.94)
        border.color: th.border
        border.width: 1
        opacity: visible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 160 } }
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.LeftButton
            onClicked: {}
        }
        Text {
            id: hintText
            anchors.centerIn: parent
            text: root.app ? root.app.hintText : ""
            color: th.muted
            font.family: th.sans
            font.pixelSize: 12
        }
    }

    // Hover zone at the bottom: bring the hint back after it auto-hides.
    MouseArea {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        height: 78
        z: -1
        acceptedButtons: Qt.NoButton
        hoverEnabled: true
        enabled: root.app && root.app.sceneOpen && root.app.sceneInteractive
        onPositionChanged: root.app.touchHint()
    }
}
