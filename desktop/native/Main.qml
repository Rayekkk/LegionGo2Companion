// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import "modules.mjs" as Modules
ApplicationWindow {
    id:window
    objectName:"companionWindow"
    width:1340; height:940; minimumWidth:980; minimumHeight:680
    visible:true; title:"Legion Go Companion"
    UiTheme { id:theme }
    color:theme.background
    property string page:"overview"
    property var pages:[
        {id:"overview",label:"Overview"},{id:"tdp",label:"TDP"},{id:"fan",label:"Fan Control"},
        {id:"controller",label:"Controllers"},{id:"rgb",label:"Lighting"},{id:"battery",label:"Battery"},{id:"display",label:"Display"},
        {id:"wifi",label:"Wi-Fi"},{id:"modules",label:"Modules"},{id:"about",label:"About"}]
    // A page whose modules do not apply to this console is hidden (Controllers also holds controller firmware).
    function pageShown(id) {
        const gate=bridgeModel.state("get_version"),shown=name=>Modules.moduleShown(gate?.modules?.[name]);
        // Until the first answer says which modules apply, only the pages that always apply are listed.
        if(!gate?.modules || Modules.consoleDetecting(gate.modules))return ["controller","tdp","fan","rgb","battery","display","wifi"].indexOf(id)<0;
        return id==="controller"?["vibration","remap","controller"].some(shown) || gate?.device?.firmware!==false:
            ["tdp","fan","rgb","battery","display","wifi"].indexOf(id)<0 || shown(id);
    }
    property bool closing:false
    // An unsaved draft on the open page; a plugin update waits for it instead of restarting the app.
    readonly property bool editing:!!pageLoader.item && !!pageLoader.item.editing
    // Every page change goes through here: an unsaved draft is dropped only after the page's own question.
    // True when that question opened; "Cancel" keeps the page and the draft.
    function openPage(id) {
        if(id===page)return false;
        if(editing)return pageLoader.item.confirmLeave(()=>{window.page=id;});
        page=id;return false;
    }
    // The open page stopped applying to this console: asked once, not on every status read.
    property bool goneAsked:false
    function leaveGonePage() {
        if(pageShown(page))goneAsked=false;
        else if(!goneAsked || !editing)goneAsked=openPage("overview");
    }
    onPageChanged:Qt.callLater(function(){scroll.contentItem.contentY=0;})
    // Not through close(): a window that was never shown (started in the tray) gets no closing event.
    function quitApp() { if(closing)return;closing=true; bridgeModel.shutdown(); exitTimer.start(); quitWhenSent(); }
    // Quitting asks about an unsaved draft first. A removed plugin cannot save one, and the end of the session never waits.
    function askQuit(ending) {
        if(!editing || !appHost.installed || ending)return false;
        appHost.showWindow(); // also when another window covers it
        pageLoader.item.confirmLeave(quitApp);return true;
    }
    function leaveApp() { if(!askQuit(editing && appHost.sessionEnding()))quitApp(); }
    // An update's restart and an uninstall (quitRequested) do not ask.
    Connections { target:appHost;function onQuitRequested(){window.quitApp();} function onQuitAsked(){window.leaveApp();} }
    Connections { target:bridgeModel;function onChanged(method){if(method==="get_version")window.leaveGonePage();if(method==="desktop_context")appHost.setContext(bridgeModel.connected && bridgeModel.age(method)<8,!!bridgeModel.state(method).gamescope);} }
    Connections { target:appHost;function onChanged(){if(!appHost.installed){bridgeModel.connected=false;rpc.cancelReads();}} }
    property alias backendProblem:bridgeModel.error
    palette { window:theme.background; windowText:theme.text; base:theme.input; text:theme.text;
        button:theme.input; buttonText:theme.text; highlight:theme.accent; highlightedText:"#ffffff";
        light:theme.border; mid:theme.border; dark:theme.accentText; placeholderText:theme.muted }
    font.pixelSize:theme.font
    Backend { id:bridgeModel; transport:rpc;host:appHost; page:window.page; windowActive:window.visible && window.visibility!==Window.Minimized && !window.closing }
    onClosing:function(event) {
        if(!closing && (editing || appHost.closeToTray)) {
            const ending=appHost.sessionEnding();
            if(!ending && appHost.closeToTray && appHost.hideWindow() || askQuit(ending)){event.accepted=false;return;}
        }
        if(!closing) { event.accepted=false; quitApp(); }
    }
    // Quit once the cleanup requests are answered; 1.5 s is the upper bound.
    function quitWhenSent() { if(closing && rpc.pending===0)Qt.quit(); }
    Connections { target:rpc; function onPendingChanged(){window.quitWhenSent();} }
    Timer { id:exitTimer; interval:1500; onTriggered:Qt.quit() }
    RowLayout {
        anchors.fill:parent; spacing:0
        Rectangle {
            Layout.preferredWidth:240; Layout.fillHeight:true; color:theme.sidebar
            Rectangle { anchors.right:parent.right; width:1; height:parent.height; color:theme.divider }
            ColumnLayout {
                anchors { fill:parent; leftMargin:18; rightMargin:18; topMargin:window.height<760?20:28; bottomMargin:22 } spacing:8
                RowLayout { spacing:12; Layout.leftMargin:6; Layout.bottomMargin:20
                    Rectangle { width:42; height:42; radius:12; color:theme.selected
                        UiIcon { anchors.centerIn:parent; width:32; height:32; name:"handheld"; color:theme.brand }
                    }
                    ColumnLayout { spacing:0
                        Label { textFormat:Text.PlainText; text:"Legion Go"; font.weight:Font.DemiBold; font.pixelSize:17; color:theme.text }
                        Label { textFormat:Text.PlainText; text:"Companion"; color:theme.muted; font.pixelSize:theme.fontTiny }
                    }
                }
                ScrollView {
                    id:sidebarScroll
                    Layout.fillWidth:true; Layout.fillHeight:true; Layout.minimumHeight:0; clip:true
                    contentWidth:availableWidth
                    ScrollBar.horizontal.policy:ScrollBar.AlwaysOff
                    ColumnLayout {
                        width:sidebarScroll.availableWidth; spacing:5
                        Repeater {
                            model:window.pages
                            delegate:UiButton {
                                id:nav; objectName:"nav_"+modelData.id
                                required property var modelData
                                Layout.fillWidth:true; Layout.preferredHeight:theme.target
                                Layout.topMargin:modelData.id==="modules"?(window.height<760?12:20):0
                                visible:window.pageShown(modelData.id)
                                checked:window.page===modelData.id; checkable:true
                                Accessible.name:modelData.label
                                // A click toggles the button itself; the menu keeps marking the open page.
                                onClicked: { window.openPage(modelData.id); checked=Qt.binding(()=>window.page===nav.modelData.id); }
                                onActiveFocusChanged: {
                                    if(!activeFocus)return;
                                    const viewport=sidebarScroll.contentItem;
                                    if(y<viewport.contentY)viewport.contentY=y;
                                    else if(y+height>viewport.contentY+viewport.height)viewport.contentY=y+height-viewport.height;
                                }
                                contentItem:RowLayout { spacing:12
                                    UiIcon { name:nav.modelData.id; color:nav.checked?theme.accentText:theme.muted; Layout.preferredWidth:20; Layout.preferredHeight:20 }
                                    Label { textFormat:Text.PlainText; text:nav.modelData.label; color:nav.checked?theme.text:theme.muted; font.pixelSize:theme.font; font.weight:nav.checked?Font.DemiBold:Font.Normal; Layout.fillWidth:true }
                                }
                                background:Rectangle { radius:theme.radius; color:nav.checked?theme.selected:nav.hovered?theme.hover:"transparent"; border.color:nav.activeFocus?theme.accentText:"transparent"; border.width:nav.activeFocus?2:1
                                    Rectangle { visible:nav.checked; width:3; height:20; radius:2; color:theme.brand; anchors { left:parent.left; leftMargin:4; verticalCenter:parent.verticalCenter } }
                                }
                            }
                        }
                    }
                }
                Rectangle { Layout.fillWidth:true; implicitHeight:1; color:theme.divider; Layout.bottomMargin:10 }
                RowLayout { Layout.leftMargin:9; spacing:10
                    Rectangle { width:8; height:8; radius:4; color:bridgeModel.connected?theme.success:theme.warning }
                    Label { textFormat:Text.PlainText; text:!appHost.installed?"Plugin removed":bridgeModel.connected?"Connected to Decky":"Decky unavailable"; color:theme.muted; font.pixelSize:theme.fontTiny }
                }
            }
        }
        ColumnLayout {
            Layout.fillWidth:true; Layout.fillHeight:true; Layout.margins:window.width<1100?20:28; spacing:22
            RowLayout {
                Layout.fillWidth:true; Layout.maximumWidth:theme.contentWidth
                Label { textFormat:Text.PlainText; text:window.page==="logs"?"Logs":window.pages.find(p=>p.id===window.page)?.label || "Companion"; color:theme.text; font.pixelSize:28; font.weight:Font.DemiBold; Layout.minimumWidth:0; elide:Text.ElideRight }
                Item { Layout.fillWidth:true }
                BusyIndicator { running:bridgeModel.busy; visible:running; Layout.preferredWidth:26; Layout.preferredHeight:26 }
            }
            UiCard {
                visible:!bridgeModel.connected || !appHost.installed;Layout.fillWidth:true;Layout.maximumWidth:theme.contentWidth;spacing:10
                Label { textFormat:Text.PlainText; text:!appHost.installed?"Companion has been uninstalled":"Companion is disconnected";color:theme.text;font.pixelSize:18;font.weight:Font.DemiBold }
                Label { textFormat:Text.PlainText; Layout.fillWidth:true;wrapMode:Text.WordWrap;color:theme.muted;text:!appHost.installed?"The desktop app can no longer control the device. Reinstall Companion in Decky to use it again.":appHost.serviceState==="active"?"Decky is running, but Companion is not responding. Check whether the plugin is enabled. Saved drafts remain in this window.":"Controls are paused. Reconnect when Decky and Companion are running. Saved drafts remain in this window." }
                RowLayout { Layout.topMargin:4; spacing:10
                    UiButton { text:"Reconnect";visible:appHost.installed;enabled:!bridgeModel.busy;onClicked:{bridgeModel.refreshNow();appHost.inspectService();} }
                    UiButton { text:"Check Decky";visible:appHost.installed;enabled:!appHost.serviceBusy;onClicked:appHost.inspectService() }
                    UiButton { text:"Start Decky";visible:appHost.canStartService;onClicked:startDecky.open() }
                    UiButton { text:"Quit app";onClicked:window.leaveApp() }
                }
                Label { textFormat:Text.PlainText; text:appHost.serviceError;visible:text.length>0;color:theme.warning;wrapMode:Text.WordWrap;Layout.fillWidth:true }
            }
            Rectangle {
                visible:bridgeModel.error.length>0 || !!bridgeModel.state("get_version").blocked
                Layout.fillWidth:true; Layout.maximumWidth:theme.contentWidth; implicitHeight:Math.max(message.implicitHeight,retry.implicitHeight)+28; color:theme.tint(theme.warning,0.10); border.color:theme.tint(theme.warning,0.35); radius:theme.cardRadius
                RowLayout {
                    anchors { fill:parent; margins:14; leftMargin:20 } spacing:14
                    Label { textFormat:Text.PlainText; id:message; Layout.fillWidth:true; wrapMode:Text.WordWrap; color:theme.warning; text:bridgeModel.error || bridgeModel.state("get_version").message || "Controls are unavailable. Check the enabled modules and conflicting plugins." }
                    UiButton { id:retry; objectName:"bannerRetry"; text:"Try again"; enabled:!bridgeModel.busy; onClicked:bridgeModel.refreshNow() }
                }
            }
            Rectangle {
                objectName:"updateBanner"; visible:appHost.updateWaiting
                Layout.fillWidth:true; Layout.maximumWidth:theme.contentWidth; implicitHeight:Math.max(updateMessage.implicitHeight,restart.implicitHeight)+28; color:theme.tint(theme.accent,0.16); border.color:theme.tint(theme.accent,0.5); radius:theme.cardRadius
                RowLayout {
                    anchors { fill:parent; margins:14; leftMargin:20 } spacing:14
                    Label { textFormat:Text.PlainText; id:updateMessage; Layout.fillWidth:true; wrapMode:Text.WordWrap; color:theme.text
                        text:"Companion was updated. This app restarts with the new version when you save or discard your changes." }
                    UiButton { id:restart; text:"Restart now"; onClicked:appHost.restartNow() }
                }
            }
            ScrollView {
                id:scroll
                Layout.fillWidth:true; Layout.fillHeight:true; clip:true
                contentWidth:availableWidth; ScrollBar.horizontal.policy:ScrollBar.AlwaysOff
                Loader { id:pageLoader; width:Math.min(scroll.availableWidth,theme.contentWidth); sourceComponent:window.page==="overview"?dashboard:window.page==="fan"?fan:window.page==="about"?about:window.page==="logs"?logBrowser:module }
            }
        }
    }
    Component { id:dashboard; OverviewPage { backend:bridgeModel; onNavigate:function(page) { window.openPage(page); } } }
    Component { id:fan; FanPage { backend:bridgeModel;onNavigate:function(page){window.openPage(page);} } }
    Component { id:module; ModulePage { backend:bridgeModel; page:window.page;onNavigate:function(page){window.openPage(page);} } }
    // About: Companion version and updates, then this app's own settings and diagnostics.
    Component { id:about; GridLayout { columns:width>=theme.twoColumns?2:1; columnSpacing:theme.gap; rowSpacing:theme.gap
        ModulePage { Layout.fillWidth:true; Layout.preferredWidth:1; Layout.alignment:Qt.AlignTop; backend:bridgeModel; page:"about" }
        AppSettings { Layout.fillWidth:true; Layout.preferredWidth:1; Layout.alignment:Qt.AlignTop; host:appHost; onViewLogs:window.openPage("logs") }
    } }
    Component { id:logBrowser; ColumnLayout { spacing:12
        UiButton { objectName:"logsBack"; text:"‹ About"; onClicked:window.openPage("about") }
        LogsPage { Layout.fillWidth:true; viewer:logViewer; backend:bridgeModel }
    } }
    Connections { target:bridgeModel;function onConnectedChanged(){if(!bridgeModel.connected)appHost.inspectService();} }
    UiConfirm { id:startDecky; title:"Start Decky?"; okText:"Start Decky"
        text:"SteamOS may ask for authorization. This starts the stopped Decky service; settings are preserved."
        onAccepted:appHost.startService()
    }
}
