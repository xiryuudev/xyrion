import QtQuick

// OrbCaption — animated transcript / assistant-speech bubble beside the orb (v0.13).
//
// Contract (wired by overlay/shell.qml and driven by backend `orb caption`):
//   caption = { visible: bool, role: "interim" | "user" | "assistant", text: string, seq: int }
//     · role "interim"   → user's live partial transcript (gray, pulsing live dot)
//     · role "user"      → user's final transcript (briefly before/while AI answers)
//     · role "assistant" → full speech text of the AI while TTS speaks
//   The shell replaces the `caption` object on every update (seq bumps); this
//   component animates in/out, smooths height, fades content on role change and
//   auto-follows the newest text. Backend owns auto-hide timing (4 s after TTS).
//
// Signals: panelClicked() → shell opens chat/dashboard; closeClicked() → shell hides.
// No keyboard focus; clicks inside are consumed so the underlying overlay scene
// does not close. The panel sits above fullscreen document scenes by design.
Item {
    id: root

    property var app
    property var th
    property var caption: ({ visible: false, role: "", text: "", seq: 0 })
    property bool panelEnabled: true

    signal panelClicked()
    signal closeClicked()

    // ── caption readers (safe for null/undefined; re-evaluate when caption is replaced) ──
    readonly property var cap: (caption && typeof caption === "object") ? caption : ({})
    readonly property string capText: {
        if (!cap || cap.text === undefined || cap.text === null) return ""
        return String(cap.text)
    }
    readonly property string capRole: {
        if (!cap || cap.role === undefined || cap.role === null) return ""
        return String(cap.role)
    }
    readonly property int capSeq: {
        if (!cap || cap.seq === undefined || cap.seq === null) return 0
        var n = Number(cap.seq)
        return isNaN(n) ? 0 : n
    }
    readonly property bool wantVisible: panelEnabled && !!(cap && cap.visible) && capText.length > 0

    readonly property bool isInterim: capRole === "interim"
    readonly property bool isAssistant: capRole === "assistant"
    readonly property string roleLabel: isAssistant ? "Xyrion" : "Kamu"

    // ── theme / motion helpers ─────────────────────────────────────────────
    readonly property color cText: th ? th.text : "#e2eefa"
    readonly property color cMuted: th ? th.muted : "#8b9bab"
    readonly property color cAccent: th ? th.accent : "#22d3ee"
    readonly property color cAccentBright: th ? th.accentBright : "#67e8f9"
    readonly property color cSurface: th ? th.surfaceGlass2 : "#0b1622f5"
    readonly property color cBorder: th ? th.borderStrong : "#ffffff29"
    readonly property string cSans: th ? th.sans : "Sans Serif"
    readonly property bool rm: !!(app && app.reducedMotion)
    readonly property int inMs: rm ? 90 : 240
    readonly property int outMs: rm ? 90 : 170
    readonly property int growMs: rm ? 0 : 180
    readonly property int scrollMs: rm ? 0 : 200

    readonly property color bodyColor: {
        if (isAssistant) return cAccentBright
        if (isInterim) return cMuted
        return cText
    }
    readonly property color labelColor: isAssistant ? cAccentBright : cMuted
    readonly property color glowColor: isAssistant ? cAccent : cMuted
    readonly property color borderColor: isAssistant
        ? (th ? th.withAlpha(cAccent, 0.42) : "#22d3ee6b")
        : cBorder

    // ── geometry ───────────────────────────────────────────────────────────
    readonly property real sw: (app && app.sw > 0) ? app.sw : 1536
    readonly property real sh: (app && app.sh > 0) ? app.sh : 864
    readonly property real panelW: Math.max(120, Math.min(360, sw - 24))
    readonly property real padX: 14
    readonly property real padTop: 12
    readonly property real padBottom: 12
    readonly property real headerH: 22
    readonly property real gapBody: 8
    readonly property real lineH: 19
    readonly property int maxLines: 6
    readonly property real maxBodyH: lineH * maxLines
    readonly property real bodyW: panelW - padX * 2
    readonly property real sideGap: 12
    readonly property real edgeMargin: 12

    // Body height follows the wrapped text; Behavior makes growth/shrink smooth.
    property real bodyH: Math.min(maxBodyH, Math.max(lineH, bodyText.contentHeight))
    Behavior on bodyH {
        NumberAnimation { duration: root.growMs; easing.type: Easing.OutCubic }
    }
    readonly property real panelH: padTop + headerH + gapBody + bodyH + padBottom

    // Placement: beside the orb (right if room, else left); if neither side
    // fits, below/above the orb; always clamped inside the logical screen.
    readonly property bool sideFits: {
        if (!app) return false
        var right = app.orbPx + app.orbSize / 2 + sideGap
        var left = app.orbPx - app.orbSize / 2 - sideGap - panelW
        return (right + panelW <= sw - edgeMargin) || (left >= edgeMargin)
    }
    readonly property real targetX: {
        if (!app) return edgeMargin
        var right = app.orbPx + app.orbSize / 2 + sideGap
        if (right + panelW <= sw - edgeMargin) return right
        var left = app.orbPx - app.orbSize / 2 - sideGap - panelW
        if (left >= edgeMargin) return left
        return Math.max(edgeMargin, Math.min(sw - panelW - edgeMargin, app.orbPx - panelW / 2))
    }
    readonly property real targetY: {
        if (!app) return edgeMargin
        if (sideFits) {
            return Math.max(edgeMargin, Math.min(sh - panelH - edgeMargin, app.orbPy - panelH / 2))
        }
        var below = app.orbPy + app.orbSize / 2 + sideGap
        if (below + panelH <= sh - edgeMargin) return below
        var above = app.orbPy - app.orbSize / 2 - sideGap - panelH
        return Math.max(edgeMargin, Math.min(sh - panelH - edgeMargin, above))
    }

    x: targetX
    y: targetY
    width: panelW
    height: panelH
    z: 410
    visible: shown
    transformOrigin: Item.Center
    transform: Translate { id: slide; y: 0 }

    // ── show / hide lifecycle ──────────────────────────────────────────────
    property bool shown: false
    property real scrollY: 0
    property bool follow: true

    readonly property real maxScrollY: Math.max(0, bodyText.contentHeight - bodyH)
    function clampScroll(v) {
        return Math.max(0, Math.min(maxScrollY, v))
    }

    onWantVisibleChanged: {
        if (wantVisible) {
            if (exitAnim.running) exitAnim.stop()
            if (!shown) shown = true
            runEnter()
            follow = true
            scrollToEnd(true)
        } else if (shown && !exitAnim.running) {
            runExit()
        }
    }

    function runEnter() {
        root.opacity = 0
        root.scale = 0.94
        slide.y = 10
        enterAnim.restart()
    }
    function runExit() {
        autoScrollAnim.stop()
        exitAnim.restart()
    }

    ParallelAnimation {
        id: enterAnim
        NumberAnimation { target: root; property: "opacity"; from: 0; to: 1; duration: root.inMs; easing.type: Easing.OutCubic }
        NumberAnimation { target: root; property: "scale"; from: 0.94; to: 1.0; duration: root.inMs; easing.type: Easing.OutCubic }
        NumberAnimation { target: slide; property: "y"; from: 10; to: 0; duration: root.inMs; easing.type: Easing.OutCubic }
    }
    SequentialAnimation {
        id: exitAnim
        ParallelAnimation {
            NumberAnimation { target: root; property: "opacity"; to: 0; duration: root.outMs; easing.type: Easing.InQuad }
            NumberAnimation { target: root; property: "scale"; to: 0.96; duration: root.outMs; easing.type: Easing.InQuad }
            NumberAnimation { target: slide; property: "y"; to: 8; duration: root.outMs; easing.type: Easing.InQuad }
        }
        ScriptAction { script: { if (!root.wantVisible) root.shown = false } }
    }

    // New caption content while visible: follow newest text, smooth scroll.
    onCapSeqChanged: if (shown && wantVisible) { follow = true; scrollToEnd(true) }
    onCapTextChanged: if (shown && wantVisible) { follow = true; scrollToEnd(true) }

    NumberAnimation {
        id: autoScrollAnim
        target: root
        property: "scrollY"
        duration: root.scrollMs
        easing.type: Easing.OutCubic
    }
    property bool animateNow: true
    Timer {
        id: scrollTimer
        interval: 40
        repeat: false
        onTriggered: root.doScrollToEnd()
    }
    function scrollToEnd(animate) {
        if (!shown || !wantVisible) return
        animateNow = animate
        scrollTimer.restart()
    }
    function doScrollToEnd() {
        if (!shown || !wantVisible || !follow || panelMouse.pressed) return
        var target = Math.max(0, bodyText.contentHeight - bodyH)
        if (Math.abs(root.scrollY - target) < 0.5) return
        if (animateNow) {
            autoScrollAnim.stop()
            autoScrollAnim.to = target
            autoScrollAnim.start()
        } else {
            root.scrollY = target
        }
    }
    onBodyHChanged: if (shown && wantVisible && follow) scheduleAutoScroll(true)
    function scheduleAutoScroll(animate) {
        animateNow = animate
        scrollTimer.restart()
    }
    Component.onCompleted: {
        if (wantVisible) {
            shown = true
            runEnter()
            follow = true
            scheduleAutoScroll(false)
        }
    }

    onMaxScrollYChanged: {
        if (root.scrollY > maxScrollY && !panelMouse.pressed && !autoScrollAnim.running) {
            autoScrollAnim.stop()
            root.scrollY = maxScrollY
        }
    }

    // ── glow (subtle; pulses only for live interim, never when hidden) ─────
    Rectangle {
        id: glow
        anchors.fill: panelBg
        anchors.margins: -2
        radius: 16
        color: "transparent"
        border.width: 4
        border.color: root.th ? root.th.withAlpha(root.glowColor, 0.22) : "#ffffff30"
        opacity: 0.8
        z: 0

        SequentialAnimation on opacity {
            running: root.shown && root.isInterim && !root.rm
            loops: Animation.Infinite
            NumberAnimation { from: 0.45; to: 0.95; duration: 900; easing.type: Easing.InOutSine }
            NumberAnimation { from: 0.95; to: 0.45; duration: 900; easing.type: Easing.InOutSine }
        }
    }

    Rectangle {
        id: panelBg
        anchors.fill: parent
        radius: 14
        color: root.cSurface
        border.width: 1
        border.color: root.borderColor
        z: 1

        Behavior on border.color { ColorAnimation { duration: root.rm ? 0 : 160 } }
    }

    // ── header: role label + live dot + close ──────────────────────────────
    Item {
        id: header
        x: root.padX
        y: root.padTop
        width: root.panelW - root.padX * 2 - 28
        height: root.headerH
        z: 2

        Row {
            anchors.verticalCenter: parent.verticalCenter
            spacing: 7

            Item {
                visible: root.isInterim
                width: root.isInterim ? 9 : 0
                height: 9
                anchors.verticalCenter: parent.verticalCenter

                Rectangle {
                    id: liveDot
                    anchors.centerIn: parent
                    width: 7
                    height: 7
                    radius: 3.5
                    color: root.cAccent
                    SequentialAnimation on scale {
                        running: root.shown && root.isInterim && !root.rm
                        loops: Animation.Infinite
                        NumberAnimation { from: 0.78; to: 1.14; duration: 620; easing.type: Easing.InOutSine }
                        NumberAnimation { from: 1.14; to: 0.78; duration: 620; easing.type: Easing.InOutSine }
                    }
                    SequentialAnimation on opacity {
                        running: root.shown && root.isInterim && !root.rm
                        loops: Animation.Infinite
                        NumberAnimation { from: 1.0; to: 0.42; duration: 620; easing.type: Easing.InOutSine }
                        NumberAnimation { from: 0.42; to: 1.0; duration: 620; easing.type: Easing.InOutSine }
                    }
                }
            }

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: root.roleLabel
                color: root.labelColor
                font.family: root.cSans
                font.pixelSize: 11
                font.weight: Font.DemiBold
                font.letterSpacing: 0.4
                Behavior on color { ColorAnimation { duration: root.rm ? 0 : 140 } }
            }
        }
    }

    // ── body: wrapped text in a clipped manual scroller (max 6 lines) ──────
    Item {
        id: bodyClip
        x: root.padX
        y: root.padTop + root.headerH + root.gapBody
        width: root.bodyW
        height: root.bodyH
        clip: true
        z: 2

        Text {
            id: bodyText
            width: parent.width
            y: -root.scrollY
            text: root.capText
            color: root.bodyColor
            font.family: root.cSans
            font.pixelSize: 13
            wrapMode: Text.Wrap
            lineHeightMode: Text.FixedHeight
            lineHeight: root.lineH
            textFormat: Text.PlainText
            Behavior on color { ColorAnimation { duration: root.rm ? 0 : 160 } }
        }
    }

    // Fade hint when more content exists below the visible 6 lines.
    Rectangle {
        visible: root.maxScrollY - root.scrollY > 2
        x: root.padX
        y: root.padTop + root.headerH + root.gapBody + root.bodyH - 16
        width: root.bodyW
        height: 16
        z: 3
        gradient: Gradient {
            GradientStop { position: 0.0; color: "transparent" }
            GradientStop { position: 1.0; color: root.th ? root.th.withAlpha(root.th.surface, 0.92) : "#0b1622eb" }
        }
        opacity: visible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.rm ? 0 : 140 } }
    }

    // ── input: click = open chat; wheel/drag = scroll; consumes clicks ──────
    MouseArea {
        id: panelMouse
        anchors.fill: parent
        z: 4
        acceptedButtons: Qt.AllButtons
        hoverEnabled: true
        cursorShape: Qt.PointingHandCursor
        property bool dragged: false
        property real pressY: 0
        property real pressScroll: 0

        onPressed: (mouse) => {
            dragged = false
            pressY = mouse.y
            pressScroll = root.scrollY
            autoScrollAnim.stop()
            root.follow = false
        }
        onPositionChanged: (mouse) => {
            if (!pressed || root.maxScrollY <= 0) return
            var dy = mouse.y - pressY
            if (!dragged && Math.abs(dy) > 4) dragged = true
            if (dragged) root.scrollY = root.clampScroll(pressScroll - dy)
        }
        onReleased: (mouse) => {
            if (mouse.button === Qt.LeftButton && !dragged) root.panelClicked()
            dragged = false
        }
        onCanceled: { dragged = false }
        onWheel: (wheel) => {
            autoScrollAnim.stop()
            root.follow = false
            root.scrollY = root.clampScroll(root.scrollY - wheel.angleDelta.y * 0.45)
            wheel.accepted = true
        }
    }

    // ── close button (above the panel click layer) ─────────────────────────
    Item {
        id: closeBtn
        z: 6
        width: 22
        height: 22
        x: root.panelW - root.padX - width
        y: root.padTop + (root.headerH - height) / 2

        Rectangle {
            anchors.fill: parent
            radius: 11
            color: closeMouse.containsMouse
                ? (root.th ? root.th.withAlpha(root.th.text, 0.10) : "#ffffff1a")
                : "transparent"
            Behavior on color { ColorAnimation { duration: root.rm ? 0 : 110 } }
        }
        Text {
            anchors.centerIn: parent
            text: "\u2715"
            color: closeMouse.containsMouse ? root.cText : root.cMuted
            font.family: root.cSans
            font.pixelSize: 10
            Behavior on color { ColorAnimation { duration: root.rm ? 0 : 110 } }
        }
        MouseArea {
            id: closeMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: (mouse) => {
                if (mouse.button === Qt.LeftButton) root.closeClicked()
            }
        }
    }
}
