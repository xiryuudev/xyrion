import QtQuick

// Xyrion visual tokens (plan.md §5.2 / §5.7). Instantiated once in shell.qml
// and passed to every component as `th`.
QtObject {
    readonly property color bg: "#050b12"
    readonly property color surface: "#0b1622"
    readonly property color surfaceGlass: Qt.rgba(11 / 255, 22 / 255, 34 / 255, 0.92)
    readonly property color surfaceGlass2: Qt.rgba(11 / 255, 22 / 255, 34 / 255, 0.96)
    readonly property color border: Qt.rgba(1, 1, 1, 0.08)
    readonly property color borderStrong: Qt.rgba(1, 1, 1, 0.16)
    readonly property color text: "#e2eefa"
    readonly property color muted: "#8b9bab"
    readonly property color accent: "#22d3ee"
    readonly property color accentBright: "#67e8f9"
    readonly property color attention: "#fff59b"
    readonly property color success: "#9bfece"
    readonly property color error: "#fd4663"
    readonly property color dim: "#02060c"

    readonly property string sans: "Noto Sans"
    readonly property string mono: "Noto Sans Mono"

    readonly property int micro: 120
    readonly property int shortDur: 180
    readonly property int medium: 280
    readonly property int drawOn: 500

    function withAlpha(c, a) {
        return Qt.rgba(c.r, c.g, c.b, a)
    }

    function clamp(v, lo, hi) {
        return v < lo ? lo : (v > hi ? hi : v)
    }
}
