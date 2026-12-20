// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
RowLayout {
    id:notice
    required property var status
    signal manageRequested()
    UiTheme { id:theme }
    visible:!status.ready
    spacing:12
    Label { textFormat:Text.PlainText; text:notice.status.message;color:notice.status.state==="disabled" || notice.status.state==="starting"?theme.muted:theme.warning;wrapMode:Text.WordWrap;Layout.fillWidth:true;font.pixelSize:theme.fontSmall }
    UiButton { text:"Open Modules";visible:notice.status.fresh && notice.status.state!=="blocked" && notice.status.state!=="maintenance";onClicked:notice.manageRequested() }
}
