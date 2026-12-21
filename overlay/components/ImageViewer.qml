import QtQuick

// Interactive image viewer (plan.md §5.3 A).
// Zoom wheel 1x-5x anchored at the cursor, drag to pan (when zoomed / actual),
// double-click reset, +/-/fit buttons, Esc / outside click / x to close,
// caption pill, hint, actions (rendered by ControlsBar).
Item {
    id: root
    property var app
    property var th
    property var layerData

    anchors.fill: parent
    visible: !!layerData
    enabled: app ? (!app.bubbleOpen && !app.menuOpen) : true
    // card entrance: opacity/scale/translate driven by root's card pull choreography
    opacity: app ? app.cardOpacity : 1
    scale: app ? app.cardScale : 1
    transformOrigin: Item.Center
    transform: Translate { y: app ? app.cardOffsetY : 0 }

    readonly property real sw: app ? app.sw : 1536
    readonly property real sh: app ? app.sh : 864
    readonly property bool hasActions: app ? app.actionList.length > 0 : false
    readonly property real hintY: sh - 24 - 32
    readonly property real actionsY: hintY - 10 - 36
    readonly property real captionY: (hasActions ? actionsY : hintY) - 10 - 32
    readonly property bool hasCaption: !!(layerData && (layerData.title || layerData.caption))
    readonly property real topPad: 68
    readonly property real bottomLimit: (hasCaption || hasActions) ? captionY - 12 : hintY - 12
    readonly property real areaW: sw * 0.88
    readonly property real areaH: Math.max(120, Math.min(sh * 0.74, bottomLimit - topPad))
    readonly property real centerX: sw / 2
    readonly property real centerY: topPad + areaH / 2

    readonly property string src: layerData ? (layerData.src || layerData.path || "") : ""
    readonly property string url: app && src ? app.fileUrl(src) : ""
    readonly property string fit: layerData && layerData.fit ? layerData.fit : "contain"
    readonly property bool isCover: fit === "cover"

    property bool loaded: false
    property string errorSrc: ""
    property real zoom: 1.0
    property real panX: 0.0
    property real panY: 0.0
    property bool dragging: false
    property real pressX: 0
    property real pressY: 0
    property real startPanX: 0
    property real startPanY: 0

    readonly property real iw: img.implicitWidth > 0 ? img.implicitWidth : 0
    readonly property real ih: img.implicitHeight > 0 ? img.implicitHeight : 0
    readonly property real baseW: {
        if (isCover) return areaW
        if (!loaded || iw <= 0 || ih <= 0) return areaW
        if (fit === "actual") return iw
        var s = Math.min(areaW / iw, areaH / ih)
        return iw * s
    }
    readonly property real baseH: {
        if (isCover) return areaH
        if (!loaded || iw <= 0 || ih <= 0) return areaH
        if (fit === "actual") return ih
        var s = Math.min(areaW / iw, areaH / ih)
        return ih * s
    }
    readonly property real dispW: baseW * zoom
    readonly property real dispH: baseH * zoom
    readonly property real dispX: centerX - dispW / 2 + panX
    readonly property real dispY: centerY - dispH / 2 + panY
    readonly property real limX: Math.max(0, (baseW * zoom - areaW) / 2)
    readonly property real limY: Math.max(0, (baseH * zoom - areaH) / 2)
    readonly property bool canPan: limX > 0.5 || limY > 0.5 || zoom > 1.001
    readonly property real zoomPct: Math.round(zoom * 100)

    // Report the unzoomed card rect so the orb can settle at the card corner.
    function reportCardRect() {
        if (!app || !visible) return
        if (errorSrc.length > 0 || !loaded) {
            app.setCardRect(sw / 2 - 200, sh / 2 - 70, 400, 140)
            return
        }
        app.setCardRect(centerX - baseW / 2, centerY - baseH / 2, baseW, baseH)
    }
    onBaseWChanged: reportCardRect()
    onBaseHChanged: reportCardRect()
    onLoadedChanged: reportCardRect()
    onErrorSrcChanged: reportCardRect()
    Component.onCompleted: reportCardRect()
    onVisibleChanged: if (visible) reportCardRect()

    onLayerDataChanged: {
        zoom = 1.0
        panX = 0.0
        panY = 0.0
        dragging = false
        loaded = false
        errorSrc = ""
    }

    function clampPan() {
        panX = Math.max(-limX, Math.min(limX, panX))
        panY = Math.max(-limY, Math.min(limY, panY))
    }
    function resetView() {
        zoom = 1.0
        panX = 0.0
        panY = 0.0
    }
    function applyZoom(nz, ax, ay) {
        var target = Math.max(1.0, Math.min(5.0, nz))
        var anchorX = (ax === undefined) ? centerX : ax
        var anchorY = (ay === undefined) ? centerY : ay
        // point under the anchor in image-local coordinates (before scaling)
        var px = (anchorX - centerX - panX) / zoom + baseW / 2
        var py = (anchorY - centerY - panY) / zoom + baseH / 2
        var limX2 = Math.max(0, (baseW * target - areaW) / 2)
        var limY2 = Math.max(0, (baseH * target - areaH) / 2)
        var nx = anchorX - centerX - (px - baseW / 2) * target
        var ny = anchorY - centerY - (py - baseH / 2) * target
        zoom = target
        panX = Math.max(-limX2, Math.min(limX2, nx))
        panY = Math.max(-limY2, Math.min(limY2, ny))
        if (target <= 1.001) { panX = 0; panY = 0 }
    }
    function insideImage(px, py) {
        return px >= dispX - 4 && px <= dispX + dispW + 4 && py >= dispY - 4 && py <= dispY + dispH + 4
    }

    Connections {
        target: root.app
        function onZoomRequest(action) {
            if (action === "in") root.applyZoom(root.zoom * 1.2)
            else if (action === "out") root.applyZoom(root.zoom / 1.2)
            else if (action === "fit") root.resetView()
        }
        function onSceneLayersChanged() { root.reportCardRect() }
    }

    // hidden Image that loads and measures the file
    Image {
        id: img
        visible: false
        asynchronous: true
        cache: true
        smooth: true
        source: root.url
        onStatusChanged: {
            if (status === Image.Ready) {
                root.loaded = true
                root.errorSrc = ""
                root.reportCardRect()
            } else if (status === Image.Error) {
                root.loaded = false
                root.errorSrc = root.src
                if (root.app) root.app.imageError(root.src)
            }
        }
    }

    // Image + soft shadow (hidden on error)
    Item {
        visible: root.loaded && root.errorSrc.length === 0

        // soft shadow blob under the image
        Rectangle {
            x: root.dispX - 10
            y: root.dispY - 6
            width: root.dispW + 20
            height: root.dispH + 20
            radius: 26
            color: "#000000"
            opacity: 0.34
        }
        Rectangle {
            x: root.dispX + 2
            y: root.dispY + 6
            width: root.dispW - 4
            height: root.dispH
            radius: 22
            color: "#000000"
            opacity: 0.28
        }

        Image {
            id: shown
            x: root.centerX - root.baseW / 2 + root.panX
            y: root.centerY - root.baseH / 2 + root.panY
            width: root.baseW
            height: root.baseH
            scale: root.zoom
            transformOrigin: Item.Center
            fillMode: root.isCover ? Image.PreserveAspectCrop : Image.PreserveAspectFit
            source: root.url
            asynchronous: true
            cache: true
            smooth: true
            opacity: 0
            Behavior on opacity { NumberAnimation { duration: root.app && root.app.reducedMotion ? 80 : 160; easing.type: Easing.OutCubic } }
            Component.onCompleted: opacity = 1
            onStatusChanged: if (status === Image.Ready) opacity = 1
        }

        // rounded glass edge
        Rectangle {
            x: root.dispX
            y: root.dispY
            width: root.dispW
            height: root.dispH
            radius: 18
            color: "transparent"
            border.color: root.th.withAlpha("#ffffff", 0.10)
            border.width: 1
        }
    }

    // Loading placeholder
    Rectangle {
        visible: !root.loaded && root.errorSrc.length === 0 && root.url.length > 0
        anchors.centerIn: parent
        width: 180
        height: 44
        radius: 22
        color: root.th.surfaceGlass
        border.color: root.th.border
        border.width: 1
        Text {
            anchors.centerIn: parent
            text: "Memuat gambar\u2026"
            color: root.th.muted
            font.family: root.th.sans
            font.pixelSize: 12
        }
    }

    // Error card
    Rectangle {
        visible: root.errorSrc.length > 0
        anchors.centerIn: parent
        width: Math.min(460, root.sw - 96)
        height: errCol.implicitHeight + 44
        radius: 16
        color: root.th.surfaceGlass2
        border.color: root.th.withAlpha(root.th.error, 0.45)
        border.width: 1
        Column {
            id: errCol
            anchors.centerIn: parent
            width: parent.width - 48
            spacing: 8
            Row {
                spacing: 8
                anchors.horizontalCenter: parent.horizontalCenter
                Text {
                    text: "\u26A0"
                    color: root.th.error
                    font.pixelSize: 16
                }
                Text {
                    text: "Gambar tidak bisa dimuat"
                    color: root.th.text
                    font.family: root.th.sans
                    font.pixelSize: 14
                    font.weight: Font.DemiBold
                }
            }
            Text {
                width: parent.width
                text: root.errorSrc
                color: root.th.muted
                font.family: root.th.mono
                font.pixelSize: 11
                elide: Text.ElideMiddle
                horizontalAlignment: Text.AlignHCenter
            }
            Rectangle {
                visible: root.app.sceneInteractive
                anchors.horizontalCenter: parent.horizontalCenter
                width: 92
                height: 34
                radius: 17
                color: errMouse.containsMouse ? root.th.accentBright : root.th.accent
                Text {
                    anchors.centerIn: parent
                    text: "Tutup"
                    color: "#04121a"
                    font.family: root.th.sans
                    font.pixelSize: 12
                    font.weight: Font.DemiBold
                }
                MouseArea {
                    id: errMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.app.requestClose("close_button")
                }
            }
        }
    }

    // ── caption pill ───────────────────────────────────────────────────────
    Rectangle {
        visible: root.hasCaption && root.errorSrc.length === 0
        anchors.horizontalCenter: parent.horizontalCenter
        y: root.captionY
        width: Math.min(capRow.implicitWidth + 30, root.sw * 0.74)
        height: 32
        radius: 16
        color: root.th.withAlpha(root.th.surface, 0.92)
        border.color: root.th.border
        border.width: 1
        clip: true
        Row {
            id: capRow
            x: 15
            anchors.verticalCenter: parent.verticalCenter
            spacing: 8
            Text {
                text: root.layerData && root.layerData.title ? root.layerData.title : ""
                visible: text.length > 0
                color: root.th.text
                font.family: root.th.sans
                font.pixelSize: 13
                font.weight: Font.DemiBold
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: (root.layerData && root.layerData.title && root.layerData.caption) ? "\u00B7" : ""
                visible: text.length > 0
                color: root.th.withAlpha(root.th.muted, 0.7)
                font.family: root.th.sans
                font.pixelSize: 13
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: root.layerData && root.layerData.caption ? root.layerData.caption : ""
                visible: text.length > 0
                color: root.th.muted
                font.family: root.th.sans
                font.pixelSize: 12
                anchors.verticalCenter: parent.verticalCenter
            }
        }
    }

    // ── zoom controls pill (bottom-right) ──────────────────────────────────
    Rectangle {
        visible: root.errorSrc.length === 0 && (!root.layerData || root.layerData.controls !== false) && root.app.sceneInteractive
        x: root.sw - 24 - width
        y: root.hintY
        width: zoomRow.implicitWidth + 12
        height: 32
        radius: 16
        color: root.th.withAlpha(root.th.surface, 0.92)
        border.color: root.th.border
        border.width: 1
        Row {
            id: zoomRow
            x: 6
            anchors.verticalCenter: parent.verticalCenter
            spacing: 0

            // minus
            Rectangle {
                width: 30; height: 28; radius: 8
                color: zmMouse.containsMouse ? root.th.withAlpha(root.th.accent, 0.2) : "transparent"
                Text { anchors.centerIn: parent; text: "\u2212"; color: root.th.text; font.family: root.th.sans; font.pixelSize: 15 }
                MouseArea { id: zmMouse; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor; onClicked: root.applyZoom(root.zoom / 1.2) }
            }
            Text {
                width: 44
                height: 28
                horizontalAlignment: Text.AlignHCenter
                verticalAlignment: Text.AlignVCenter
                text: root.zoomPct + "%"
                color: root.zoom > 1.001 ? root.th.accentBright : root.th.muted
                font.family: root.th.mono
                font.pixelSize: 11
            }
            // plus
            Rectangle {
                width: 30; height: 28; radius: 8
                color: zpMouse.containsMouse ? root.th.withAlpha(root.th.accent, 0.2) : "transparent"
                Text { anchors.centerIn: parent; text: "+"; color: root.th.text; font.family: root.th.sans; font.pixelSize: 16 }
                MouseArea { id: zpMouse; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor; onClicked: root.applyZoom(root.zoom * 1.2) }
            }
            // fit
            Rectangle {
                width: 40; height: 28; radius: 8
                color: zfMouse.containsMouse ? root.th.withAlpha(root.th.accent, 0.2) : "transparent"
                Text { anchors.centerIn: parent; text: "Fit"; color: root.th.text; font.family: root.th.sans; font.pixelSize: 12 }
                MouseArea { id: zfMouse; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor; onClicked: root.resetView() }
            }
        }
    }

    // ── gesture surface (wheel / drag / click-outside / double-click) ──────
    MouseArea {
        anchors.fill: parent
        z: -1
        enabled: root.app ? root.app.sceneInteractive : true
        acceptedButtons: Qt.LeftButton
        hoverEnabled: true
        cursorShape: root.canPan ? (root.dragging ? Qt.ClosedHandCursor : Qt.OpenHandCursor) : Qt.ArrowCursor
        onWheel: (wheel) => {
            wheel.accepted = true
            if (root.errorSrc.length > 0 || !root.loaded) return
            var dy = wheel.angleDelta.y
            if (dy === 0) return
            var py = wheel.pixelDelta ? wheel.pixelDelta.y : 0
            var factor = py !== 0 ? Math.pow(1.0022, py) : (dy > 0 ? 1.16 : 1 / 1.16)
            root.applyZoom(root.zoom * factor, wheel.x, wheel.y)
        }
        onPressed: (mouse) => {
            if (mouse.button !== Qt.LeftButton) return
            if (!root.loaded || root.errorSrc.length > 0) return
            root.pressX = mouse.x
            root.pressY = mouse.y
            root.startPanX = root.panX
            root.startPanY = root.panY
            root.dragging = true
        }
        onPositionChanged: (mouse) => {
            if (!root.dragging || !pressed) return
            if (!root.canPan) return
            root.panX = Math.max(-root.limX, Math.min(root.limX, root.startPanX + (mouse.x - root.pressX)))
            root.panY = Math.max(-root.limY, Math.min(root.limY, root.startPanY + (mouse.y - root.pressY)))
        }
        onReleased: (mouse) => {
            root.dragging = false
        }
        onCanceled: root.dragging = false
        onDoubleClicked: (mouse) => {
            if (!root.loaded || root.errorSrc.length > 0) return
            root.resetView()
        }
        onClicked: (mouse) => {
            if (mouse.button !== Qt.LeftButton) return
            if (root.errorSrc.length > 0) return
            if (root.insideImage(mouse.x, mouse.y)) return
            if (root.app.meta.close_on_click_outside === false) return
            root.app.requestClose("click_outside")
        }
    }
}
