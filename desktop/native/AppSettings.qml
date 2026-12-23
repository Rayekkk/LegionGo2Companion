// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
// The "Desktop app" and "Diagnostics" cards of the About page.
ColumnLayout {
    required property var host
    signal viewLogs()
    UiTheme { id:theme }
    spacing:theme.gap
    UiCard {
        Layout.fillWidth:true; title:"Desktop app"; icon:"settings"
        UiField { Layout.fillWidth:true;label:"Show tray icon";kind:"toggle";value:host.trayEnabled;enabled:host.desktopMode;onEdited:function(value){host.trayEnabled=value;} }
        UiField { Layout.fillWidth:true;label:"Close window to tray";kind:"toggle";divided:true;value:host.closeToTray;enabled:host.desktopMode && host.trayEnabled && host.trayAvailable;onEdited:function(value){host.closeToTray=value;} }
        Label { textFormat:Text.PlainText; Layout.fillWidth:true;wrapMode:Text.WordWrap;color:theme.muted;font.pixelSize:theme.fontSmall;text:!host.desktopMode?"Tray integration is available in Desktop Mode."
            :!host.trayAvailable?"No system tray is available in this session. Closing the window quits the app."
            :host.trayEnabled?"Companion starts in the tray when Desktop Mode starts. The tray menu can show the window or quit the app."
            :"Without the tray icon Companion does not start with Desktop Mode, and closing the window quits the app." }
    }
    UiCard {
        Layout.fillWidth:true; title:"Diagnostics"; icon:"logs"
        RowLayout { Layout.fillWidth:true; spacing:16
            ColumnLayout { Layout.fillWidth:true; Layout.minimumWidth:0; spacing:2
                Label { textFormat:Text.PlainText; text:"Logs"; color:theme.text; font.pixelSize:theme.font }
                Label { textFormat:Text.PlainText; Layout.fillWidth:true;wrapMode:Text.WordWrap;color:theme.muted;font.pixelSize:theme.fontSmall;text:"Recent events from Companion and its background workers." }
            }
            UiButton { objectName:"viewLogs";text:"View logs";Layout.minimumWidth:120;onClicked:viewLogs() }
        }
    }
}
