// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
ColumnLayout {
    id:metric
    property string label:""
    property string value:"—"
    property string note:""
    UiTheme { id:theme }
    spacing:7
    Label { textFormat:Text.PlainText; text:metric.label; color:theme.muted; font.pixelSize:14; Layout.fillWidth:true; elide:Text.ElideRight }
    Label { textFormat:Text.PlainText; text:metric.value; color:theme.text; font.pixelSize:25; font.weight:Font.DemiBold; Layout.fillWidth:true; elide:Text.ElideRight }
    Label { textFormat:Text.PlainText; text:metric.note; visible:text.length>0; color:theme.faint; font.pixelSize:13; Layout.fillWidth:true; elide:Text.ElideRight }
}
