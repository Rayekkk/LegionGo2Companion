// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
QtObject {
    readonly property color background: "#0d0f14"
    readonly property color sidebar: "#0a0c10"
    readonly property color card: "#151820"
    readonly property color input: "#20242e"
    readonly property color inputHover: "#2a2f3b"
    readonly property color border: "#2a2f3b"
    readonly property color divider: "#222732"
    readonly property color selected: "#281f45"
    readonly property color hover: "#1b1f29"
    readonly property color text: "#eceef3"
    readonly property color muted: "#9ba3b1"
    readonly property color faint: "#8a92a1"
    // The violet of the plugin logo for lines and marks. Under white text it is a shade darker (accent, contrast
    // above 4.5); accentText is its light tint for text, icons and focus rings.
    readonly property color brand: "#9b6dff"
    readonly property color accent: "#7c4dff"
    readonly property color accentHover: "#8050ff"
    readonly property color accentDown: "#6a3bee"
    readonly property color accentText: "#b79aff"
    readonly property color success: "#5fd19b"
    readonly property color warning: "#e6ba6b"
    readonly property color danger: "#f2707c"
    // Touch first: 48 px targets, 16 px body text, notes never below 13 px.
    readonly property int target: 48
    readonly property int font: 16
    readonly property int fontSmall: 14
    readonly property int fontTiny: 13
    readonly property int radius: 10
    readonly property int cardRadius: 16
    function tint(tone,alpha) { return Qt.rgba(tone.r,tone.g,tone.b,alpha); }
    // Layout: pages stop growing at contentWidth (left aligned under the title); a page with one
    // card keeps it at formWidth; two cards per row from twoColumns; one gap between all cards.
    readonly property int contentWidth: 1240
    readonly property int formWidth: 760
    readonly property int twoColumns: 960
    readonly property int gap: 18
}
