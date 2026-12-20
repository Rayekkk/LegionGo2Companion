// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
Rectangle {
    id:badge
    property string text:""
    property string tone:"blue"  // the accent colour
    UiTheme { id:theme }
    readonly property color ink:tone==="neutral"?theme.muted:tone==="green"?theme.success:tone==="amber"?theme.warning:theme.accentText
    implicitWidth:label.implicitWidth+22; implicitHeight:28
    radius:height/2
    color:theme.tint(ink,0.13)
    Label { textFormat:Text.PlainText; id:label; anchors.centerIn:parent; text:badge.text; color:badge.ink; font.pixelSize:theme.fontTiny; font.weight:Font.DemiBold }
}
