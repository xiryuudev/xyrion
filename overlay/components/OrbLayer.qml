import QtQuick

// Persistent orb layer above every scene layer:
//   tether/trail/ripple canvas · status label · orb visual + hit area ·
//   hover tooltip · bubble · context menu.
Item {
    id: root
    property var app
    property var th

    anchors.fill: parent
    z: 100

    // ── tether / trail / ripple ────────────────────────────────────────────
    OrbTether {
        id: tether
        anchors.fill: parent
        z: 0
        app: root.app
        th: root.th
        tetherActive: root.app ? root.app.tetherActive : false
        fromX: root.app ? root.app.tetherFromX : 0
        fromY: root.app ? root.app.tetherFromY : 0
        toX: root.app ? root.app.tetherToX : 0
        toY: root.app ? root.app.tetherToY : 0
        progress: root.app ? root.app.tetherProgress : 1
        pulseT: root.app ? root.app.tetherPulseT : 0
        trail: root.app ? root.app.trail : []
        rippleT: root.app ? root.app.rippleT : -1
        rippleX: root.app ? root.app.rippleX : 0
        rippleY: root.app ? root.app.rippleY : 0
        accent: root.app ? root.app.orbAccent : "#22d3ee"
    }

    // ── status label pill near the orb ─────────────────────────────────────
    Rectangle {
        id: statusPill
        visible: root.app && root.app.orbVisible && root.app.labelVisible
                 && root.app.orbLabelText.length > 0 && !root.app.bubbleOpen && !root.app.menuOpen
                 && !root.app.pullActive
        readonly property real pillW: Math.min(lblRow.implicitWidth + 26, root.app ? root.app.sw * 0.62 : 300)
        width: pillW
        height: 30
        x: root.app ? Math.max(12, Math.min(root.app.sw - width - 12, root.app.orbPx - width / 2)) : 0
        y: {
            if (!root.app) return 0
            var above = root.app.orbPy - root.app.orbSize / 2 - 12 - height
            if (above >= 12) return above
            return Math.min(root.app.sh - 12 - height, root.app.orbPy + root.app.orbSize / 2 + 12)
        }
        radius: 15
        color: root.th.withAlpha(root.th.surface, 0.92)
        border.color: root.th.border
        border.width: 1
        opacity: visible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.app && root.app.reducedMotion ? 100 : 160 } }
        Row {
            id: lblRow
            anchors.centerIn: parent
            spacing: 7
            Rectangle {
                width: 6; height: 6; radius: 3
                color: root.app ? root.app.orbStateColor : root.th.accent
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: root.app ? root.app.orbLabelText : ""
                color: root.th.text
                font.family: root.th.sans
                font.pixelSize: 12
                font.weight: Font.Medium
                elide: Text.ElideRight
                width: Math.min(implicitWidth, root.app ? root.app.sw * 0.62 - 40 : 260)
                anchors.verticalCenter: parent.verticalCenter
            }
        }
    }

    // ── hover tooltip ──────────────────────────────────────────────────────
    Rectangle {
        id: tooltip
        visible: root.app && root.app.tooltipVisible && root.app.orbVisible && !root.app.bubbleOpen && !root.app.menuOpen
        width: tipCol.implicitWidth + 26
        height: tipCol.implicitHeight + 16
        x: root.app ? Math.max(12, Math.min(root.app.sw - width - 12, root.app.orbPx - width / 2)) : 0
        y: {
            if (!root.app) return 0
            var above = root.app.orbPy - root.app.orbSize / 2 - 12 - height
            if (above >= 12) return above
            return Math.min(root.app.sh - 12 - height, root.app.orbPy + root.app.orbSize / 2 + 12)
        }
        radius: 10
        color: root.th.surfaceGlass2
        border.color: root.th.borderStrong
        border.width: 1
        opacity: visible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.app && root.app.reducedMotion ? 100 : 140 } }
        z: 440
        Column {
            id: tipCol
            x: 13
            y: 8
            spacing: 3
            Text {
                text: root.app && root.app.orbLabelText.length > 0 ? root.app.orbLabelText : "Xyrion"
                color: root.th.text
                font.family: root.th.sans
                font.pixelSize: 12
                font.weight: Font.DemiBold
            }
            Text {
                text: "Klik: tanya/bicara \u00B7 Kanan: menu \u00B7 Drag: pindah"
                color: root.th.muted
                font.family: root.th.sans
                font.pixelSize: 10
            }
        }
    }

    // ── orb hit area (orb + 8px) ───────────────────────────────────────────
    Item {
        id: orbHit
        visible: root.app && root.app.orbVisible && !root.app.suspended
        width: (root.app ? root.app.orbSize : 64) + 16
        height: width
        x: (root.app ? root.app.orbPx : 0) - width / 2
        y: (root.app ? root.app.orbPy : 0) - height / 2

        OrbVisual {
            id: visual
            x: 8
            y: 8 + (root.app ? root.app.orbBob : 0)
            width: root.app ? root.app.orbSize : 64
            height: width
            app: root.app
            th: root.th
            orbSize: root.app ? root.app.orbSize : 64
            uTime: root.app ? root.app.orbTime : 0
            uState: root.app ? root.app.orbShaderState : 1
            uLevel: root.app ? root.app.orbLevel : 0
            opacity: root.app ? root.app.orbOpacity : 1
            scale: root.app ? root.app.orbScale : 1
            transformOrigin: Item.Center
        }

        MouseArea {
            id: ma
            anchors.fill: parent
            acceptedButtons: Qt.LeftButton | Qt.RightButton
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor

            property real pressRX: 0
            property real pressRY: 0
            property real grabDX: 0
            property real grabDY: 0
            property bool dragging: false
            property bool wasDrag: false

            onPressed: (mouse) => {
                if (mouse.button === Qt.RightButton) return
                var p = ma.mapToItem(root, mouse.x, mouse.y)
                pressRX = p.x
                pressRY = p.y
                grabDX = root.app.orbPx - p.x
                grabDY = root.app.orbPy - p.y
                dragging = false
                wasDrag = false
                root.app.tooltipVisible = false
            }
            onPositionChanged: (mouse) => {
                if (!pressed) return
                var p = ma.mapToItem(root, mouse.x, mouse.y)
                var dx = p.x - pressRX, dy = p.y - pressRY
                if (!dragging && Math.sqrt(dx * dx + dy * dy) > 6) {
                    dragging = true
                    wasDrag = true
                    root.app.beginOrbDrag()
                }
                if (dragging) root.app.dragOrbTo(p.x + grabDX, p.y + grabDY)
            }
            onReleased: (mouse) => {
                if (dragging) {
                    dragging = false
                    root.app.endOrbDrag()
                }
            }
            onCanceled: {
                if (dragging) {
                    dragging = false
                    root.app.endOrbDrag()
                }
            }
            onClicked: (mouse) => {
                if (mouse.button === Qt.RightButton) {
                    root.app.rightClickOrb()
                    return
                }
                if (wasDrag) {
                    wasDrag = false
                    return
                }
                root.app.clickOrb()
            }
            onDoubleClicked: (mouse) => {
                if (mouse.button !== Qt.LeftButton) return
                wasDrag = false
                root.app.doubleClickOrb()
            }
            onEntered: {
                if (root.app.bubbleOpen || root.app.menuOpen) return
                hoverTimer.restart()
            }
            onExited: {
                hoverTimer.stop()
                root.app.tooltipVisible = false
            }
        }
    }

    Timer {
        id: hoverTimer
        interval: 400
        repeat: false
        onTriggered: {
            if (root.app && root.app.orbVisible && !root.app.bubbleOpen && !root.app.menuOpen && !root.app.pullActive) {
                root.app.tooltipVisible = true
            }
        }
    }

    // ── bubble + context menu (z above the orb) ────────────────────────────
    OrbBubble {
        app: root.app
        th: root.th
        z: 420
    }
    OrbMenu {
        app: root.app
        th: root.th
        z: 430
    }

    // v0.13 animated transcript / assistant-speech bubble beside the orb.
    // z 410: above all scene layers and orb visuals, below bubble (420) / menu (430)
    // so the user's input controls always win.
    OrbCaption {
        app: root.app
        th: root.th
        z: 410
        caption: root.app ? root.app.orbCaption : ({visible: false, role: "", text: "", seq: 0})
        panelEnabled: root.app ? (root.app.orbVisible && !root.app.bubbleOpen && !root.app.menuOpen && !root.app.pullActive) : false
        onPanelClicked: if (root.app) root.app.openDashboard()
        onCloseClicked: if (root.app) root.app.closeCaption()
    }
}
