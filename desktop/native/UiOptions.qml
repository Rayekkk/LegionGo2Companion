// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
import QtQuick
import QtQuick.Controls
// One choice of several, as a single bar. The bar is filled edge to edge: when the choices do not
// fit in one row they are split into even rows, so none is left alone on the last one.
Rectangle {
    id:control
    property var choices:[]
    property var value
    signal selected(var value)
    UiTheme { id:theme }
    FontMetrics { id:metrics; font.pixelSize:15; font.weight:Font.DemiBold }
    readonly property var texts:Array.from(choices || []).map(c=>Math.ceil(metrics.advanceWidth(String(c.label))))
    function sum(values) { return values.reduce((a,b)=>a+b,0); }
    // Rows of text widths, the fewest that fit with 10 px of air beside each text.
    readonly property var rows: {
        let split=[texts];
        for(let n=1;n<=texts.length;n++) {
            split=[];
            for(let i=0,left=n;left>0;left--) { const take=Math.ceil((texts.length-i)/left);split.push(texts.slice(i,i+take));i+=take; }
            if(split.every(row=>sum(row)+row.length*20<=width))break;
        }
        return split;
    }
    // Position of each choice: equal widths when every text fits them, otherwise the spare room is shared.
    readonly property var cells:rows.reduce((all,row,y)=>{
        const even=width/row.length,equal=Math.max(...row)+20<=even,air=(width-sum(row))/row.length;let x=0;
        return all.concat(row.map(text=>{const cell={x:x,y:y*theme.target,width:equal?even:text+air};x+=cell.width;return cell;}));
    },[])
    implicitWidth:sum(texts)+texts.length*40
    implicitHeight:rows.length*theme.target
    radius:theme.radius; color:theme.input; border.color:theme.border
    opacity:enabled?1:0.42
    Repeater {
        model:control.choices
        delegate:Button {
            id:choice
            required property var modelData
            required property int index
            readonly property bool chosen:control.value===modelData.id
            readonly property var cell:control.cells[index] || ({x:0,y:0,width:0})
            objectName:"option_"+String(modelData.id)
            x:cell.x; y:cell.y; width:cell.width; height:theme.target
            padding:0; hoverEnabled:true
            text:modelData.label; font:metrics.font
            Accessible.name:text; Accessible.role:Accessible.RadioButton; Accessible.checked:chosen
            onClicked:if(!chosen)control.selected(modelData.id)
            contentItem:Text { textFormat:Text.PlainText; text:choice.text; font:choice.font; color:choice.chosen?"#ffffff":choice.hovered?theme.text:theme.muted; horizontalAlignment:Text.AlignHCenter; verticalAlignment:Text.AlignVCenter; elide:Text.ElideRight }
            background:Item {
                Rectangle {
                    anchors { fill:parent; margins:4 } radius:theme.radius-3
                    color:choice.chosen?(choice.hovered?theme.accentHover:theme.accent):choice.hovered?theme.inputHover:"transparent"
                    border.color:theme.accentText; border.width:choice.activeFocus?2:0
                }
            }
        }
    }
}
