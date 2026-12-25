// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import "fan.mjs" as Fan
import "modules.mjs" as Modules
ColumnLayout {
    id:panel
    UiTheme { id:theme }
    required property var backend
    signal navigate(string page)
    ModuleStatus { id:moduleStatus;backend:panel.backend;owner:"fan";tick:panel.tick }
    property var fanState:backend.state("fan_get_state")
    property var settings:fanState.settings || {}
    property var limits:fanState.limits || {}
    property string scope:"global"
    property var draft:[]
    property int revision:-1
    property string baseCurve:""
    property var sentCurves:[]  // since the last load: each may be saved although the fan refused it
    property bool dirty:false
    property bool opened:false  // the first current state chooses the curve; later ones never do
    readonly property bool editing:dirty
    readonly property bool scopeAvailable:availableScope()
    readonly property bool hasOwnCurve:scope!=="global" && scopeAvailable && !!settings.presets?.[scope]
    property int speedStep:100
    property string unit:settings.display_unit || "rpm"
    property real tick:backend.now()
    property var readings:fanState.readings || {}
    property bool fresh:moduleStatus.ready && tick>=0 && Fan.readingFresh(readings,backend.age("fan_get_state"))
    property bool editable:moduleStatus.ready && tick>=0 && backend.age("fan_get_state")<5 && backend.connected && !backend.state("get_version").blocked && !!backend.state("get_version").modules?.fan?.ready && !!fanState.supported && !backend.busy
    readonly property bool starting:!!Fan.fanStatus(fanState).starting
    readonly property var status:Fan.fanStatus(fanState,stuck?Fan.STARTING_STUCK_MS:0)
    // "Starting your curve…" turns into a retry hint once it lasts 30 s.
    // Re-evaluated only when `starting` flips, so it also covers a page opened mid-start.
    readonly property real startingSince:starting?backend.now():-1
    readonly property bool stuck:starting && startingSince>=0 && tick-startingSince>=Fan.STARTING_STUCK_MS/1000
    property var scopes: {
        let values=[{id:"global",label:"Global curve"}];
        if(settings.assign_tdp_presets) for(const name of fanState.presets || []) values.push({id:name,label:Fan.curveName(name)+" TDP"});
        return values;
    }
    spacing:theme.gap
    function clone(points) { return (points || []).map(p=>[p[0],p[1]]); }
    function availableScope() { return scope==="global" || !!settings.assign_tdp_presets && (fanState.presets || []).includes(scope); }
    function load() {
        if (dirty) {
            // The draft stays saveable while nothing changed its curve (a switch here, a fault that turned the fan off).
            // One that is what is saved now needs no saving: a curve can be saved although the fan refused it.
            const saved=savedCurve();
            const known=[baseCurve,...sentCurves],seen=known.indexOf(saved);
            if(seen>=0) {
                revision=Number(settings.revision ?? -1);
                // the ones from before it are over: put back elsewhere, they are a change
                baseCurve=saved; sentCurves=known.slice(seen+1);
            }
            if(saved!==JSON.stringify(draft)) return;
            dirty=false;
        }
        if(!opened && settings.revision!==undefined && backend.age("fan_get_state")<5) { opened=true; scope=Fan.openingScope(fanState); }
        if(!availableScope()) scope="global";
        draft=clone(scope==="global"?settings.global_curve:settings.presets?.[scope] || settings.global_curve);
        revision=Number(settings.revision ?? -1); baseCurve=savedCurve(); sentCurves=[];
    }
    function switchScope(value) {
        const go=()=>{ opened=true; scope=value; load(); };
        if(dirty)askDiscard("Discard unsaved changes?","Your changes to this curve haven't been applied.",false,go); else go();
    }
    property var pendingAction:null
    function askDiscard(title,text,danger,action) {
        pendingAction=action; discardDialog.title=title; discardDialog.text=text; discardDialog.danger=danger; discardDialog.open();
    }
    // Leaving the page with a draft, with the texts of the Decky panel. False while another question is open.
    function confirmLeave(action) {
        if(discardDialog.visible)return false;
        askDiscard("Discard changes?","Your unsaved curve changes are lost. The saved curves stay.",true,action);
        return true;
    }
    function scopeIndex() { return scopes.findIndex(s=>s.id===scope); }
    readonly property string draftNotice:!dirty?"":[
        Number(settings.revision)!==revision?"Settings changed in Decky or another window. Your draft is preserved; reload before saving.":"",
        !scopeAvailable?"TDP curve assignments changed. Your draft is preserved. Discard it to return to the global curve.":""].filter(Boolean).join("\n")
    function save() { if(availableScope()) { sentCurves=[...sentCurves,JSON.stringify(draft)]; backend.mutate("fan_save_curve",[scope,clone(draft),revision]); } }
    function changeUnit(value) { backend.mutate("fan_save_unit",[value,Number(settings.revision)]); }
    function savedCurve() { return JSON.stringify(scope==="global"?settings.global_curve:settings.presets?.[scope]) || ""; }
    function switchControl(value, takeOver) { backend.mutate("fan_set_enabled",[value,!!takeOver]); }
    function speed(rpm) { return Fan.speedText(rpm,unit,limits.max_rpm); }
    onUnitChanged: speedStep=unit==="percent"?Math.max(1,Math.round(Number(limits.max_rpm || 4800)/100)):100
    onSettingsChanged: { tick=backend.now(); load(); }
    Component.onCompleted:load()
    Connections {
        target:panel.backend
        function onMutationDone(method,result,success) {
            if(success && method==="fan_save_curve") { panel.dirty=false; panel.load(); }
        }
    }
    Timer { interval:500; repeat:true; running:panel.backend.windowActive; onTriggered:panel.tick=panel.backend.now() }
    // Like the other pages: a module that is off shows one card. An unsaved draft keeps the editor open.
    readonly property bool editorShown:moduleStatus.state!=="disabled" || dirty
    UiCard {
        visible:!moduleStatus.ready; Layout.fillWidth:true; Layout.maximumWidth:panel.editorShown?Number.POSITIVE_INFINITY:theme.formWidth
        title:"Fan curve"; icon:"fan"
        trailing:UiBadge { text:moduleStatus.label; tone:["disabled","offline","loading","starting"].includes(moduleStatus.state)?"neutral":"amber" }
        UiModuleNotice { Layout.fillWidth:true;status:moduleStatus;onManageRequested:panel.navigate("modules") }
    }
    Label { textFormat:Text.PlainText; text:moduleStatus.ready && typeof backend.moduleError==="function"?backend.moduleError("fan"):"";visible:text.length>0;color:theme.warning;wrapMode:Text.WordWrap;Layout.fillWidth:true }
    readonly property bool betaShown:!!fanState.beta
    readonly property bool takeOverShown:Fan.canTakeOver(fanState)
    RowLayout { objectName:"fanBeta"; visible:panel.betaShown; Layout.fillWidth:true; spacing:12
        UiBadge { text:"Beta"; tone:"amber"; Layout.alignment:Qt.AlignTop }
        Label { objectName:"fanBetaText"; textFormat:Text.PlainText; text:Modules.FAN_BETA_TEXT; color:theme.muted; wrapMode:Text.WordWrap; Layout.fillWidth:true }
    }
    UiCard {
        visible:panel.editorShown; Layout.fillWidth:true
        RowLayout {
            Layout.fillWidth:true; spacing:14
            UiMetric { Layout.fillWidth:true; Layout.preferredWidth:1; label:"APU temperature"; value:panel.fresh && tick>=0?Number(readings.apu_temperature).toFixed(1)+" °C":"—"; note:"Hotter of CPU and GPU" }
            UiMetric { Layout.fillWidth:true; Layout.preferredWidth:1; label:"Fan speed"; value:panel.fresh && tick>=0?panel.speed(readings.rpm):"—" }
            ColumnLayout {
                Layout.fillWidth:true; Layout.preferredWidth:1; Layout.alignment:Qt.AlignTop; spacing:4
                Label { textFormat:Text.PlainText; text:"Status"; color:theme.muted; font.pixelSize:theme.fontSmall }
                Label { objectName:"fanStatus"; textFormat:Text.PlainText; text:moduleStatus.ready && tick>=0 && backend.age("fan_get_state")<5?panel.status.headline:"Reading fan…"; color:theme.text; font.pixelSize:18; font.weight:Font.DemiBold; wrapMode:Text.WordWrap; Layout.fillWidth:true; Layout.topMargin:6 }
            }
        }
        UiField {
            Layout.fillWidth:true; divided:true; label:"Enable Fan Control"; kind:"toggle"; value:settings.enabled
            // Ownership blocks only turning ON; resuming or stale readings must never block turning OFF.
            // Turning on waits for a saved curve; nothing ever blocks turning off.
            enabled:settings.enabled?backend.connected && !backend.busy:panel.editable && !fanState.ownership?.blocked && !panel.dirty && !fanState.needs_curve_review
            note:!moduleStatus.ready?moduleStatus.message:!settings.enabled && Fan.curveFirst(panel.dirty,fanState.needs_curve_review) || panel.status.detail
            onEdited: function(value) { panel.switchControl(value); }
        }
        UiButton { objectName:"fanTakeOver"; text:"Take over fan control"; visible:panel.takeOverShown
            enabled:panel.editable && !panel.dirty && !fanState.needs_curve_review; onClicked:panel.switchControl(true,true) }
        Label { textFormat:Text.PlainText; text:Fan.TAKE_OVER_NOTE; visible:panel.takeOverShown; color:theme.muted
            font.pixelSize:theme.fontTiny; wrapMode:Text.WordWrap; Layout.fillWidth:true }
        UiField { Layout.fillWidth:true; divided:true; label:"Assign curves to TDP presets"; kind:"toggle"; value:settings.assign_tdp_presets; enabled:panel.editable && !panel.dirty && !fanState.needs_curve_review
            note:Fan.assignmentNote(panel.dirty,fanState.needs_curve_review)
            onEdited:function(value) { backend.mutate("fan_save_assignment_mode",[value,Number(settings.revision)]); } }
    }
    UiCard {
        visible:panel.editorShown; Layout.fillWidth:true
        GridLayout {
            id:curveToolbar
            // A narrow window moves the starting curves to their own row.
            readonly property bool narrow:panel.width<780
            Layout.fillWidth:true; columnSpacing:12; rowSpacing:12
            ColumnLayout {
                Layout.row:0; Layout.column:0; Layout.fillWidth:true; Layout.minimumWidth:0; spacing:6
                Label { textFormat:Text.PlainText; text:"Curve"; color:theme.muted; font.pixelSize:theme.fontSmall }
                UiComboBox { objectName:"fanScope"; Layout.fillWidth:true; Layout.minimumWidth:0; model:panel.scopes; textRole:"label"; valueRole:"id"; currentIndex:panel.scopeIndex()
                    // The list keeps naming the curve being edited while the discard question is open or was refused.
                    onActivated: { panel.switchScope(currentValue); currentIndex=Qt.binding(panel.scopeIndex); }
                    enabled:panel.editable; Accessible.name:"Curve" }
            }
            ColumnLayout {
                Layout.row:curveToolbar.narrow?1:0; Layout.column:curveToolbar.narrow?0:1; Layout.columnSpan:curveToolbar.narrow?2:1
                Layout.fillWidth:true; Layout.minimumWidth:0; spacing:6
                Label { textFormat:Text.PlainText; text:"Starting curve"; color:theme.muted; font.pixelSize:theme.fontSmall }
                Flow {
                    objectName:"fanTemplate"; Layout.fillWidth:true; spacing:8
                    Repeater {
                        model:["silent","balanced","aggressive"]
                        delegate:UiButton {
                            required property string modelData
                            objectName:"template_"+modelData; text:Fan.curveName(modelData); enabled:panel.editable && !!fanState.templates?.[modelData]
                            onClicked: { panel.draft=panel.clone(fanState.templates[modelData]); panel.dirty=true; }
                        }
                    }
                }
            }
            UiButton { text:"Full screen editor"; Layout.row:0; Layout.column:curveToolbar.narrow?1:2; Layout.alignment:Qt.AlignRight|Qt.AlignBottom; onClicked:fullscreen.showFullScreen(); enabled:moduleStatus.ready && panel.draft.length===8 }
        }
        CurveGraph {
            id:graph; Layout.fillWidth:true; Layout.preferredHeight:290
            curve:panel.draft; maximum:Number(limits.max_rpm || 4800); minimumRunning:Number(limits.min_rpm || 1500); lastMinimum:Number(limits.last_min_rpm || 2000)
            speedStep:panel.speedStep; unit:panel.unit; writable:panel.editable
            liveValid:panel.fresh && tick>=0; liveTemperature:Number(readings.apu_temperature || 0); liveRpm:Number(readings.rpm || 0)
            onEdited:function(points) { panel.draft=points; panel.dirty=true; }
        }
        RowLayout {
            Layout.fillWidth:true; spacing:16
            Label { textFormat:Text.PlainText; text:"0 stops the fan. Running range: "+panel.speed(limits.min_rpm || 1500)+" to "+panel.speed(limits.max_rpm || 4800)+"."; color:theme.muted; font.pixelSize:theme.fontSmall; wrapMode:Text.WordWrap; Layout.fillWidth:true }
            Label { textFormat:Text.PlainText; text:"Speed unit"; color:theme.muted; font.pixelSize:theme.fontSmall }
            UiOptions { objectName:"fanUnits"; choices:[{id:"rpm",label:"RPM"},{id:"percent",label:"Percent"}]; value:panel.unit; enabled:panel.editable; onSelected:function(value){panel.changeUnit(value);} Accessible.name:"Speed unit" }
        }
        RowLayout {
            Layout.fillWidth:true; spacing:16
            Label { textFormat:Text.PlainText; text:graph.flattenNote; color:theme.muted; font.pixelSize:theme.fontSmall; wrapMode:Text.WordWrap; Layout.fillWidth:true }
            UiButton { objectName:"fanSameSpeed"; text:Fan.SAME_SPEED; enabled:panel.editable && panel.draft.length>0; onClicked:graph.flatten() }
        }
        Label { textFormat:Text.PlainText; visible:text.length>0; text:panel.draftNotice; color:theme.warning; wrapMode:Text.WordWrap; Layout.fillWidth:true }
        Flow {
            objectName:"fanEdits"; Layout.fillWidth:true; spacing:10
            Layout.minimumHeight:theme.target // the row keeps its place, so the page never jumps when its buttons come and go
            // First, as it stays while the others come and go.
            UiButton { objectName:"fanUseGlobal"; text:"Use global curve for "+Fan.curveName(panel.scope); visible:panel.hasOwnCurve; enabled:panel.editable && !panel.dirty; onClicked:backend.mutate("fan_save_curve",[panel.scope,null,Number(settings.revision)]) }
            // An unchanged curve can still be saved to confirm a review or to give an inheriting preset its own curve.
            UiButton { objectName:"fanSave"; text:Fan.saveLabel(panel.scope); tone:"primary"
                visible:panel.dirty || !!fanState.needs_curve_review || panel.scope!=="global" && !panel.hasOwnCurve
                enabled:panel.editable && panel.scopeAvailable && Number(settings.revision)===panel.revision; onClicked:panel.save() }
            UiButton { objectName:"fanDiscard"; text:"Discard changes"; visible:panel.dirty; enabled:!backend.busy; onClicked: { panel.dirty=false; panel.load(); } }
            Label { textFormat:Text.PlainText; visible:panel.dirty; text:"Unsaved changes"; color:theme.warning; height:theme.target; verticalAlignment:Text.AlignVCenter; font.pixelSize:theme.fontSmall }
        }
    }
    UiConfirm { id:discardDialog; objectName:"fanDiscardDialog"; parent:fullscreen.visible?fullscreen.contentItem:panel; okText:"Discard"
        onAccepted: { panel.dirty=false; panel.pendingAction(); } }
    ApplicationWindow {
        objectName:"fanFullscreen"
        id:fullscreen; title:"Fan curve editor"; width:1120; height:780; minimumWidth:800; minimumHeight:600; color:theme.background
        palette { window:theme.background; windowText:theme.text; base:theme.sidebar; text:theme.text;
            button:theme.input; buttonText:theme.text; highlight:theme.accent; highlightedText:"#ffffff";
            light:theme.border; mid:theme.border; dark:theme.sidebar; placeholderText:theme.muted }
        font.pixelSize:theme.font
        modality:Qt.ApplicationModal; transientParent:panel.Window.window
        ColumnLayout {
            anchors { fill:parent; margins:28 } spacing:20
            RowLayout {
                Layout.fillWidth:true
                Label { textFormat:Text.PlainText; text:"Fan curve editor"; color:theme.text; font.pixelSize:24; font.weight:Font.DemiBold; Layout.fillWidth:true; Layout.minimumWidth:0; wrapMode:Text.WordWrap }
                UiComboBox { objectName:"editorScope"; model:panel.scopes; textRole:"label"; valueRole:"id"; currentIndex:panel.scopeIndex()
                    // The list keeps naming the curve being edited while the discard question is open or was refused.
                    onActivated: { panel.switchScope(currentValue); currentIndex=Qt.binding(panel.scopeIndex); } }
                UiButton { text:"Back to Fan Control"; onClicked:fullscreen.close() }
            }
            CurveGraph {
                id:editorGraph
                Layout.fillWidth:true; Layout.fillHeight:true; curve:panel.draft; maximum:Number(limits.max_rpm || 4800); minimumRunning:Number(limits.min_rpm || 1500); lastMinimum:Number(limits.last_min_rpm || 2000)
                unit:panel.unit; speedStep:panel.speedStep; writable:panel.editable
                liveValid:panel.fresh && tick>=0; liveTemperature:Number(readings.apu_temperature || 0); liveRpm:Number(readings.rpm || 0)
                onEdited:function(points) { panel.draft=points; panel.dirty=true; }
            }
            Label { textFormat:Text.PlainText; text:"Drag a point, or select it and use the buttons. The 100°C point can't go below "+panel.speed(limits.last_min_rpm || 2000)+"."; color:theme.muted; font.pixelSize:theme.fontSmall; Layout.fillWidth:true; wrapMode:Text.WordWrap }
            Label { objectName:"editorNotice"; textFormat:Text.PlainText; visible:text.length>0; text:backend.error || panel.draftNotice; color:theme.warning; wrapMode:Text.WordWrap; Layout.fillWidth:true }
            // Touch first: every edit the keyboard can do has a 48 px button.
            Flow {
                objectName:"fanEditorBar"; Layout.fillWidth:true; spacing:10
                readonly property bool movable:panel.editable && editorGraph.selected<editorGraph.curve.length-1
                UiButton { objectName:"editorPrevious"; text:"◀ Point"; enabled:editorGraph.selected>0; onClicked:editorGraph.selected=Math.max(0,editorGraph.selected-1) }
                UiButton { objectName:"editorNext"; text:"Point ▶"; enabled:editorGraph.selected<editorGraph.curve.length-1; onClicked:editorGraph.selected=Math.min(editorGraph.curve.length-1,editorGraph.selected+1) }
                Item { width:12; height:1 }
                UiButton { objectName:"editorCooler"; text:"− °C"; enabled:parent.movable; onClicked:editorGraph.nudge(-1,0) }
                UiButton { objectName:"editorWarmer"; text:"+ °C"; enabled:parent.movable; onClicked:editorGraph.nudge(1,0) }
                Item { width:12; height:1 }
                UiButton { objectName:"editorSlower"; text:"− speed"; enabled:panel.editable; onClicked:editorGraph.nudge(0,-1) }
                UiButton { objectName:"editorFaster"; text:"+ speed"; enabled:panel.editable; onClicked:editorGraph.nudge(0,1) }
                Item { width:12; height:1 }
                UiButton { objectName:"editorSameSpeed"; text:Fan.SAME_SPEED; enabled:panel.editable; onClicked:editorGraph.flatten() }
                Item { width:12; height:1 }
                Row { spacing:8 // the step label wraps together with its choice
                Label { textFormat:Text.PlainText; text:"Speed edit step"; color:theme.muted; height:theme.target; verticalAlignment:Text.AlignVCenter }
                UiComboBox {
                    objectName:"editorStep"; Accessible.name:"Speed edit step"
                    width:150
                    model:panel.unit==="percent"?["1%","2%","5%","10%"]:["1 RPM","10 RPM","50 RPM","100 RPM","200 RPM","500 RPM"]
                    currentIndex:panel.unit==="percent"?[1,2,5,10].findIndex(p=>Math.max(1,Math.round(p*Number(limits.max_rpm || 4800)/100))===panel.speedStep):[1,10,50,100,200,500].indexOf(panel.speedStep)
                    onActivated:panel.speedStep=panel.unit==="percent"?Math.max(1,Math.round([1,2,5,10][currentIndex]*Number(limits.max_rpm || 4800)/100)):[1,10,50,100,200,500][currentIndex]
                }
                }
            }
            RowLayout { Layout.fillWidth:true; Layout.minimumHeight:theme.target; spacing:10 // kept, so the chart stays put
                Label { textFormat:Text.PlainText; visible:panel.dirty; text:"Unsaved changes"; color:theme.warning; font.pixelSize:theme.fontSmall; Layout.fillWidth:true }
                Item { visible:!panel.dirty; Layout.fillWidth:true }
                UiButton { objectName:"editorDiscard"; text:"Discard changes"; visible:panel.dirty; enabled:!backend.busy; onClicked: { panel.dirty=false; panel.load(); } }
                UiButton { objectName:"editorSave"; text:Fan.saveLabel(panel.scope); tone:"primary"; visible:panel.dirty; enabled:panel.editable && panel.scopeAvailable && Number(settings.revision)===panel.revision; onClicked:panel.save() }
            }
        }
    }
}
