import QtQuick

// Mini input bubble anchored to the orb (plan.md §5.7.2).
// TextEdit 1-4 lines auto-grow, Mic/Stop, Kirim, Buka dashboard.
// Keyboard focus is only taken while the bubble is open (root.needKeyboard).
Item {
    id: root
    property var app
    property var th

    visible: app ? app.bubbleOpen : false
    z: 420

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property real bubbleW: Math.min(380, sw - 24)
    readonly property real lineH: 20
    readonly property real maxEditH: lineH * 4
    readonly property real editH: Math.min(Math.max(input.contentHeight, 22), maxEditH)
    readonly property real bubbleH: 12 + editH + 10 + 36 + 12
    readonly property bool listening: app ? app.orbState === "listening" : false
    // v0.18: Stop/Cancel is available whenever the assistant is busy — users
    // often misspeak and need to cut the turn short (bubble + orb menu).
    readonly property bool busy: app ? (app.orbState !== "idle" && app.orbState !== "offline" && app.orbState !== "error") : false

    // Placement: above the orb, flip below when there is no room; clamp on screen.
    readonly property real bx: {
        if (!app) return 0
        var x = app.orbPx - bubbleW / 2
        return Math.max(12, Math.min(sw - bubbleW - 12, x))
    }
    readonly property real by: {
        if (!app) return 0
        var above = app.orbPy - app.orbSize / 2 - 14 - bubbleH
        if (above >= 12) return above
        var below = app.orbPy + app.orbSize / 2 + 14
        return Math.max(12, Math.min(sh - bubbleH - 12, below))
    }

    x: bx
    y: by
    width: bubbleW
    height: bubbleH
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
            focusTimer.restart()
            focusRetry.restart()
        } else {
            app.setBubbleRect(0, 0, 0, 0)
        }
    }
    function report() {
        if (app && visible) app.setBubbleRect(x, y, width, height)
    }

    Connections {
        target: root.app
        function onBubbleOpenChanged() {
            if (root.app.bubbleOpen) {
                // fresh input each time the bubble opens
                input.text = ""
                root.report()
                openAnim.restart()
                focusTimer.restart()
                focusRetry.restart()
            }
        }
        function onOrbPxChanged() { root.report() }
        function onOrbPyChanged() { root.report() }
        function onOrbSizeChanged() { root.report() }
    }

    SequentialAnimation {
        id: openAnim
        running: false
        ParallelAnimation {
            NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.app && root.app.reducedMotion ? 100 : 160; easing.type: Easing.OutCubic }
            NumberAnimation { target: root; property: "scale"; from: 0.96; to: 1.0; duration: root.app && root.app.reducedMotion ? 100 : 160; easing.type: Easing.OutCubic }
        }
        ScriptAction { script: root.report() }
    }

    Timer {
        id: focusTimer
        interval: 60
        repeat: false
        onTriggered: {
            if (root.app && root.app.bubbleOpen) input.forceActiveFocus()
        }
    }
    // The layer-shell window may become active a bit after the bubble opens;
    // retry focus once more so the TextEdit reliably owns the keyboard.
    Timer {
        id: focusRetry
        interval: 200
        repeat: false
        onTriggered: {
            if (root.app && root.app.bubbleOpen && !input.activeFocus) input.forceActiveFocus()
        }
    }

    // soft outer shadow / glow
    Rectangle {
        anchors.fill: parent
        anchors.margins: -3
        radius: 17
        color: "transparent"
        border.color: root.th.withAlpha(root.th.dim, 0.55)
        border.width: 6
        z: -1
    }

    Rectangle {
        anchors.fill: parent
        radius: 14
        color: root.th.surfaceGlass2
        border.color: root.th.borderStrong
        border.width: 1

        // swallow clicks on the bubble body (focus the input instead)
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            onWheel: (wheel) => { wheel.accepted = true }
            onClicked: (mouse) => {
                if (mouse.button === Qt.LeftButton) input.forceActiveFocus()
            }
        }

        // Optional inline status line while listening.
        Rectangle {
            visible: root.listening
            x: 14
            y: 10
            width: listenRow.implicitWidth + 16
            height: 24
            radius: 12
            color: root.th.withAlpha(root.th.accent, 0.14)
            border.color: root.th.withAlpha(root.th.accent, 0.35)
            border.width: 1
            Row {
                id: listenRow
                anchors.centerIn: parent
                spacing: 6
                Rectangle {
                    width: 6; height: 6; radius: 3
                    color: root.th.accent
                    anchors.verticalCenter: parent.verticalCenter
                    SequentialAnimation on opacity {
                        running: root.listening && root.app && !root.app.reducedMotion
                        loops: Animation.Infinite
                        NumberAnimation { from: 1.0; to: 0.25; duration: 500; easing.type: Easing.InOutSine }
                        NumberAnimation { from: 0.25; to: 1.0; duration: 500; easing.type: Easing.InOutSine }
                    }
                }
                Text {
                    text: "Mendengarkan\u2026"
                    color: root.th.accentBright
                    font.family: root.th.sans
                    font.pixelSize: 12
                    anchors.verticalCenter: parent.verticalCenter
                }
            }
        }

        // 1-4 line auto-grow input
        Item {
            id: inputWrap
            x: 12
            y: root.listening ? 12 + 24 + 4 : 12
            width: parent.width - 24
            height: Math.max(22, root.editH)

            Text {
                visible: input.text.length === 0
                x: 4
                y: 2
                text: "Tanya Xyrion\u2026"
                color: root.th.withAlpha(root.th.muted, 0.8)
                font.family: root.th.sans
                font.pixelSize: 14
            }

            TextEdit {
                id: input
                x: 4
                y: 0
                width: parent.width - 8
                height: parent.height
                color: root.th.text
                selectionColor: root.th.withAlpha(root.th.accent, 0.35)
                selectedTextColor: root.th.text
                font.family: root.th.sans
                font.pixelSize: 14
                wrapMode: TextEdit.Wrap
                selectByMouse: true
                clip: true
                activeFocusOnPress: true
                focus: root.app ? root.app.bubbleOpen : false
                onTextChanged: root.report()
                Keys.onPressed: (event) => {
                    if (event.key === Qt.Key_Escape) {
                        event.accepted = true
                        root.app.closeBubble("escape")
                    } else if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
                        if (event.modifiers & Qt.ShiftModifier) {
                            event.accepted = false // Shift+Enter => newline
                        } else {
                            event.accepted = true
                            root.app.sendBubble(input.text)
                        }
                    }
                }
            }
        }

        // button row (36px targets)
        Row {
            id: btnRow
            x: 12
            y: parent.height - 12 - 36
            width: parent.width - 24
            height: 36
            spacing: 8

            // Mic / Stop toggle
            Rectangle {
                id: micBtn
                width: 68
                height: 36
                radius: 10
                color: root.listening
                    ? root.th.withAlpha(root.th.error, 0.18)
                    : (micMouse.containsMouse ? root.th.withAlpha(root.th.accent, 0.18) : root.th.withAlpha(root.th.text, 0.06))
                border.color: root.listening ? root.th.withAlpha(root.th.error, 0.6) : root.th.border
                border.width: 1
                Behavior on color { ColorAnimation { duration: 120 } }
                Row {
                    anchors.centerIn: parent
                    spacing: 5
                    Text {
                        anchors.verticalCenter: parent.verticalCenter
                        text: root.listening ? "\u25A0" : "\u25CF"
                        color: root.listening ? root.th.error : root.th.accent
                        font.pixelSize: root.listening ? 10 : 9
                    }
                    Text {
                        anchors.verticalCenter: parent.verticalCenter
                        text: root.listening ? "Stop" : "Mic"
                        color: root.listening ? root.th.error : root.th.text
                        font.family: root.th.sans
                        font.pixelSize: 12
                        font.weight: Font.Medium
                    }
                }
                MouseArea {
                    id: micMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.toggleMic()
                }
            }

            // Stop / Batalkan (v0.18): visible whenever listening/thinking/executing/speaking.
            Rectangle {
                id: stopBtn
                visible: root.busy
                width: 36
                height: 36
                radius: 10
                color: cancelMouse.containsMouse ? root.th.withAlpha(root.th.error, 0.28) : root.th.withAlpha(root.th.error, 0.14)
                border.color: root.th.withAlpha(root.th.error, 0.55)
                border.width: 1
                Behavior on color { ColorAnimation { duration: 120 } }
                Text {
                    anchors.centerIn: parent
                    text: "\u25A0"
                    color: root.th.error
                    font.pixelSize: 11
                }
                MouseArea {
                    id: cancelMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.stopTurn()
                }
            }

            // Kirim (primary; disabled when empty)
            Rectangle {
                id: sendBtn
                readonly property bool canSend: input.text.trim().length > 0
                width: 68
                height: 36
                radius: 10
                color: !canSend ? root.th.withAlpha(root.th.accent, 0.28)
                                : (sendMouse.containsMouse ? root.th.accentBright : root.th.accent)
                Behavior on color { ColorAnimation { duration: 120 } }
                Text {
                    anchors.centerIn: parent
                    text: "Kirim"
                    color: sendBtn.canSend ? "#04121a" : root.th.withAlpha("#04121a", 0.6)
                    font.family: root.th.sans
                    font.pixelSize: 12
                    font.weight: Font.DemiBold
                }
                MouseArea {
                    id: sendMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    enabled: sendBtn.canSend
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.sendBubble(input.text)
                }
            }

            Item { width: Math.max(0, btnRow.width - 68 - 68 - (stopBtn.visible ? stopBtn.width + 8 : 0) - 8 * 3 - dashBtn.width); height: 1 }

            // Buka dashboard
            Rectangle {
                id: dashBtn
                width: dashLabel.implicitWidth + 24
                height: 36
                radius: 10
                color: dashMouse.containsMouse ? root.th.withAlpha(root.th.accent, 0.16) : "transparent"
                border.color: root.th.withAlpha(root.th.text, 0.10)
                border.width: 1
                Behavior on color { ColorAnimation { duration: 120 } }
                Text {
                    id: dashLabel
                    anchors.centerIn: parent
                    text: "Buka dashboard"
                    color: dashMouse.containsMouse ? root.th.accentBright : root.th.muted
                    font.family: root.th.sans
                    font.pixelSize: 12
                }
                MouseArea {
                    id: dashMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.openDashboard()
                }
            }
        }
    }
}
