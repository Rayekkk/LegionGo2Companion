// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
Item {
    id:control
    UiTheme { id:theme }
    property real from:0
    property real to:100
    property real stepSize:1
    property real value:0
    property real draft:value
    property string contextKey:""
    property string accessibleName:""
    property bool hue:false
    property bool pending:false
    property bool invalidated:false
    readonly property real displayedValue:pending?draft:value
    signal committed(real value)
    implicitHeight:theme.target; implicitWidth:240
    opacity:enabled?1:0.42
    function cancel() { settle.stop();pending=false;invalidated=true;draft=value; }
    function flush() {
        settle.stop();
        if(!pending || invalidated || !enabled || !visible)return;
        const next=draft;pending=false;
        if(next!==value)committed(next);
        // The next backend snapshot remains authoritative after an edit.
        draft=value;
    }
    onValueChanged: { if(pending)cancel();else draft=value; }
    onContextKeyChanged:cancel()
    onEnabledChanged:if(!enabled)cancel()
    onVisibleChanged:if(!visible)cancel()
    Timer { id:settle;interval:180;onTriggered:control.flush() }
    Slider {
        id:slider;objectName:"nativeSlider"
        anchors.fill:parent;from:control.from;to:control.to;stepSize:control.stepSize
        value:Math.max(control.from,Math.min(control.to,control.draft));live:true;snapMode:Slider.SnapAlways
        padding:0;hoverEnabled:true
        Accessible.name:control.accessibleName
        Keys.onPressed:function(event) {
            let next=control.pending?control.draft:control.value;
            if(event.key===Qt.Key_Right || event.key===Qt.Key_Up)next+=stepSize;
            else if(event.key===Qt.Key_Left || event.key===Qt.Key_Down)next-=stepSize;
            else if(event.key===Qt.Key_Home)next=from;
            else if(event.key===Qt.Key_End)next=to;
            else return;
            control.invalidated=false;control.draft=Math.max(from,Math.min(to,next));
            control.pending=true;settle.restart();event.accepted=true;
        }
        onPressedChanged: {
            if(pressed){settle.stop();control.invalidated=false;}
            else control.flush();
        }
        onMoved: {
            if(!pressed)control.invalidated=false;
            if(control.invalidated)return;
            control.draft=value;control.pending=true;
            if(!pressed)settle.restart();
        }
        background:Rectangle {
            x:slider.leftPadding;y:(slider.height-height)/2;width:slider.availableWidth;height:6;radius:3;color:theme.inputHover
            Canvas {
                anchors.fill:parent;visible:control.hue
                onPaint: { const c=getContext("2d"),g=c.createLinearGradient(0,0,width,0);for(let i=0;i<=6;i++)g.addColorStop(i/6,Qt.hsva(i/6,1,1,1));c.fillStyle=g;c.beginPath();c.roundedRect(0,0,width,height,3,3);c.fill(); }
                onWidthChanged:requestPaint()
            }
            Rectangle { visible:!control.hue;width:slider.handle.x+slider.handle.width/2;height:parent.height;radius:3;color:theme.accent }
        }
        handle:Rectangle {
            x:slider.leftPadding+slider.visualPosition*(slider.availableWidth-width);y:(slider.height-height)/2
            width:26;height:26;radius:13;color:control.hue?Qt.hsva(slider.value/359,1,1,1):"#ffffff"
            border.width:slider.activeFocus?4:3;border.color:slider.activeFocus?theme.accentText:control.hue?"#ffffff":theme.accent
        }
    }
}
