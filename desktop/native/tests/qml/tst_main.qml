// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtTest
import "../.."
// The whole window; main.cpp provides rpc, appHost and logViewer, here the ids below do.
TestCase {
    name:"MainWindow"; when:windowShown; width:200; height:200
    readonly property var curve:[[0,0],[45,1500],[55,2000],[65,2600],[75,3200],[85,3900],[95,4500],[100,4800]]
    QtObject {
        id:rpc
        property var data:({})
        property int sequence:0
        property int pending:0
        signal finished(int id,string method,var result,string problem)
        function monotonicSeconds() { return Date.now()/1000; }
        function cancelReads() {}
        function call(method) {
            const id=++sequence;
            Qt.callLater(()=>finished(id,method,data[method]===undefined?{}:data[method],""));
            return id;
        }
    }
    QtObject {
        id:appHost
        property bool installed:true
        property bool closeToTray:false
        property bool trayVisible:false
        property bool trayEnabled:false
        property bool trayAvailable:false
        property bool desktopMode:true
        property bool updateWaiting:false
        property bool serviceBusy:false
        property bool canStartService:false
        property string serviceState:"active"
        property string serviceError:""
        property bool ending:false
        property int shown:0
        signal quitRequested()
        signal quitAsked()
        signal changed()
        function setContext() {}
        function sessionEnding() { return ending; }
        function hideWindow() { if(!trayVisible)return false;main.hide();return true; }
        function showWindow() { shown++;main.show(); }
        function inspectService() {}
        function gameName() { return ""; }
    }
    QtObject { id:logViewer }
    Component { id:factory; Main {} }
    property var main
    function gate(fan) {
        const on={enabled:true,ready:true};
        return {blocked:false,version:"3.1.0",modules:{tdp:on,fan:Object.assign({applicable:fan},on),battery:on}};
    }
    function init() {
        appHost.installed=true;appHost.closeToTray=false;appHost.trayVisible=false;appHost.ending=false;appHost.shown=0;
        rpc.pending=1; // a finished cleanup would end the test program
        rpc.data={get_version:gate(true),desktop_context:{app_id:"",gamescope:false},
            get_settings:{spl:15000,sppt:20000,fppt:25000,enabled:true},
            get_caps:{min:5,std:{spl:30,sppt:35,fppt:40},tdp_available:true,presets:{}},
            fan_get_state:{supported:true,ownership:{blocked:false},presets:[],templates:{silent:curve.map(p=>[p[0],Math.min(4800,p[1]+100)])},limits:{min_rpm:1500,max_rpm:4800},
                settings:{revision:1,enabled:false,global_curve:curve,presets:{},display_unit:"rpm"}}};
        main=createTemporaryObject(factory,this);verify(main!==null);
        tryVerify(()=>nav("fan")?.visible===true);
    }
    function find(name) { return findChild(main.contentItem,name) || findChild(main,name); }
    function nav(id) { return find("nav_"+id); }
    function open(id) { mouseClick(nav(id)); }
    function draftCurve() {
        open("fan");compare(main.page,"fan");
        tryVerify(()=>find("template_silent")?.enabled===true);
        find("template_silent").clicked();verify(main.editing);
    }
    function test_oneSpeedForEveryTemperature() {
        open("fan");tryVerify(()=>find("fanSameSpeed")?.enabled===true);
        find("fanSameSpeed").clicked();verify(main.editing);
        const speeds=find("curveGraph").curve.map(p=>p[1]);
        verify(speeds.slice(0,-1).every(rpm=>rpm===speeds[0] && rpm>=1500),speeds.join());
        verify(speeds[speeds.length-1]>=2000);
    }
    function draftLimits() {
        open("tdp");compare(main.page,"tdp");
        tryVerify(()=>find("field_tdp_Sustained power")?.enabled===true);
        find("field_tdp_Sustained power").edited(18);verify(main.editing);
    }
    function checkLeaving(page,target,name,text) {
        open(target);
        compare(main.page,page,"the page stays while the question is open");
        const dialog=find(name);tryCompare(dialog,"opened",true);
        compare([dialog.title,dialog.text,dialog.okText],["Discard changes?",text,"Discard"]);
        dialog.reject();tryCompare(dialog,"opened",false);
        compare([main.page,main.editing],[page,true]);
        compare([nav(page).checked,nav(target).checked],[true,false],"the menu marks the page that stayed");
        open(page);
        compare([dialog.visible,main.page,main.editing],[false,page,true],"the open page asks nothing");
        compare(nav(page).checked,true);
        open(target);tryCompare(dialog,"opened",true);dialog.accept();
        compare([main.page,main.editing],[target,false]);
        compare([nav(page).checked,nav(target).checked],[false,true]);
    }
    function test_leavingAnUnsavedCurveAsks_data() { return [{tag:"another component",target:"battery"},{tag:"TDP",target:"tdp"}]; }
    function test_leavingAnUnsavedCurveAsks(data) {
        draftCurve();
        checkLeaving("fan",data.target,"fanDiscardDialog","Your unsaved curve changes are lost. The saved curves stay.");
    }
    // Battery is the same component as TDP, Fan Control is another one.
    function test_leavingCustomLimitsAsks_data() { return [{tag:"same component",target:"battery"},{tag:"another component",target:"fan"}]; }
    function test_leavingCustomLimitsAsks(data) {
        draftLimits();
        checkLeaving("tdp",data.target,"confirmDialog","Your Custom limit changes haven't been applied and are lost. The applied limits stay.");
    }
    function test_withoutChangesPagesSwitchAtOnce() {
        for(const id of ["fan","tdp","battery","about","overview"]) { open(id);compare(main.page,id);verify(nav(id).checked); }
    }
    function test_quittingWithADraftAsks_data() { return [{tag:"close button",quit:()=>main.close()},{tag:"tray menu",quit:()=>appHost.quitAsked()}]; }
    function test_quittingWithADraftAsks(data) {
        draftCurve();
        const dialog=find("fanDiscardDialog");
        data.quit();tryCompare(dialog,"opened",true);
        verify(!main.closing);verify(main.visible);
        data.quit();compare([main.closing,dialog.visible],[false,true],"a second try keeps the open question");
        dialog.reject();tryCompare(dialog,"opened",false);compare([main.closing,main.editing],[false,true]);
        data.quit();tryCompare(dialog,"opened",true);dialog.accept();
        tryCompare(main,"closing",true);
    }
    function test_nothingHoldsUpAnEndThatCannotWait_data() { return [
        {tag:"no draft",draft:false,quit:()=>main.close()},
        {tag:"session end",draft:true,quit:()=>{appHost.ending=true;main.close();}},
        {tag:"session end with the tray",draft:true,quit:()=>{appHost.ending=appHost.closeToTray=appHost.trayVisible=true;main.close();}},
        {tag:"session end after the question",draft:true,quit:()=>{main.close();verify(!main.closing);appHost.ending=true;main.close();}},
        {tag:"update or uninstall",draft:true,quit:()=>appHost.quitRequested()},
        {tag:"update or uninstall after the question",draft:true,quit:()=>{main.close();verify(!main.closing);appHost.quitRequested();}},
        {tag:"removed plugin",draft:true,quit:()=>{appHost.installed=false;appHost.quitAsked();}}
    ]; }
    function test_nothingHoldsUpAnEndThatCannotWait(data) {
        if(data.draft)draftLimits();
        data.quit();verify(main.closing);
    }
    function test_quittingAMinimizedWindowShowsTheQuestion() {
        draftLimits();main.showMinimized();appHost.quitAsked();
        compare(appHost.shown,1);tryCompare(find("confirmDialog"),"opened",true);
    }
    function test_quittingACoveredWindowShowsTheQuestion() {
        draftLimits();appHost.quitAsked();
        compare(appHost.shown,1);tryCompare(find("confirmDialog"),"opened",true);
    }
    // Started in the tray (--tray): no window was ever shown.
    function test_quittingWorksBeforeTheWindowWasEverShown_data() { return [
        {tag:"tray menu",quit:()=>appHost.quitAsked()},{tag:"update or uninstall",quit:()=>appHost.quitRequested()}]; }
    function test_quittingWorksBeforeTheWindowWasEverShown(data) {
        main.destroy();
        main=createTemporaryObject(factory,this,{visible:false});verify(main!==null);
        data.quit();verify(main.closing);
    }
    function test_closingToTheTrayKeepsTheDraftAndQuitShowsTheQuestion() {
        appHost.closeToTray=true;appHost.trayVisible=true;draftLimits();
        main.close();compare([main.visible,main.closing,main.editing],[false,false,true]);
        appHost.quitAsked();compare([main.visible,appHost.shown],[true,1]);
        tryCompare(find("confirmDialog"),"opened",true);
        find("confirmDialog").reject();
        // Without a tray icon the window cannot hide, so closing it asks.
        appHost.trayVisible=false;tryCompare(find("confirmDialog"),"opened",false);
        main.close();tryCompare(find("confirmDialog"),"opened",true);
    }
    function test_theTrayTextFollowsTheSwitch() {
        appHost.trayAvailable=true;appHost.trayEnabled=true;open("about");
        const text=()=>{const seen=[];const walk=i=>{if(i.text)seen.push(i.text);for(const c of i.children || [])walk(c);};walk(main.contentItem);return seen.join("|");};
        tryVerify(()=>/Companion starts in the tray when Desktop Mode starts/.test(text()));
        appHost.trayEnabled=false;verify(/does not start with Desktop Mode, and closing the window quits/.test(text()));
        appHost.trayAvailable=false;
    }
    // A page that stops applying to the console closes by itself: one question, not one on every status read.
    function test_aPageThatGoesAwayAsksOnce() {
        draftCurve();
        rpc.data=Object.assign({},rpc.data,{get_version:gate(false)});
        const dialog=find("fanDiscardDialog");
        tryCompare(dialog,"opened",true);compare(main.page,"fan");
        dialog.reject();tryCompare(dialog,"opened",false);
        wait(2500); // two more status reads
        compare([dialog.visible,main.page,main.editing],[false,"fan",true]);
        // Once the draft is gone the page closes without a question.
        find("editorDiscard").clicked();
        tryCompare(main,"page","overview");
    }
}
