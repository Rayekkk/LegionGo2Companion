// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
// Every card: optional header (icon, title, badges at the right), then its rows.
Rectangle {
    id: card
    default property alias content: column.data
    property alias trailing: trailingRow.data
    property string title:""
    property string icon:""
    property int padding:20
    property int spacing:14
    UiTheme { id:theme }
    color:theme.card
    radius:theme.cardRadius
    border.color:theme.divider
    implicitHeight:column.implicitHeight+padding*2
    implicitWidth: 400
    ColumnLayout {
        id:column; anchors { fill:parent; margins:card.padding } spacing:card.spacing
        RowLayout {
            visible:card.title.length>0; Layout.fillWidth:true; Layout.minimumHeight:36; Layout.bottomMargin:2; spacing:12
            Rectangle {
                visible:card.icon.length>0; Layout.preferredWidth:36; Layout.preferredHeight:36; Layout.alignment:Qt.AlignTop
                radius:theme.radius; color:theme.selected
                UiIcon { anchors.centerIn:parent; width:20; height:20; name:card.icon; color:theme.accentText }
            }
            Label { textFormat:Text.PlainText; text:card.title; color:theme.text; font.pixelSize:18; font.weight:Font.DemiBold; Layout.fillWidth:true; Layout.minimumWidth:0; wrapMode:Text.WordWrap }
            Row { id:trailingRow; spacing:8; Layout.alignment:Qt.AlignVCenter }
        }
    }
}
