// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
// The one confirmation dialog: same titles, texts and OK labels as the Decky panel.
Dialog {
    id:dialog
    property string text:""
    property string okText:"OK"
    property bool danger:false
    UiTheme { id:theme }
    modal:true; standardButtons:Dialog.Ok|Dialog.Cancel
    anchors.centerIn:Overlay.overlay
    width:520 // the window is never narrower than 980 px
    padding:24; topPadding:10
    font.pixelSize:theme.font
    onAboutToShow: {
        const ok=standardButton(Dialog.Ok);
        if(ok) { ok.text=okText; ok.tone=danger?"danger":"primary"; }
    }
    Overlay.modal:Rectangle { color:"#a0000000" }
    background:Rectangle { radius:theme.cardRadius; color:theme.card; border.color:theme.border }
    header:Label { textFormat:Text.PlainText; text:dialog.title; visible:text.length>0; wrapMode:Text.WordWrap; color:theme.text; font.pixelSize:20; font.weight:Font.DemiBold; leftPadding:24; rightPadding:24; topPadding:22 }
    contentItem:Label { textFormat:Text.PlainText; text:dialog.text; wrapMode:Text.WordWrap; color:theme.muted; font.pixelSize:theme.font }
    footer:DialogButtonBox {
        alignment:Qt.AlignRight; spacing:10
        padding:24; topPadding:0
        background:null
        delegate:UiButton {}
    }
}
