import QtQuick

// Gallery / slides viewer (plan.md §5.3 B).
// Arrows, dots, counter, thumbnails, auto-advance (interval_ms), loop,
// keyboard via app.galleryNavigate, crossfade + 8px slide + 0.98->1 scale.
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
    // v0.12 lazy document pages: a gallery layer with doc_id; items start with
    // empty src and are filled by the Rust core after {event:"doc_page"}.
    readonly property bool isDoc: !!(layerData && layerData.doc_id)
    readonly property string docId: isDoc ? String(layerData.doc_id) : ""
    readonly property bool hasThumbs: !!(layerData && layerData.thumbnails) && !isDoc
    readonly property bool autoPlay: !!(layerData && layerData.interval_ms && layerData.interval_ms > 0)
    readonly property bool loop: layerData ? layerData.loop !== false : true
    readonly property int intervalMs: (layerData && layerData.interval_ms && layerData.interval_ms > 0) ? layerData.interval_ms : 60000
    readonly property var items: {
        if (!layerData) return []
        if (layerData.items && layerData.items.length) return layerData.items
        if (layerData.paths && layerData.paths.length) {
            var a = []
            for (var i = 0; i < layerData.paths.length; i++) a.push({src: layerData.paths[i]})
            return a
        }
        if (layerData.src) return [{src: layerData.src, title: layerData.title, caption: layerData.caption}]
        return []
    }
    readonly property int count: items.length

    readonly property real hintY: sh - 24 - 32
    readonly property real actionsY: hintY - 10 - 36
    readonly property real thumbsY: (hasActions ? actionsY : hintY) - 10 - 56
    readonly property real navY: (hasThumbs ? thumbsY : (hasActions ? actionsY : hintY)) - 10 - 34
    readonly property real captionY: navY - 10 - 32
    readonly property bool hasCaption: {
        var it = root.curItem
        return !!(it && (it.title || it.caption))
    }
    readonly property real topPad: 68
    readonly property real bottomLimit: (hasCaption ? captionY : navY) - 12
    readonly property real areaW: sw * 0.88
    readonly property real areaH: Math.max(120, Math.min(sh * 0.72, bottomLimit - topPad))
    readonly property real centerX: sw / 2
    readonly property real centerY: topPad + areaH / 2

    property int cur: 0
    property int stepTarget: 0
    property int dirStep: 1
    property bool animating: false
    property bool loaded: false
    property string errorSrc: ""
    property real slideProgress: 0
    // v0.23: document page zoom/pan (wheel zoom anchored at cursor; docs only;
    // plain image galleries keep the swipe navigation).
    property real zoom: 1.0
    property real panX: 0.0
    property real panY: 0.0
    property bool dragging: false
    property real pressX: 0
    property real pressY: 0
    property real startPanX: 0
    property real startPanY: 0

    readonly property var curItem: (cur >= 0 && cur < items.length) ? items[cur] : ({})
    readonly property string curSrc: curItem ? (curItem.src || curItem.path || "") : ""
    readonly property string curUrl: app && curSrc ? app.fileUrl(curSrc) : ""
    readonly property real iw: shown.implicitWidth > 0 ? shown.implicitWidth : 0
    readonly property real ih: shown.implicitHeight > 0 ? shown.implicitHeight : 0
    readonly property real baseW: {
        if (!loaded || iw <= 0 || ih <= 0) return areaW * 0.8
        return iw * Math.min(areaW / iw, areaH / ih)
    }
    readonly property real baseH: {
        if (!loaded || iw <= 0 || ih <= 0) return areaH * 0.8
        return ih * Math.min(areaW / iw, areaH / ih)
    }
    readonly property real zoomScale: isDoc ? zoom : 1.0
    readonly property real dispW: baseW * zoomScale
    readonly property real dispH: baseH * zoomScale
    readonly property real dispX: centerX - dispW / 2 + (isDoc ? panX : 0)
    readonly property real dispY: centerY - dispH / 2 + (isDoc ? panY : 0)
    readonly property real limX: Math.max(0, (baseW * zoomScale - areaW) / 2)
    readonly property real limY: Math.max(0, (baseH * zoomScale - areaH) / 2)
    readonly property bool canPan: isDoc && (limX > 0.5 || limY > 0.5)
    readonly property real zoomPct: Math.round(zoom * 100)

    onLayerDataChanged: {
        // v0.12: page updates carry layerData.index (the current page) so a
        // lazy page fill must not snap the viewer back to page 0.
        var start = 0
        if (layerData) {
            if (layerData.index !== undefined && layerData.index !== null) start = Math.max(0, Math.min(count - 1, layerData.index | 0))
            else if (layerData.start_index !== undefined) start = Math.max(0, Math.min(count - 1, layerData.start_index | 0))
        }
        cur = start
        stepTarget = start
        loaded = false
        errorSrc = ""
        slideProgress = 0
        resetZoomView()
        requestDocPage()
    }
    Component.onCompleted: {
        resetFromLayer()
    }
    function resetFromLayer() {
        var start = 0
        if (layerData) {
            if (layerData.index !== undefined && layerData.index !== null) start = Math.max(0, Math.min(count - 1, layerData.index | 0))
            else if (layerData.start_index !== undefined) start = Math.max(0, Math.min(count - 1, layerData.start_index | 0))
        }
        cur = start
        stepTarget = start
        loaded = false
        errorSrc = ""
        resetZoomView()
        if (autoPlay) { slideProgress = 0; progAnim.restart() }
        requestDocPage()
    }

    function requestDocPage() {
        if (!isDoc) return
        // Read the item for `cur` directly: inside onCurChanged the curItem
        // binding has not been re-evaluated yet, so curItem would be one page
        // behind (and wrongly report the previous page's src).
        var it = items[cur] || {}
        var src = it.src || it.path || ""
        if (src.length === 0) {
            app.emitDocPage(docId, cur)
        }
    }

    function reportCardRect() {
        if (!app || !visible) return
        if (errorSrc.length > 0 || !loaded) {
            if (isDoc && curUrl.length === 0) {
                app.setCardRect(centerX - areaW / 2, centerY - areaH / 2, areaW, areaH)
            } else {
                app.setCardRect(sw / 2 - 200, sh / 2 - 70, 400, 140)
            }
            return
        }
        app.setCardRect(centerX - baseW / 2, centerY - baseH / 2, baseW, baseH)
    }
    onBaseWChanged: reportCardRect()
    onBaseHChanged: reportCardRect()
    onLoadedChanged: reportCardRect()
    onErrorSrcChanged: reportCardRect()
    onVisibleChanged: if (visible) { resetFromLayer(); reportCardRect() }

    function jumpTo(n) {
        if (n === cur || animating || n < 0 || n >= count) return
        dirStep = n > cur ? 1 : -1
        stepTarget = n
        animating = true
        transAnim.restart()
    }
    function navigate(dir) {
        if (count < 2) return
        var n = cur + dir
        if (n < 0) { if (loop) n = count - 1; else return }
        if (n >= count) { if (loop) n = 0; else return }
        jumpTo(n)
    }
    function advanceAuto() {
        if (count < 2) return
        if (cur >= count - 1 && !loop) return
        navigate(1)
    }
    function resetZoomView() {
        zoom = 1.0
        panX = 0.0
        panY = 0.0
        dragging = false
    }
    function applyZoom(nz, ax, ay) {
        if (!isDoc) return
        var target = Math.max(1.0, Math.min(5.0, nz))
        var anchorX = (ax === undefined) ? centerX : ax
        var anchorY = (ay === undefined) ? centerY : ay
        // point under the anchor in page-local coordinates (before scaling)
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
    function insidePage(px, py) {
        return px >= dispX - 4 && px <= dispX + dispW + 4
            && py >= dispY - 4 && py <= dispY + dispH + 4
    }

    Connections {
        target: root.app
        function onGalleryNavigate(dir) { root.navigate(dir) }
        function onZoomRequest(action) {
            if (!root.isDoc) return
            if (action === "in") root.applyZoom(root.zoom * 1.2)
            else if (action === "out") root.applyZoom(root.zoom / 1.2)
            else if (action === "fit") root.resetZoomView()
        }
        function onSceneLayersChanged() { root.reportCardRect() }
    }

    SequentialAnimation {
        id: transAnim
        running: false
        NumberAnimation { target: shown; property: "opacity"; to: 0; duration: 70; easing.type: Easing.InQuad }
        ScriptAction {
            script: {
                root.cur = root.stepTarget
                root.loaded = false
                root.errorSrc = ""
                root.reportCardRect()
            }
        }
        PauseAnimation { duration: 30 }
        ParallelAnimation {
            NumberAnimation { target: shown; property: "opacity"; to: 1; duration: 160; easing.type: Easing.OutCubic }
            NumberAnimation { target: slideTr; property: "x"; from: root.dirStep * 10; to: 0; duration: 220; easing.type: Easing.OutCubic }
            NumberAnimation { target: slideWrap; property: "scale"; from: 0.985; to: 1.0; duration: 220; easing.type: Easing.OutCubic }
        }
        ScriptAction { script: { root.animating = false; root.reportCardRect() } }
    }

    NumberAnimation {
        id: progAnim
        target: root
        property: "slideProgress"
        from: 0
        to: 1
        duration: root.intervalMs
        loops: 1
    }
    onCurChanged: {
        resetZoomView()
        if (autoPlay) {
            slideProgress = 0
            progAnim.restart()
        }
        requestDocPage()
    }
    Timer {
        interval: root.intervalMs
        repeat: true
        running: root.visible && root.autoPlay && !root.animating && root.app
                 && !root.app.bubbleOpen && !root.app.menuOpen && !root.app.closing
        onTriggered: root.advanceAuto()
    }

    // hidden preloader for the other slides
    Repeater {
        model: root.items
        delegate: Image {
            required property var modelData
            required property int index
            visible: false
            asynchronous: true
            cache: true
            source: root.app && (modelData.src || modelData.path) ? root.app.fileUrl(modelData.src || modelData.path) : ""
        }
    }

    // ── slide image ────────────────────────────────────────────────────────
    // Documents are clipped to the content area so a zoomed page never covers
    // the top bar, caption, navigation, or zoom controls.
    Item {
        id: docViewport
        x: root.centerX - root.areaW / 2
        y: root.topPad
        width: root.areaW
        height: root.areaH
        clip: root.isDoc
        Item {
            id: slideWrap
            x: root.dispX - docViewport.x
            y: root.dispY - docViewport.y
            width: root.dispW
            height: root.dispH
            visible: root.errorSrc.length === 0
            transform: Translate { id: slideTr; x: 0 }

        Rectangle {
            anchors.fill: parent
            anchors.margins: -10
            radius: 24
            color: "#000000"
            opacity: 0.34
        }
        Rectangle {
            anchors.fill: parent
            anchors.topMargin: 6
            radius: 20
            color: "#000000"
            opacity: 0.26
        }
        Image {
            id: shown
            anchors.fill: parent
            fillMode: Image.PreserveAspectFit
            source: root.curUrl
            asynchronous: true
            cache: true
            smooth: true
            opacity: 0
            onStatusChanged: {
                if (status === Image.Ready) {
                    root.loaded = true
                    root.errorSrc = ""
                    if (!root.animating) shown.opacity = 1
                    root.reportCardRect()
                } else if (status === Image.Error) {
                    root.loaded = false
                    root.errorSrc = root.curSrc
                    if (root.app) root.app.imageError(root.curSrc)
                }
            }
        }
            Rectangle {
                anchors.fill: parent
                radius: 18
                color: "transparent"
                border.color: root.th.withAlpha("#ffffff", 0.10)
                border.width: 1
            }
        }
    }

    // loading placeholder
    Rectangle {
        visible: !root.loaded && root.errorSrc.length === 0 && (root.curUrl.length > 0 || root.isDoc)
        anchors.centerIn: parent
        width: 180
        height: 44
        radius: 22
        color: root.th.surfaceGlass
        border.color: root.th.border
        border.width: 1
        Text {
            anchors.centerIn: parent
            text: root.isDoc ? "Memuat halaman\u2026" : "Memuat gambar\u2026"
            color: root.th.muted
            font.family: root.th.sans
            font.pixelSize: 12
        }
    }

    // error card for the current slide
    Rectangle {
        visible: root.errorSrc.length > 0
        anchors.centerIn: parent
        width: Math.min(460, root.sw - 96)
        height: errCol.implicitHeight + 40
        radius: 16
        color: root.th.surfaceGlass2
        border.color: root.th.withAlpha(root.th.error, 0.45)
        border.width: 1
        Column {
            id: errCol
            anchors.centerIn: parent
            width: parent.width - 48
            spacing: 8
            Text {
                anchors.horizontalCenter: parent.horizontalCenter
                text: root.isDoc ? "Halaman tidak bisa dimuat" : "Gambar tidak bisa dimuat"
                color: root.th.text
                font.family: root.th.sans
                font.pixelSize: 14
                font.weight: Font.DemiBold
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
        }
    }

    // ── arrows ─────────────────────────────────────────────────────────────
    Rectangle {
        id: prevBtn
        visible: root.count > 1 && root.errorSrc.length === 0 && root.app.sceneInteractive
        readonly property bool enabled: root.loop || root.cur > 0
        x: Math.max(16, root.centerX - root.baseW / 2 - 54)
        y: root.centerY - 20
        width: 40; height: 40; radius: 20
        color: prevMouse.containsMouse && enabled ? root.th.withAlpha(root.th.accent, 0.24) : root.th.surfaceGlass
        border.color: prevMouse.containsMouse && enabled ? root.th.accentBright : root.th.border
        border.width: 1
        opacity: enabled ? 1 : 0.35
        Behavior on color { ColorAnimation { duration: 120 } }
        Text { anchors.centerIn: parent; text: "\u2039"; color: root.th.text; font.family: root.th.sans; font.pixelSize: 25; y: -2 }
        MouseArea {
            id: prevMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.navigate(-1)
        }
    }
    Rectangle {
        id: nextBtn
        visible: root.count > 1 && root.errorSrc.length === 0 && root.app.sceneInteractive
        readonly property bool enabled: root.loop || root.cur < root.count - 1
        x: Math.min(root.sw - 16 - 40, root.centerX + root.baseW / 2 + 14)
        y: root.centerY - 20
        width: 40; height: 40; radius: 20
        color: nextMouse.containsMouse && enabled ? root.th.withAlpha(root.th.accent, 0.24) : root.th.surfaceGlass
        border.color: nextMouse.containsMouse && enabled ? root.th.accentBright : root.th.border
        border.width: 1
        opacity: enabled ? 1 : 0.35
        Behavior on color { ColorAnimation { duration: 120 } }
        Text { anchors.centerIn: parent; text: "\u203A"; color: root.th.text; font.family: root.th.sans; font.pixelSize: 25; y: -2 }
        MouseArea {
            id: nextMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.navigate(1)
        }
    }

    // ── progress bar (slides) ──────────────────────────────────────────────
    Rectangle {
        visible: root.autoPlay && root.count > 1 && root.errorSrc.length === 0
        x: root.dispX
        y: root.dispY + root.dispH + 10
        width: root.dispW
        height: 3
        radius: 1.5
        color: root.th.withAlpha("#ffffff", 0.10)
        Rectangle {
            width: parent.width * root.slideProgress
            height: parent.height
            radius: 1.5
            color: root.th.accent
        }
    }

    // ── dots + counter row ─────────────────────────────────────────────────
    Row {
        id: navRow
        visible: root.count > 0
        anchors.horizontalCenter: parent.horizontalCenter
        y: root.navY
        height: 34
        spacing: 12

        Row {
            visible: !root.isDoc
            anchors.verticalCenter: parent.verticalCenter
            spacing: 6
            Repeater {
                model: root.items
                delegate: Rectangle {
                    required property int index
                    width: root.cur === index ? 18 : 7
                    height: 7
                    radius: 3.5
                    color: root.cur === index ? root.th.accent : root.th.withAlpha("#ffffff", 0.22)
                    anchors.verticalCenter: parent.verticalCenter
                    Behavior on width { NumberAnimation { duration: 160; easing.type: Easing.OutCubic } }
                    Behavior on color { ColorAnimation { duration: 160 } }
                    MouseArea {
                        anchors.fill: parent
                        anchors.margins: -6
                        cursorShape: Qt.PointingHandCursor
                        onClicked: root.jumpTo(index)
                    }
                }
            }
        }
        Text {
            anchors.verticalCenter: parent.verticalCenter
            text: root.count > 0 ? (root.cur + 1) + " / " + root.count : ""
            color: root.th.text
            font.family: root.th.mono
            font.pixelSize: 12
        }
    }

    // ── thumbnails ─────────────────────────────────────────────────────────
    Row {
        id: thumbsRow
        visible: root.hasThumbs && root.count > 1
        anchors.horizontalCenter: parent.horizontalCenter
        y: root.thumbsY
        height: 56
        spacing: 8
        Repeater {
            model: root.items
            delegate: Rectangle {
                id: thumb
                required property var modelData
                required property int index
                width: 72
                height: 48
                radius: 8
                color: root.th.surfaceGlass
                border.color: root.cur === index ? root.th.accent : root.th.border
                border.width: root.cur === index ? 1.5 : 1
                opacity: root.cur === index ? 1 : 0.62
                Behavior on opacity { NumberAnimation { duration: 140 } }
                clip: true
                Image {
                    anchors.fill: parent
                    anchors.margins: 2
                    source: root.app && (thumb.modelData.src || thumb.modelData.path) ? root.app.fileUrl(thumb.modelData.src || thumb.modelData.path) : ""
                    fillMode: Image.PreserveAspectCrop
                    asynchronous: true
                    cache: true
                }
                MouseArea {
                    anchors.fill: parent
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.jumpTo(thumb.index)
                }
            }
        }
    }

    // ── caption pill (current item) ────────────────────────────────────────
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
                text: root.curItem && root.curItem.title ? root.curItem.title : ""
                visible: text.length > 0
                color: root.th.text
                font.family: root.th.sans
                font.pixelSize: 13
                font.weight: Font.DemiBold
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: (root.curItem && root.curItem.title && root.curItem.caption) ? "\u00B7" : ""
                visible: text.length > 0
                color: root.th.withAlpha(root.th.muted, 0.7)
                font.family: root.th.sans
                font.pixelSize: 13
                anchors.verticalCenter: parent.verticalCenter
            }
            Text {
                text: root.curItem && root.curItem.caption ? root.curItem.caption : ""
                visible: text.length > 0
                color: root.th.muted
                font.family: root.th.sans
                font.pixelSize: 12
                anchors.verticalCenter: parent.verticalCenter
            }
        }
    }

    // ── zoom controls pill (document pages) ────────────────────────────────
    Rectangle {
        visible: root.isDoc && root.errorSrc.length === 0
                 && (!root.layerData || root.layerData.controls !== false)
                 && root.app.sceneInteractive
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
                MouseArea { id: zfMouse; anchors.fill: parent; hoverEnabled: true; cursorShape: Qt.PointingHandCursor; onClicked: root.resetZoomView() }
            }
        }
    }

    // ── outside click / wheel swipe / doc zoom + drag pan ──────────────────
    MouseArea {
        anchors.fill: parent
        z: -1
        enabled: root.app ? root.app.sceneInteractive : true
        acceptedButtons: Qt.LeftButton
        hoverEnabled: true
        cursorShape: root.canPan ? (root.dragging ? Qt.ClosedHandCursor : Qt.OpenHandCursor) : Qt.ArrowCursor
        onWheel: (wheel) => {
            var dx = wheel.angleDelta.x
            var dy = wheel.angleDelta.y
            if (root.isDoc && Math.abs(dy) >= Math.abs(dx)) {
                wheel.accepted = true
                if (root.errorSrc.length > 0 || !root.loaded || dy === 0) return
                var py = wheel.pixelDelta ? wheel.pixelDelta.y : 0
                var factor = py !== 0 ? Math.pow(1.0022, py) : (dy > 0 ? 1.16 : 1 / 1.16)
                root.applyZoom(root.zoom * factor, wheel.x, wheel.y)
            } else if (Math.abs(dx) > Math.abs(dy) && Math.abs(dx) > 20) {
                wheel.accepted = true
                root.navigate(dx > 0 ? -1 : 1)
            }
        }
        onPressed: (mouse) => {
            if (mouse.button !== Qt.LeftButton) return
            if (!root.isDoc || !root.loaded || root.errorSrc.length > 0) return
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
        onReleased: {
            root.dragging = false
        }
        onCanceled: root.dragging = false
        onDoubleClicked: {
            if (!root.isDoc || root.errorSrc.length > 0) return
            root.resetZoomView()
        }
        onClicked: (mouse) => {
            if (mouse.button !== Qt.LeftButton) return
            if (root.errorSrc.length > 0) return
            if (root.insidePage(mouse.x, mouse.y)) return
            if (root.app.meta.close_on_click_outside === false) return
            root.app.requestClose("click_outside")
        }
    }
}
