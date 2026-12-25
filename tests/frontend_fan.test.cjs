// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Execute the actual FanPage with controlled React hooks/RPC timing.
const { assert, run, settle, mount, find, label, button, nodes: walk } = require('./legion_harness.cjs');
const curve=[[50,3000],[57,3120],[64,3540],[71,3960],[78,4440],[85,4800],[93,4800],[100,4800]];
const initial={supported:true,error:'',active_curve:'global',settings:{enabled:false,assign_tdp_presets:true,revision:0,display_unit:'rpm',global_curve:curve,presets:{}},
  templates:{silent:curve.map(([t,r],i)=>[t,i<7?0:r]),balanced:curve,aggressive:curve.map(([t])=>[t,4800])},
  presets:['silent','balanced','performance','max','custom'],limits:{min_rpm:1500,last_min_rpm:2000,max_rpm:4800,step:1,hard_max:100},telemetry:{active:false,automatic:true},
  readings:{valid:true,rpm:1600,apu_temperature:44.5,age_seconds:0,automatic:true,error:''}};
const json=x=>JSON.parse(JSON.stringify(x));
const flush=()=>settle(30);
function harness(initialState=initial,refuse=''){
  let state=json(initialState), read=null, failSave=false,modal=null;const toasts=[];
  const h=mount('fan.tsx',{component:'FanPage',clock:100000,
    ui:{GamepadButton:{OK:1,CANCEL:2,BUMPER_LEFT:5,BUMPER_RIGHT:6,DIR_UP:9,DIR_DOWN:10,DIR_LEFT:11,DIR_RIGHT:12},
      showModal:(node,parent,props)=>{modal={props,Close(){props.fnOnClose?.();}};modal.node=node.props.draw(()=>modal.Close());return modal;}},
    api:{toaster:{toast:t=>toasts.push(t)},callable:name=>async(...args)=>{
        h.calls.push({name,args:json(args)});
        if(name==='fan_get_state')return read?read():json(state);
        if(name===refuse)throw Error('refused');
        if(name==='fan_set_enabled'){state.settings.enabled=args[0];state.settings.revision++;state.telemetry.active=args[0];state.telemetry.automatic=!args[0];}
        if(name==='fan_save_assignment_mode'){assert.equal(args[1],state.settings.revision);state.settings.assign_tdp_presets=args[0];state.settings.revision++;}
        if(name==='fan_save_unit'){assert.equal(args[1],state.settings.revision);state.settings.display_unit=args[0];state.settings.revision++;}
        if(name==='fan_save_curve'){
          if(failSave)throw Error('save rejected');assert.equal(args[2],state.settings.revision,'CAS revision');
          if(args[0]==='global')state.settings.global_curve=json(args[1]);else if(args[1])state.settings.presets[args[0]]=json(args[1]);else delete state.settings.presets[args[0]];
          state.settings.revision++;
          state.needs_curve_review=false;
        }return json(state);
      }}});
  return{exports:h.exports,calls:h.calls,timers:h.timers,render:(component=h.exports.FanPage,props={})=>h.render(props,component),
    hide(){h.hide();return this.render();},show(){h.show();return this.render();},unmount:h.unmount,
    poll(){const [id,t]=[...h.timers].find(([,t])=>t.kind==='timeout');h.timers.delete(id);t.fn();},
    advance(ms){h.advance(ms);h.fire('interval');},
    setRead(fn){read=fn;},failSave(v){failSave=v;},getState:()=>json(state),foreign(fn){fn(state);},getModal:()=>modal,toasts};
}
const text=node=>node==null||node===false?'':typeof node!=='object'?String(node):
  (Array.isArray(node)?node:[node.props?.children]).map(text).join(' ');
run(async()=>{
  const h=harness();h.render();await flush();let tree=h.render();
  assert.equal(h.calls.filter(c=>c.name==='fan_get_state').length,1);assert.equal(h.timers.size,2);
  const summary=find(tree,n=>n.props?.['data-fan-summary']);
  const telemetry=find(summary,n=>n!==summary && n.props && text(n)==='APU 44.5°C · 1600 RPM');
  assert.ok(telemetry,'The summary shows measured temperature and tachometer values');
  assert.equal(label(tree,'Enable fan control').props.checked,false);
  assert.equal(label(tree,'Beta'),undefined,'No Beta note on the 83N0');
  {
    const beta=harness({...initial,beta:true});beta.render();await flush();
    assert.equal(label(beta.render(),'Beta').props.description,'Beta on this model: the fan is checked by a self-test before Companion first takes control.');
    beta.unmount();
  }
  assert.equal(find(tree,n=>n.type==='SliderField'),undefined,'No slider editor');
  assert.equal(label(tree,'Speed edit step').props.selectedOption,100,'Default manual edit step is 100 RPM');
  assert.ok(label(tree,'Curve').props.rgOptions.some(o=>o.data==='custom'),'Custom and Maximum remain independent curve assignments');
  const limits=initial.limits;
  const simple=harness({...initial,settings:{...initial.settings,assign_tdp_presets:false}});
  simple.render();await flush();let st=simple.render();
  assert.equal(label(st,'Curve'),undefined,'Default global mode hides TDP scope selection');
  assert.equal(label(st,'Assign curves to TDP presets').props.checked,false);
  assert.ok(find(st,n=>n.type==='PanelSection'&&n.props.title==='Settings'));
  const callsBefore=simple.calls.length,untouched=simple.getState();
  label(st,'Starting curve').props.onChange({data:'aggressive'});st=simple.render();
  assert.equal(simple.calls.length,callsBefore,'Selecting a template performs no RPC');
  assert.deepEqual(simple.getState(),untouched,'Selecting a template does not save or arm');
  assert.equal(label(st,'Starting curve').props.selectedOption,'aggressive','Template label is derived from exact draft points');
  find(st,n=>n.type===simple.exports.CurveGraph).props.edit(1,4799,0);st=simple.render();
  assert.equal(label(st,'Starting curve').props.selectedOption,'','An edited curve is never labelled as the former template');
  assert.ok(button(st,'Save global curve'));
  const globalDraft=json(find(st,n=>n.type===simple.exports.CurveGraph).props.curve);
  label(st,'Assign curves to TDP presets').props.onChange(true);await flush();st=simple.render();
  assert.ok(label(st,'Curve'));label(st,'Curve').props.onChange({data:'silent'});st=simple.render();
  label(st,'Starting curve').props.onChange({data:'silent'});st=simple.render();
  const silentDraft=json(find(st,n=>n.type===simple.exports.CurveGraph).props.curve);
  label(st,'Assign curves to TDP presets').props.onChange(false);await flush();st=simple.render();
  assert.equal(label(st,'Curve'),undefined);
  assert.deepEqual(json(find(st,n=>n.type===simple.exports.CurveGraph).props.curve),globalDraft,'Disabling assignments restores the unsaved global draft');
  label(st,'Assign curves to TDP presets').props.onChange(true);await flush();st=simple.render();
  label(st,'Curve').props.onChange({data:'silent'});st=simple.render();
  assert.deepEqual(json(find(st,n=>n.type===simple.exports.CurveGraph).props.curve),silentDraft,'Re-enabling assignments retains unsaved TDP drafts');
  button(st,'Assign curve to Silent').props.onClick();await flush();st=simple.render();
  assert.deepEqual(simple.getState().settings.presets.silent,silentDraft);
  assert.deepEqual(simple.getState().templates,untouched.templates,'Drafts never alias hardcoded template arrays');
  assert.equal(simple.getState().settings.enabled,false);
  assert.equal(simple.getState().settings.template,undefined);
  label(st,'Curve').props.onChange({data:'global'});st=simple.render();
  button(st,'Full screen curve editor').props.onClick();st=simple.render();
  const fm=simple.getModal(),editor=harness(simple.getState());
  const fullPropsTemplates={fullscreen:true,initialEditor:fm.node.props.initial,onEditorChange:fm.node.props.onResult};
  editor.render(undefined,fullPropsTemplates);await flush();let et=editor.render(undefined,fullPropsTemplates);
  find(et,n=>n.type==='Dropdown'&&n.props.menuLabel==='Starting curve').props.onChange({data:'balanced'});et=editor.render(undefined,fullPropsTemplates);
  find(et,n=>n.type===editor.exports.CurveGraph).props.edit(1,2999,0);et=editor.render(undefined,fullPropsTemplates);
  const editedFull=json(find(et,n=>n.type===editor.exports.CurveGraph).props.curve);
  find(et,n=>n.type==='DialogButton'&&n.props.children==='Save global curve').props.onClick();await flush();et=editor.render(undefined,fullPropsTemplates);
  assert.deepEqual(editor.getState().settings.global_curve,editedFull,'Fullscreen template edits save through ordinary curve RPC');
  simple.setRead(async()=>editor.getState());fm.Close();simple.render();await flush();st=simple.render();
  assert.deepEqual(json(find(st,n=>n.type===simple.exports.CurveGraph).props.curve),editedFull,'Saved fullscreen draft synchronizes with parent');
  assert.equal(button(st,'Save global curve'),undefined);
  {
    const one=harness();one.render();await flush();
    assert.equal(button(one.render(),'Same speed at every temperature'),undefined,'only the full screen editor has it');one.unmount();
    const full=harness(),props={fullscreen:true};full.render(undefined,props);await flush();let t=full.render(undefined,props);
    const press=name=>{find(t,n=>n.type==='DialogButton'&&n.props.children===name).props.onClick();t=full.render(undefined,props);};
    const graph=()=>find(t,n=>n.type===full.exports.CurveGraph).props;
    const speeds=()=>graph().curve.map(([,rpm])=>rpm),temperatures=json(curve.map(([c])=>c));
    const before=full.calls.filter(c=>c.name!=='fan_get_state').length;
    graph().select(2);t=full.render(undefined,props);
    assert.ok(find(t,n=>n.type==='div'&&n.props.children==="Sets every point to 3540 RPM, from the selected point. The 100°C point can't go below 2000 RPM."));
    press('Same speed at every temperature');
    assert.deepEqual(json(speeds()),Array(8).fill(3540));
    assert.deepEqual(json(graph().curve.map(([c])=>c)),temperatures,'Temperatures stay');
    assert.equal(full.calls.filter(c=>c.name!=='fan_get_state').length,before,'Nothing is saved before Save');
    graph().edit(1,0,0);t=full.render(undefined,props);graph().select(0);t=full.render(undefined,props);press('Same speed at every temperature');
    assert.deepEqual(json(speeds()),[...Array(7).fill(1500),2000],'A stopped point gives the minimum running speed, and 100°C keeps its floor');
    press('Save global curve');await flush();
    assert.deepEqual(full.getState().settings.global_curve.map(([,rpm])=>rpm),[...Array(7).fill(1500),2000]);
    full.unmount();
  }
  editor.unmount();simple.unmount();
  {
    // Save and Discard changes are there only while they do something; a failed save stays, with its reason.
    const h=harness();h.render();await flush();let t=h.render();
    const shown=()=>['Save global curve','Assign curve to Silent','Discard changes'].filter(name=>button(t,name));
    const edit=()=>{find(t,n=>n.type===h.exports.CurveGraph).props.edit(0,t0+=1,0);t=h.render();};let t0=50;
    const press=async name=>{button(t,name).props.onClick();await flush();t=h.render();};
    assert.deepEqual(shown(),[]);
    edit();assert.deepEqual(shown(),['Save global curve','Discard changes']);
    await press('Discard changes');assert.deepEqual(shown(),[]);
    edit();h.failSave(true);await press('Save global curve');
    assert.deepEqual(shown(),['Save global curve','Discard changes']);assert.match(button(t,'Save global curve').props.description,/save rejected/);
    h.failSave(false);await press('Save global curve');assert.deepEqual(shown(),[]);
    label(t,'Curve').props.onChange({data:'silent'});t=h.render();
    assert.deepEqual(shown(),['Assign curve to Silent'],'an inheriting preset can take its own copy unchanged');
    await press('Assign curve to Silent');assert.deepEqual(shown(),[]);
    h.failSave(true);await press('Use global curve for Silent');
    assert.match(button(t,'Use global curve for Silent').props.description,/save rejected/,'the reason is on the button that failed');
    h.unmount();
    const review=harness({...initial,needs_curve_review:true});review.render();await flush();t=review.render();
    assert.deepEqual(shown(),['Save global curve'],'an unchanged curve confirms the review');
    button(t,'Save global curve').props.onClick();await flush();t=review.render();assert.deepEqual(shown(),[]);review.unmount();
    // The editor keeps both in place, disabled.
    const full=harness(),props={fullscreen:true};full.render(undefined,props);await flush();t=full.render(undefined,props);
    for(const name of ['Save global curve','Discard changes'])
      assert.equal(find(t,n=>n.type==='DialogButton'&&n.props.children===name).props.disabled,true,name);
    full.unmount();
  }
  for(const name of ['Save global curve','Discard changes']) for(const held of [true,false]){
    // The pressed button leaves the page: the focus goes to the one above it, but never from somewhere else.
    const h=harness();h.render();await flush();let t=h.render(),focused=0,inside=()=>held;
    const wrapper=name=>nodes=>nodes.filter(n=>n.type==='div'&&n.props.ref&&!n.props['data-fan-page']&&button(n,name))[0].props.ref;
    find(t,n=>n.type===h.exports.CurveGraph).props.edit(0,51,0);t=h.render();
    wrapper('Discard changes')(walk(t)).current={ownerDocument:{},contains:()=>inside()};
    wrapper('Full screen curve editor')(walk(t)).current={querySelector:()=>({focus(){focused++;}})};
    button(t,name).props.onClick();
    if(name==='Save global curve')for(const kept of ['Save global curve','Discard changes'])
      assert.ok(!button(h.render(),kept).props.disabled,'a running save does not take the focus away');
    await flush();assert.equal(focused,0);
    // React takes the button out of the page between the drawing and the effects.
    let looks=0;inside=()=>held&&looks++===0;t=h.render();
    assert.equal(button(t,name),undefined);assert.equal(focused,held?1:0,name);
    h.render();assert.equal(focused,held?1:0,'once');h.unmount();
  }
  for(const [width,height] of [[1040,266],[900,220],[1600,480]]){
    const m=h.exports.graphLayout(true,width,height),scale=Math.min(width/m.width,height/m.height);
    assert.ok(Object.values(m).every(value=>Number.isFinite(value) && value>0),'Fullscreen transforms remain finite');
    const span=m.width-m.left-m.right,rise=m.bottom-m.top;
    assert.ok(span>0 && rise>0 && m.bottom<=m.height,'Plot coordinates stay inside the graph');
    assert.ok(span*scale<=width && rise*scale<=height,'Scaled plot fits its viewport');
    // Readability and Steam overlay clearance require rendered visual review;
    // model coordinates do not establish a font size or a screen layout.
  }
  assert.equal(h.exports.editPoint(curve,0,0,51,limits)[0][0],51);
  assert.equal(h.exports.editPoint(curve,1,0,52,limits)[1][0],52);
  assert.equal(h.exports.editPoint(curve,7,0,99,limits)[7][0],100);
  assert.equal(h.exports.editPoint(curve,7,1,0,limits)[7][1],4800,'Point 8 cannot drop below point 7');
  const low=[[0,0],[10,0],[20,0],[30,0],[40,0],[50,0],[95,0],[100,4800]];
  assert.equal(h.exports.editPoint(low,7,1,2000,limits)[7][1],2000,'Point 8 moves down to its own floor');
  for(const v of [0,1,1500,1999,-100])assert.equal(h.exports.editPoint(low,7,1,v,limits)[7][1],2000,'Point 8 can never stop or go below 2000 RPM');
  assert.equal(h.exports.editPoint(low,6,1,1500,limits)[6][1],1500,'Other points keep the 1500 RPM running minimum');
  assert.equal(h.exports.editPoint(low,7,1,9999,limits)[7][1],4800);
  assert.equal(h.exports.editPoint(low,7,0,50,limits)[7][0],100,'Point 8 stays at 100°C');
  const lowLast=[[0,0],[45,1500],[55,2000],[65,2600],[75,2700],[85,2800],[95,2900],[100,3000]];
  assert.equal(h.exports.editPoint(lowLast,6,1,4000,limits)[6][1],3000,'Point 7 cannot rise above point 8');
  assert.equal(h.exports.editPoint(lowLast,7,1,2000,limits)[7][1],2900,'Point 8 cannot drop below point 7');
  assert.equal(h.exports.editPoint(curve,4,1,1501,limits)[4][1],3960,'Lower neighbour bounds RPM');
  assert.equal(h.exports.editPoint(curve,0,1,100,limits)[0][1],0,'Below half the running minimum snaps to stop');
  const stopped=json(curve);stopped[0][1]=0;
  assert.equal(h.exports.editPoint(stopped,0,1,749,limits)[0][1],0,'Below half the running minimum snaps to stop');
  assert.equal(h.exports.editPoint(stopped,0,1,750,limits)[0][1],1500,'Half the running minimum snaps to the minimum');

  assert.equal(h.exports.editPoint(curve,0,0,-50,limits)[0][0],0);
  assert.equal(h.exports.editPoint(curve,0,0,100,limits)[0][0],56);
  assert.equal(h.exports.editPoint(curve,4,1,9999,limits)[4][1],4800);
  assert.equal(h.exports.editPoint(curve,2,1,9999,limits)[2][1],3960);
  const zeroPair=json(curve);zeroPair[0][1]=zeroPair[1][1]=0;
  assert.equal(h.exports.editPoint(zeroPair,0,1,1000,limits)[0][1],0,'A following stopped point prevents a rising deadband snap');
  assert.equal(h.exports.editPoint(curve,2,1,0,limits)[2][1],3120,'Cannot stop after a running neighbour');
  const {nudgeSpeed}=await import(require('node:url').pathToFileURL(require('node:path').join(__dirname,'../desktop/native/fan.mjs')).href);
  assert.equal(nudgeSpeed(0,100,1500),1500,'A step up from a stopped fan starts at the running minimum');
  assert.equal(nudgeSpeed(1500,-100,1500),0,'A step down below the running minimum stops the fan');
  assert.equal(nudgeSpeed(1500,100,1500),1600);
  assert.equal(nudgeSpeed(0,-100,1500),0);
  for(const delta of [-5000,-500,-100,-48,-1,1,48,100,500,5000])for(const base of [curve,low,lowLast])for(let i=0;i<8;i++){
    const result=h.exports.editPoint(base,i,1,base[i][1]+delta,limits);
    assert.ok(result.every((p,j)=>j===0||p[1]>=result[j-1][1]));
    assert.ok(result.every(p=>p[1]===0||p[1]>=1500));
    assert.ok(result[7][0]===100&&result[7][1]>=1500);
  }
  const steps=harness();steps.render();await flush();let stepTree=steps.render();
  const assertStep=()=>{
    const dropdown=label(stepTree,'Speed edit step');
    assert.ok(dropdown.props.rgOptions.some(o=>o.data===dropdown.props.selectedOption),'Every displayed step has a real dropdown option');
    const factor=steps.getState().settings.display_unit==='percent' ? 48 : 1;
    assert.equal(find(stepTree,n=>n.type===steps.exports.CurveGraph).props.rpmStep,dropdown.props.selectedOption*factor,'Graph edits use the displayed step');
  };
  for(const rpm of [1,10,50,100,200,500]){
    label(stepTree,'Speed edit step').props.onChange({data:rpm});stepTree=steps.render();assertStep();
    label(stepTree,'Show fan speed as percentage').props.onChange(true);await flush();stepTree=steps.render();assertStep();
    label(stepTree,'Show fan speed as percentage').props.onChange(false);await flush();stepTree=steps.render();assertStep();
  }
  label(stepTree,'Show fan speed as percentage').props.onChange(true);await flush();stepTree=steps.render();
  for(const percent of [1,2,5,10]){
    label(stepTree,'Speed edit step').props.onChange({data:percent});stepTree=steps.render();assertStep();
    label(stepTree,'Show fan speed as percentage').props.onChange(false);await flush();stepTree=steps.render();assertStep();
    label(stepTree,'Show fan speed as percentage').props.onChange(true);await flush();stepTree=steps.render();assertStep();
  }
  assert.deepEqual(steps.getState().settings.global_curve,curve,'Changing edit steps and units never changes the curve');steps.unmount();

  let graph=find(tree,n=>n.type===h.exports.CurveGraph);graph.props.edit(0,51,0);tree=h.render();
  assert.ok(button(tree,'Save global curve'));
  label(tree,'Curve').props.onChange({data:'silent'});tree=h.render();
  graph=find(tree,n=>n.type===h.exports.CurveGraph);graph.props.edit(1,1501,2);tree=h.render();
  label(tree,'Curve').props.onChange({data:'global'});tree=h.render();
  assert.equal(find(tree,n=>n.type===h.exports.CurveGraph).props.curve[0][0],51,'Changing scope retains unsaved drafts');
  label(tree,'Show fan speed as percentage').props.onChange(true);await flush();tree=h.render();
  assert.match(find(tree,n=>n.props?.['data-fan-summary']).props.children[0].props.children,/33.3%/);
  assert.equal(h.exports.speedLabel(4800,h.getState()),'100.0%');
  assert.equal(h.exports.speedLabel(0,h.getState()),'0.0%');
  assert.equal(h.exports.speedLabel(undefined,h.getState()),'—%');
  assert.equal(find(tree,n=>n.type===h.exports.CurveGraph).props.curve[0][0],51,'Units preserve dirty curve');
  let finishRead;const old=h.getState();h.setRead(()=>new Promise(r=>finishRead=r));h.poll();await flush();
  button(tree,'Save global curve').props.onClick();await flush();tree=h.render();
  assert.equal(h.getState().settings.global_curve[0][0],51);
  finishRead(old);await flush();tree=h.render();
  assert.equal(find(tree,n=>n.type===h.exports.CurveGraph).props.curve[0][0],51,'Old read cannot revert confirmed save');
  h.setRead(null);
  label(tree,'Curve').props.onChange({data:'silent'});tree=h.render();
  h.failSave(true);button(tree,'Assign curve to Silent').props.onClick();await flush();tree=h.render();
  assert.match(button(tree,'Assign curve to Silent').props.description,/save rejected/,'the error stays on the failed control');
  assert.equal(h.toasts.at(-1).title,'Fan Control');assert.match(h.toasts.at(-1).body,/save rejected/);
  assert.equal(find(tree,n=>n.type===h.exports.CurveGraph).props.curve[2][1],3120,'Failed save retains draft');
  h.failSave(false);button(tree,'Assign curve to Silent').props.onClick();await flush();tree=h.render();
  assert.equal(h.getState().settings.presets.silent[2][1],3120);
  assert.equal(h.toasts.at(-1).body,'Curve saved.');
  button(tree,'Use global curve for Silent').props.onClick();await flush();assert.equal(h.getState().settings.presets.silent,undefined);
  tree=h.render();button(tree,'Full screen curve editor').props.onClick();tree=h.render();
  assert.equal(h.timers.size,0,'Parent does no polling behind full-screen modal');
  assert.ok(h.getModal());h.getModal().Close();h.render();await flush();h.render();assert.equal(h.timers.size,2);
  h.hide();assert.equal(h.timers.size,0);h.unmount();

  // The fan graph draws inside curve.tsx's CurveGraph: render that frame with what the fan graph gives it.
  const frame=(h,props)=>{const outer=h.render(h.exports.CurveGraph,props);return h.render(outer.type,outer.props);};
  const editing=tree=>typeof tree.props.onGamepadDirection==='function';
  const g=harness();let selected=0,edited=[];
  const props={curve,status:{...initial,receivedAt:100000},selected,disabled:false,rpmStep:1,select:i=>selected=i,edit:(...args)=>edited.push(args)};
  let graphics=frame(g,props),svg=find(graphics,n=>n.type==='svg');
  assert.equal(graphics.type,'Focusable','The graph must be an eligible native keyboard/gamepad focus target');
  assert.equal(find(svg,n=>n.props?.['data-fan-point']===8).type,'circle');
  assert.ok(find(svg,n=>n.props?.['data-fan-live-marker']),'Fresh actual tach marker shown');
  const event=button=>({detail:{button},preventDefault(){this.prevented=true;},stopPropagation(){this.stopped=true;}});
  assert.equal(graphics.props.onGamepadDirection,undefined,'Normal navigation remains available outside edit mode');
  graphics.props.onOKButton(event(1));graphics=frame(g,props);
  graphics.props.onActivate(event(1));graphics=frame(g,props);
  assert.equal(editing(graphics),true,'Activate and OK both enter idempotently');
  {const tapped=harness();const tap=event(1);let t=frame(tapped,props);t.props.onActivate(tap);t=frame(tapped,props);
    assert.ok(editing(t) && tap.prevented,'A tap on the graph starts editing, as A does');tapped.unmount();}
  graphics.props.onButtonDown(event(6));assert.equal(selected,1);
  props.selected=1;graphics=frame(g,props);
  graphics.props.onButtonDown(event(5));assert.equal(selected,0,'LB selects the previous point');
  props.selected=0;graphics=frame(g,props);
  graphics.props.onButtonDown(event(5));assert.equal(selected,7,'LB wraps from the first point to the last point');
  props.selected=7;graphics=frame(g,props);
  graphics.props.onButtonDown(event(6));assert.equal(selected,0,'RB wraps from the last point to the first');
  props.selected=1;graphics=frame(g,props);
  graphics.props.onButtonDown(event(12));assert.equal(edited.length,0,'ButtonDown must not duplicate the native direction path');
  graphics.props.onGamepadDirection(event(12));graphics.props.onGamepadDirection(event(9));
  assert.deepEqual(json(edited),[[0,58],[1,3121]],'D-pad edits temperature by one degree and selected speed step');
  const pointerSvg=find(graphics,n=>n.type==='svg');
  pointerSvg.props.ref.current={getBoundingClientRect:()=>({left:0,top:0,width:400,height:248}),getScreenCTM:()=>({inverse:()=>({})}),createSVGPoint:()=>({matrixTransform(){return{x:this.x,y:this.y};}}),setPointerCapture(){}};
  const hit=find(pointerSvg,n=>n.type==='g'&&n.props.onPointerDown);
  hit.props.onPointerDown({pointerId:1,preventDefault(){}});
  // Drag to the independently specified 52°C / 3000 RPM using the rendered
  // first/last point locations. This survives plot-margin/layout changes.
  const firstPoint=find(pointerSvg,n=>n.props?.['data-fan-point']===1).props;
  const lastPoint=find(pointerSvg,n=>n.props?.['data-fan-point']===8).props;
  const clientX=firstPoint.cx+(52-curve[0][0])/(curve[7][0]-curve[0][0])*(lastPoint.cx-firstPoint.cx);
  edited=[];pointerSvg.props.onPointerMove({pointerId:1,clientX,clientY:firstPoint.cy});
  assert.deepEqual(json(edited).map(([axis,,point])=>[axis,point]),[[0,0],[1,0]],'Pointer drag keeps the chosen point and updates both coordinates');
  assert.ok(Math.abs(edited[0][1]-52)<1e-9,'Pointer temperature follows the rendered position');
  assert.equal(edited[1][1],3000,'Pointer speed follows the rendered position');
  find(pointerSvg,n=>n.type==='g'&&n.props.children?.[0]?.props?.['data-fan-point']===8).props.onPointerDown({pointerId:2,preventDefault(){}});
  edited=[];pointerSvg.props.onPointerMove({pointerId:2,clientX:lastPoint.cx,clientY:firstPoint.cy});
  assert.deepEqual(json(edited).map(([axis,,point])=>[axis,point]),[[0,7],[1,7]],'Point 8 can be dragged; editPoint keeps it at 100°C');
  pointerSvg.props.onLostPointerCapture();edited=[];
  pointerSvg.props.onPointerMove({pointerId:1,clientX:100,clientY:100});
  assert.equal(edited.length,0,'Losing capture must end a drag before mouse hover can edit again');
  const b=event(2);graphics.props.onCancelButton(b);assert.ok(b.prevented && b.stopped,'B exits steering without leaving module');
  graphics=frame(g,props);assert.equal(graphics.props.onCancelButton,undefined,'Next B follows native navigation');
  assert.equal(graphics.props.onGamepadFocus,undefined,'Focus alone does not enter edit mode');
  assert.equal(editing(graphics),false);
  graphics.props.onOKButton(event(1));graphics=frame(g,props);
  assert.equal(editing(graphics),true,'A explicitly enters controller editing');
  graphics.props.onGamepadBlur(event(0));graphics=frame(g,props);assert.equal(graphics.props.onGamepadDirection,undefined,'Blur exits edit mode');
  props.status={...props.status,receivedAt:96000};graphics=frame(g,props);
  assert.equal(find(graphics,n=>n.props?.['data-fan-live-marker']),undefined,'Stale sample removes marker');g.unmount();

  const wide=harness();let wideEdits=[];
  const wideProps={...props,status:{...initial,receivedAt:100000},fullscreen:true,selected:1,edit:(...args)=>wideEdits.push(args)};
  const wideTree=frame(wide,wideProps),wideSvg=find(wideTree,n=>n.type==='svg');
  const metrics=wide.exports.graphLayout(true,800,300),span=metrics.width-metrics.left-metrics.right,rise=metrics.bottom-metrics.top;  // the frame before it is measured
  wideSvg.props.ref.current={getBoundingClientRect:()=>({left:40,top:60,width:1200,height:450}),getScreenCTM:()=>({inverse:()=>({})}),createSVGPoint:()=>({matrixTransform(){return{x:(this.x-40)/1.5,y:(this.y-60)/1.5};}}),setPointerCapture(){}};
  const wideHit=find(wideSvg,n=>n.type==='g'&&n.props.children[0].props['data-fan-point']===2);
  wideHit.props.onPointerDown({pointerId:7,preventDefault(){}});
  wideSvg.props.onPointerMove({pointerId:7,clientX:40+1.5*(metrics.left+56*span/100),clientY:60+1.5*(metrics.bottom-2999/4800*rise)});
  assert.ok(Math.abs(wideEdits[0][1]-56)<1e-9,'Fullscreen inverse transform uses the whole 0–100°C span');
  assert.deepEqual(json(wideEdits).map(([axis,value,point])=>[axis,Math.round(value),point]),[[0,56,1],[1,2999,1]],'Fullscreen pointer maps scaled screen coordinates to the chosen one-RPM edit before neighbour clamping');
  wideSvg.props.onPointerCancel();wideEdits=[];
  wideSvg.props.onPointerMove({pointerId:7,clientX:100,clientY:100});assert.equal(wideEdits.length,0,'Cancelled fullscreen drag cannot edit');wide.unmount();
  const full=harness();let closed=0;const fullProps={fullscreen:true,onClose:()=>closed++};
  let fullTree=full.render(undefined,fullProps);
  await flush();fullTree=full.render(undefined,fullProps);
  assert.ok(find(fullTree,n=>n.type==='DialogBody'));assert.ok(find(fullTree,n=>n.type==='DialogFooter'));
  for(const attr of ['data-fan-controls','data-fan-footer'])assert.equal(find(fullTree,n=>n.props?.[attr]).props['flow-children'],'row','Horizontal controls use native horizontal focus flow');
  assert.equal(find(fullTree,n=>n.type==='DialogButton'&&n.props.children==='Quick edit with controller'),undefined);
  assert.equal(find(fullTree,n=>n.type===full.exports.CurveGraph).props.fullscreen,true,'The fullscreen view keeps the same editable graph');
  const units=find(fullTree,n=>n.type==='Dropdown'&&n.props.menuLabel==='Speed unit');units.props.onChange({data:'percent'});await flush();fullTree=full.render(undefined,fullProps);
  assert.equal(full.getState().settings.display_unit,'percent','Dedicated dialog retains persistent units');
  find(fullTree,n=>n.type==='DialogButton'&&n.props.children==='Back to Fan Control').props.onClick();assert.equal(closed,1);full.unmount();

  const blocked=harness({...initial,ownership:{blocked:true,state:'unavailable',reason:'Another process owns raw EC ports.'}});
  blocked.render();await flush();tree=blocked.render();assert.equal(label(tree,'Enable fan control').props.disabled,true);
  assert.match(label(tree,'Enable fan control').props.description,/Another process/);
  const takeOver=button(tree,'Take over fan control');assert.equal(takeOver.props.disabled,false,'a blocked, off Fan Control offers one attempt');
  takeOver.props.onClick();await flush();tree=blocked.render();
  assert.deepEqual(blocked.calls.filter(c=>c.name==='fan_set_enabled').at(-1).args,[true,true]);
  assert.equal(find(tree,n=>n.type==='ButtonItem'&&n.props.children==='Take over fan control'),undefined,'no take-over while Fan Control is on');
  blocked.unmount();
  const free=harness();free.render();await flush();tree=free.render();
  assert.equal(find(tree,n=>n.type==='ButtonItem'&&n.props.children==='Take over fan control'),undefined,'nothing to take over when the fan is free');
  free.unmount();
  {
    const draft=harness();draft.render();await flush();let view=draft.render();
    find(view,n=>n.type===draft.exports.CurveGraph).props.edit(1,4000,0);view=draft.render();
    assert.equal(label(view,'Enable fan control').props.disabled,true,'turning on waits for the curve draft');
    assert.equal(label(view,'Enable fan control').props.description,'Save or discard your curve changes first.');
    draft.unmount();
    const review=harness({...initial,needs_curve_review:true});review.render();await flush();view=review.render();
    assert.equal(label(view,'Enable fan control').props.description,'Review and save the curve first.');review.unmount();
    const last=harness();last.render();await flush();view=last.render();
    const rows=walk(view).filter(n=>['ButtonItem','ToggleField','DropdownItem','Field'].includes(n.type));
    assert.equal(rows.at(-1).props.label,'Show fan speed as percentage','the page ends with an always-enabled row');
    assert.equal(rows.at(-1).props.disabled,undefined);last.unmount();
  }
  const recovered=harness();recovered.render();await flush();recovered.render();
  recovered.setRead(()=>Promise.reject(Error('transient read reset')));recovered.poll();await flush();
  tree=recovered.render();assert.match(find(tree,n=>n.props?.['data-fan-summary']).props.children[0].props.children,/APU —/,'a failed read shows no stale numbers');
  recovered.setRead(null);recovered.poll();await flush();tree=recovered.render();
  assert.match(find(tree,n=>n.props?.['data-fan-summary']).props.children[0].props.children,/APU 44.5/);
  label(tree,'Curve').props.onChange({data:'silent'});tree=recovered.render();
  recovered.failSave(true);button(tree,'Assign curve to Silent').props.onClick();await flush();tree=recovered.render();
  assert.match(button(tree,'Assign curve to Silent').props.description,/save rejected/);
  recovered.poll();await flush();tree=recovered.render();
  assert.match(button(tree,'Assign curve to Silent').props.description,/save rejected/,'Background read recovery does not erase a rejected user mutation');
  recovered.unmount();
  const expire=harness();expire.render();await flush();tree=expire.render();
  let pendingResolve;expire.setRead(()=>new Promise(r=>pendingResolve=r));expire.poll();await flush();
  expire.advance(3000);tree=expire.render();assert.match(find(tree,n=>n.props?.['data-fan-summary']).props.children[0].props.children,/APU —/);
  expire.hide();const count=expire.calls.length;pendingResolve(initial);await flush();assert.equal(expire.calls.length,count);expire.unmount();
  const late=harness();late.render();await flush();let end;late.setRead(()=>new Promise(r=>end=r));const pending=late.exports.getFanState();await flush();
  late.advance(3000);end(json(initial));assert.match(late.exports.fanSummary(await pending),/APU —/);late.unmount();
  const queued=harness();queued.render();await flush();const callbacks=[...queued.timers.values()].map(t=>t.fn),countQ=queued.calls.length;
  queued.hide();callbacks.forEach(fn=>fn());await flush();assert.equal(queued.calls.length,countQ);
  await assert.rejects(queued.exports.getFanState(()=>false),/no longer visible/);queued.unmount();
  const paused=json(initial);paused.settings.enabled=true;paused.telemetry={active:false,automatic:true};paused.error='Fan Control paused; resuming automatically.';
  assert.match(late.exports.fanSummary(paused),/Paused, resuming automatically$/,'a paused or retrying session never claims a custom curve');
  paused.telemetry.active=true;paused.error='';assert.match(late.exports.fanSummary(paused),/Global curve$/);
  // The status table, top-down, from fields the backend already returns.
  const status=(change,startingFor)=>{const s=json(initial);change(s);return late.exports.fanStatus(s,startingFor);};
  const cases=[
    [s=>{s.supported=false;s.error='Unsupported firmware.';},['Not available on this console','Unsupported firmware.']],
    [s=>{s.settings.enabled=true;s.error='EC busy.';},['Paused, resuming automatically','No action needed.']],
    [s=>{s.settings.enabled=true;},['Starting your curve…','No action needed.']],
    [s=>{s.settings.enabled=true;},['Starting your curve…','Still starting. Turn Fan Control off and on to retry.'],30000],
    [s=>{s.error='Fan stalled.';},['Turned off after an error','Fan stalled. Turn on to try again.']],
    [s=>{s.error='Fan override changed.';s.ownership={blocked:true,state:'foreign_owner',reason:'LeGo2 (pid 7) is using the fan controller.'};},
      ['Turned off after an error','Fan override changed. LeGo2 (pid 7) is using the fan controller. Close or uninstall it, then turn Fan Control on.']],
    [s=>{s.error='hhd (pid 7) is using the fan controller.';s.ownership={blocked:true,state:'foreign_owner',reason:s.error};},
      ['Turned off after an error','hhd (pid 7) is using the fan controller. Close or uninstall it, then turn Fan Control on.']],
    [s=>{s.error='Fan stalled.';s.ownership={blocked:true,state:'unavailable',reason:'EC busy.'};},['Turned off after an error','Fan stalled. Use Take over fan control to try again.']],
    [s=>{s.ownership={blocked:true,state:'foreign_owner',reason:'Another driver (legion_ec) is using the fan controller.'};},['Another app controls the fan','Another driver (legion_ec) is using the fan controller.']],
    [s=>{s.ownership={blocked:true,state:'unavailable',reason:'Passive fan reading exceeded its time budget.'};},['Fan reading unavailable','Passive fan reading exceeded its time budget.']],
    [s=>{s.settings.enabled=true;s.telemetry.active=true;s.active_curve='max';},['Maximum TDP curve','Turn off to return the fan to automatic.']],
    [s=>{s.readings.automatic=false;},['Another app controls the fan','Turn on Fan Control to take the fan over.']],
    [s=>{s.telemetry.automatic=false;},['Returning fan to automatic…','No action needed.']],
    [s=>{s.settings.assign_tdp_presets=false;},['Automatic','Turn on to use your saved curve.']],
    [()=>{},['Automatic','Turn on to use your saved curve, or the one of the TDP preset in use.']],
  ];
  for(const [change,[headline,detail],startingFor] of cases){const r=status(change,startingFor);assert.deepEqual([r.headline,r.detail||undefined],[headline,detail],headline);}
  assert.equal(late.exports.fanSummary(undefined),'APU — · — RPM · Reading fan…');
  // The page opens on the curve that runs, and a later change of the preset never moves it.
  const running=json(initial);running.settings.enabled=true;running.telemetry={active:true,automatic:false};running.active_curve='silent';
  running.settings.presets={silent:curve.map(([t,r],i)=>[t,i?r:2900])};
  const opens=harness(running);opens.render();await flush();let ot0=opens.render();
  assert.equal(label(ot0,'Curve').props.selectedOption,'silent');
  assert.equal(find(ot0,n=>n.type===opens.exports.CurveGraph).props.curve[0][1],2900);
  opens.foreign(s=>{s.active_curve='global';});opens.poll();await flush();
  assert.equal(label(opens.render(),'Curve').props.selectedOption,'silent');opens.unmount();
  const idle=harness({...running,settings:{...running.settings,enabled:false}});idle.render();await flush();
  assert.equal(label(idle.render(),'Curve').props.selectedOption,'global','with the fan off no curve runs');idle.unmount();
  // Both switches say why they wait for the curve.
  const waits=harness();waits.render();await flush();let wt=waits.render();
  assert.match(text(label(wt,'Assign curves to TDP presets').props.description),/Works only while TDP control is on\.$/);
  find(wt,n=>n.type===waits.exports.CurveGraph).props.edit(0,51,0);wt=waits.render();
  for(const name of ['Enable fan control','Assign curves to TDP presets'])
    assert.equal(text(label(wt,name).props.description),'Save or discard your curve changes first.');
  waits.foreign(s=>{s.needs_curve_review=true;});waits.poll();await flush();wt=waits.render();
  assert.equal(text(label(wt,'Assign curves to TDP presets').props.description),'Review and save the curve first.');waits.unmount();
  // A fault turned the fan off by itself: that changed no curve, so the drafts of all scopes stay saveable.
  const crashed=harness({...initial,settings:{...initial.settings,enabled:true}});crashed.render();await flush();let ct=crashed.render();
  find(ct,n=>n.type===crashed.exports.CurveGraph).props.edit(0,51,0);ct=crashed.render();
  label(ct,'Curve').props.onChange({data:'silent'});ct=crashed.render();
  find(ct,n=>n.type===crashed.exports.CurveGraph).props.edit(0,52,0);ct=crashed.render();
  crashed.foreign(s=>{s.settings.enabled=false;s.settings.revision++;s.error='Fan watchdog stopped.';});
  crashed.poll();await flush();ct=crashed.render();
  assert.equal(label(ct,'Enable fan control').props.checked,false);
  button(ct,'Assign curve to Silent').props.onClick();await flush();ct=crashed.render();
  assert.equal(crashed.getState().settings.presets.silent?.[0][0],52,'A draft is saved after a fault');
  label(ct,'Curve').props.onChange({data:'global'});ct=crashed.render();
  button(ct,'Save global curve').props.onClick();await flush();ct=crashed.render();
  assert.equal(crashed.getState().settings.global_curve[0][0],51);crashed.unmount();
  // A curve can be saved although the fan refused it: it is no draft any more, and the other drafts stay saveable.
  const kept=harness({...initial,settings:{...initial.settings,enabled:true}});kept.render();await flush();let kt=kept.render();
  find(kt,n=>n.type===kept.exports.CurveGraph).props.edit(0,51,0);kt=kept.render();
  label(kt,'Curve').props.onChange({data:'silent'});kt=kept.render();
  find(kt,n=>n.type===kept.exports.CurveGraph).props.edit(0,52,0);kt=kept.render();
  const refused=json(find(kt,n=>n.type===kept.exports.CurveGraph).props.curve);
  kept.failSave(true);button(kt,'Assign curve to Silent').props.onClick();await flush();kept.failSave(false);
  kept.foreign(s=>{s.settings.presets.silent=refused;s.settings.enabled=false;s.settings.revision++;s.error='The fan refused the curve.';});
  kept.poll();await flush();kt=kept.render();
  assert.equal(button(kt,'Assign curve to Silent'),undefined,'what is saved is not a draft');
  find(kt,n=>n.type===kept.exports.CurveGraph).props.edit(0,53,0);kt=kept.render();
  button(kt,'Assign curve to Silent').props.onClick();await flush();kt=kept.render();
  assert.equal(kept.getState().settings.presets.silent[0][0],53,'and can be edited and saved again');
  label(kt,'Curve').props.onChange({data:'global'});kt=kept.render();
  button(kt,'Save global curve').props.onClick();await flush();
  assert.equal(kept.getState().settings.global_curve[0][0],51,'a change of another curve does not lock this draft');kept.unmount();
  // The full screen editor hands back also the revision that moved on under its draft.
  const page=harness({...initial,settings:{...initial.settings,enabled:true}});page.render();await flush();
  button(page.render(),'Full screen curve editor').props.onClick();page.render();
  const shown=page.getModal(),dialog=harness(page.getState());
  const dialogProps={fullscreen:true,initialEditor:shown.node.props.initial,onEditorChange:shown.node.props.onResult};
  dialog.render(undefined,dialogProps);await flush();let ft=dialog.render(undefined,dialogProps);
  find(ft,n=>n.type===dialog.exports.CurveGraph).props.edit(0,51,0);ft=dialog.render(undefined,dialogProps);
  find(ft,n=>n.type==='DialogButton'&&n.props.children==='Save global curve').props.onClick();await flush();ft=dialog.render(undefined,dialogProps);
  find(ft,n=>n.type===dialog.exports.CurveGraph).props.edit(0,52,0);dialog.render(undefined,dialogProps);
  dialog.foreign(s=>{s.settings.enabled=false;s.settings.revision++;s.error='Fan watchdog stopped.';});
  dialog.poll();await flush();dialog.render(undefined,dialogProps);
  page.foreign(s=>Object.assign(s,dialog.getState()));
  shown.Close();page.render();await flush();let pt=page.render();
  button(pt,'Save global curve').props.onClick();await flush();
  assert.equal(page.getState().settings.global_curve[0][0],52,'A draft from the editor is saved after a fault');page.unmount();dialog.unmount();
  // The editor is closed before its save is answered, and the page goes on editing.
  const left=harness();left.render();await flush();button(left.render(),'Full screen curve editor').props.onClick();left.render();
  const closing=left.getModal(),quick=harness(left.getState());
  const quickProps={fullscreen:true,initialEditor:closing.node.props.initial,onEditorChange:closing.node.props.onResult};
  quick.render(undefined,quickProps);await flush();let qt=quick.render(undefined,quickProps);
  find(qt,n=>n.type===quick.exports.CurveGraph).props.edit(0,51,0);qt=quick.render(undefined,quickProps);
  find(qt,n=>n.type==='DialogButton'&&n.props.children==='Save global curve').props.onClick();
  closing.Close();quick.unmount();left.render();await flush();
  find(left.render(),n=>n.type===left.exports.CurveGraph).props.edit(0,52,0);left.render();
  assert.equal(quick.getState().settings.global_curve[0][0],51);left.foreign(s=>Object.assign(s,quick.getState()));
  left.poll();await flush();button(left.render(),'Save global curve').props.onClick();await flush();
  assert.equal(left.getState().settings.global_curve[0][0],52,'The curve the editor saved is not a change elsewhere');left.unmount();
  // A reading that comes before an edit is drawn does not drop it.
  let early;
  for(const change of [
    tree=>find(tree,n=>n.type===early.exports.CurveGraph).props.edit(0,51,0),
    tree=>label(tree,'Starting curve').props.onChange({data:'aggressive'}),
  ]){
    early=harness();early.render();await flush();const drawn=early.render();
    early.poll();change(drawn);await flush();const after=early.render();
    const points=json(find(after,n=>n.type===early.exports.CurveGraph).props.curve);
    assert.notDeepEqual(points,curve,'The edit stays');
    assert.ok(button(after,'Save global curve'));
    button(after,'Save global curve').props.onClick();await flush();
    assert.deepEqual(early.getState().settings.global_curve,points);early.unmount();
  }
  // The editor opens while the console is one change ahead that did not touch the curve.
  const ahead=harness();ahead.render();await flush();let at=ahead.render();
  find(at,n=>n.type===ahead.exports.CurveGraph).props.edit(0,51,0);at=ahead.render();
  button(at,'Full screen curve editor').props.onClick();ahead.render();
  const opened=ahead.getModal(),large=harness(ahead.getState());
  large.foreign(s=>{s.settings.display_unit='percent';s.settings.revision++;});
  const largeProps={fullscreen:true,initialEditor:opened.node.props.initial,onEditorChange:opened.node.props.onResult};
  large.render(undefined,largeProps);await flush();at=large.render(undefined,largeProps);
  find(at,n=>n.type==='DialogButton'&&n.props.children==='Save global curve').props.onClick();await flush();
  assert.equal(large.getState().settings.global_curve[0][0],51,'The draft is saved');large.unmount();ahead.unmount();
  // The fan refused a curve that was saved, and it is edited again before the next reading.
  const again=harness();again.render();await flush();let gt=again.render();
  find(gt,n=>n.type===again.exports.CurveGraph).props.edit(0,51,0);gt=again.render();
  const sent=json(find(gt,n=>n.type===again.exports.CurveGraph).props.curve);
  again.failSave(true);button(gt,'Save global curve').props.onClick();await flush();again.failSave(false);gt=again.render();
  again.foreign(s=>{s.settings.global_curve=sent;s.settings.revision++;s.error='The fan refused the curve.';});
  find(gt,n=>n.type===again.exports.CurveGraph).props.edit(0,52,0);again.render();
  again.poll();await flush();gt=again.render();
  button(gt,'Save global curve').props.onClick();await flush();
  assert.equal(again.getState().settings.global_curve[0][0],52,'Nobody else changed the curve');again.unmount();
  // Once the sent curve was seen saved, the one before it, put back elsewhere, is a change that must not be lost.
  const back=harness();back.render();await flush();let bt=back.render();
  const point=(tree,t)=>find(tree,n=>n.type===back.exports.CurveGraph).props.edit(0,t,0);
  point(bt,51);bt=back.render();const mine=json(find(bt,n=>n.type===back.exports.CurveGraph).props.curve);
  back.failSave(true);button(bt,'Save global curve').props.onClick();await flush();back.failSave(false);
  point(back.render(),52);back.render();
  for(const saved of [mine,curve]){back.foreign(s=>{s.settings.global_curve=json(saved);s.settings.revision++;});back.poll();await flush();bt=back.render();}
  button(bt,'Save global curve').props.onClick();await flush();
  assert.match(button(back.render(),'Save global curve').props.description,/CAS revision/);
  assert.equal(back.getState().settings.global_curve[0][0],50);back.unmount();
  // Own ON/OFF bumps the revision without CAS; unsaved drafts (current and other scopes) must stay saveable.
  const on=json(initial);on.settings.enabled=true;on.telemetry={active:true,automatic:false};
  const own=harness(on);own.render();await flush();let ot=own.render();
  find(ot,n=>n.type===own.exports.CurveGraph).props.edit(1,1600,0);ot=own.render();
  label(ot,'Curve').props.onChange({data:'silent'});ot=own.render();
  find(ot,n=>n.type===own.exports.CurveGraph).props.edit(1,1700,0);ot=own.render();
  assert.equal(label(ot,'Enable fan control').props.disabled,false,'Turning off is never blocked by an unsaved curve');
  label(ot,'Enable fan control').props.onChange(false);await flush();ot=own.render();
  assert.equal(own.getState().settings.enabled,false);
  button(ot,'Assign curve to Silent').props.onClick();await flush();ot=own.render();
  assert.equal(own.getState().settings.presets.silent?.[0][1],1700,'Own disable must not make the current draft unsaveable');
  label(ot,'Curve').props.onChange({data:'global'});ot=own.render();
  button(ot,'Save global curve').props.onClick();await flush();ot=own.render();
  assert.equal(own.getState().settings.global_curve[0][1],1600,'Own disable must not make other scope drafts unsaveable');own.unmount();
  // A foreign curve save the panel has not polled yet is still refused after the toggle.
  const raced=harness(on);raced.render();await flush();let rt=raced.render();
  find(rt,n=>n.type===raced.exports.CurveGraph).props.edit(1,1600,0);rt=raced.render();
  raced.foreign(s=>{s.settings.global_curve[0][1]=2222;s.settings.revision++;});
  label(rt,'Enable fan control').props.onChange(false);await flush();rt=raced.render();
  button(rt,'Save global curve').props.onClick();await flush();rt=raced.render();
  assert.match(button(rt,'Save global curve').props.description,/CAS revision/,'A concurrent curve change is never overwritten');
  assert.equal(raced.getState().settings.global_curve[0][1],2222);
  assert.equal(find(rt,n=>n.type===raced.exports.CurveGraph).props.curve[0][1],1600,'The refused draft is preserved');raced.unmount();
  {const g=harness();let check;const props={guardLeave:fn=>{check=fn;}};g.render(undefined,props);await flush();let t=g.render(undefined,props);
    assert.equal(check(),null,'nothing unsaved: leaving the page asks nothing');
    find(t,n=>n.type===g.exports.CurveGraph).props.edit(0,51,0);t=g.render(undefined,props);
    assert.match(check(),/unsaved curve changes are lost/,'an unsaved curve makes leaving ask first');
    button(t,'Discard changes').props.onClick();t=g.render(undefined,props);assert.equal(check(),null,'discarded: nothing to ask');
    g.unmount();assert.equal(check,null,'an unmounted page leaves no check behind');}
  for(const [name,call] of [['Enable fan control','fan_set_enabled'],['Assign curves to TDP presets','fan_save_assignment_mode'],
    ['Show fan speed as percentage','fan_save_unit']]){
    const h=harness(initial,call);h.render();await flush();
    const toggle=()=>label(h.render(),name).props,was=toggle().checked;
    toggle().onChange(!was);assert.equal(toggle().checked,!was,'as pressed until the answer');await flush();
    assert.deepEqual([toggle().checked,toggle().description],[was,'refused'],`a refused ${name} goes back`);h.unmount();
  }
  console.log('Fan v3: eight points, ordered 0–100°C temperatures/monotonic RPM, zero/deadband, units, dirty scopes, CAS/failures/late reads, graph buttons, full-screen parent pause, conflict block, expiry and hidden cleanup passed.');
});
