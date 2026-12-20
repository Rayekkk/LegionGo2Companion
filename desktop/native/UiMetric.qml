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
    Layout.alignment:Qt.AlignTop // labels and values of neighbours line up, with or without a note
    spacing:4
    Label { textFormat:Text.PlainText; text:metric.label; color:theme.muted; font.pixelSize:theme.fontSmall; Layout.fillWidth:true; elide:Text.ElideRight }
    Label { textFormat:Text.PlainText; text:metric.value; color:theme.text; font.pixelSize:26; font.weight:Font.DemiBold; Layout.fillWidth:true; elide:Text.ElideRight }
    Label { textFormat:Text.PlainText; text:metric.note; visible:text.length>0; color:theme.faint; font.pixelSize:theme.fontTiny; Layout.fillWidth:true; wrapMode:Text.WordWrap }
}
