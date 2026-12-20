// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
Button {
    id:control
    // primary: the one commit action of a card; secondary: every other action; danger: destructive; quiet: minor, without a frame.
    property string tone:"secondary"
    UiTheme { id:theme }
    implicitHeight:theme.target
    implicitWidth:Math.max(96,label.implicitWidth+36)
    horizontalPadding:18; verticalPadding:10
    hoverEnabled:true
    opacity:enabled?1:0.42
    font.pixelSize:15; font.weight:Font.DemiBold
    contentItem:Text { textFormat:Text.PlainText;
        id:label; text:control.text; font:control.font
        color:control.tone==="primary"?"#ffffff":control.tone==="danger"?theme.danger:control.tone==="quiet"?theme.accentText:theme.text
        horizontalAlignment:Text.AlignHCenter; verticalAlignment:Text.AlignVCenter
        elide:Text.ElideRight
    }
    background:Rectangle {
        radius:theme.radius
        color:control.tone==="primary"?(control.down?theme.accentDown:control.hovered?theme.accentHover:theme.accent):
            control.tone==="danger"?theme.tint(theme.danger,control.down?0.26:control.hovered?0.18:0.10):
            control.tone==="quiet"?(control.down?theme.inputHover:control.hovered?theme.hover:"transparent"):
            control.down?theme.border:control.hovered?theme.inputHover:theme.input
        border.color:control.activeFocus?theme.accentText:control.tone==="secondary"?theme.border:"transparent"
        border.width:control.activeFocus?2:1
    }
    Accessible.name:text
}
