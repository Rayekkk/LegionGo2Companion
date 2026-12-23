// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
const { assert, run, settle, find, findButton, harness, rgb } = require('./legion_page_harness.cjs');
run(async () => {
  // Immediate actions must follow already accepted slider edits, including
  // restore/disable actions that would otherwise overtake their debounce.
  for (const action of ['disable', 'restore', 'effect']) {
    const h=harness('rgb.tsx','RgbPage');h.render();h.respond('rgb_get_status',rgb);await settle();
    find(h.render(),'Brightness').props.onChange(90);
    if(action==='disable')find(h.render(),'Enable lighting control').props.onChange(false);
    else if(action==='restore')findButton(h.render(),'Restore original lighting').props.onClick();
    else find(h.render(),'Effect').props.onChange({data:'breathe'});
    await settle();
    const writes=h.calls.filter(c=>c.name!=='rgb_get_status');
    assert.equal(writes[0]?.name,'rgb_set_brightness',`The earlier slider save precedes ${action}.`);
    assert.equal(writes.length,1,'The later operation remains queued until the slider finishes.');
    h.respond('rgb_set_brightness',{ok:true,state:{...rgb,settings:{...rgb.settings,brightness:90}}});await settle();
    const method=action==='disable'?'rgb_set_control_enabled':action==='restore'?'rgb_restore_original':'rgb_set_effect';
    assert.equal(h.calls.at(-1).name,method);
    h.respond(method,{ok:true,state:rgb});await settle();
    for(const [id,t]of [...h.timers])if(t.kind==='timeout'){h.timers.delete(id);t.fn();}
    await settle();assert.equal(h.calls.filter(c=>c.name==='rgb_set_brightness').length,1);
    h.unmount();
  }
  {
    // D2 answers: a refusal with the current status shows its own text; one without status (refused before any
    // change) shows the generic text and re-reads, as a rejected call does.
    const h=harness('rgb.tsx','RgbPage');h.render();h.respond('rgb_get_status',rgb);await settle();
    const reads=()=>h.calls.filter(c=>c.name==='rgb_get_status').length;
    find(h.render(),'Effect').props.onChange({data:'breathe'});await settle();
    h.respond('rgb_set_effect',{ok:false,error:'Enable RGB control first.',state:rgb});await settle();
    assert.equal(h.toasts.at(-1).body,'Enable RGB control first.');assert.equal(reads(),1,'a refusal with its status needs no re-read');
    find(h.render(),'Effect').props.onChange({data:'breathe'});await settle();
    h.respond('rgb_set_effect',{ok:false,error:'This module is disabled. Enable it in Manage modules.'});await settle();
    assert.equal(h.toasts.at(-1).body,'The change could not be confirmed. Reopen Lighting to check the current state.');
    assert.equal(reads(),2,'a refusal without status re-reads it');
    h.unmount();
  }
  for (const [name, call] of [['Enable lighting control', 'rgb_set_control_enabled'], ['Stick lights', 'rgb_set_rings_enabled'],
    ['Power button light', 'rgb_set_power_led']]) {
    const on = { ...rgb, power_led: { supported: true, enabled: true } };
    const h = harness('rgb.tsx', 'RgbPage'); h.render(); h.respond('rgb_get_status', on); await settle();
    const toggle = () => find(h.render(), name).props, was = toggle().checked;
    toggle().onChange(!was); assert.equal(toggle().checked, !was, 'as pressed until the answer'); await settle();
    h.respond(call, { ok: false, error: 'Refused.', state: on }); await settle();
    assert.deepEqual([toggle().checked, toggle().description], [was, 'Refused.'], `a refused ${name} goes back`);
    h.unmount();
  }
  {
    // A brightness edit survives closing the view before its bounded debounce fires.
    const h=harness('rgb.tsx','RgbPage');h.render();h.respond('rgb_get_status',rgb);await settle();
    find(h.render(),'Brightness').props.onChange(73);
    const debounce=[...h.timers.values()].filter(t=>t.kind==='timeout');
    assert.equal(debounce.length,1);
    assert.ok(Number.isFinite(debounce[0].delay)&&debounce[0].delay>0&&debounce[0].delay<=1000,
      'The pending gesture has a bounded debounce, without prescribing its exact tuning.');
    h.unmount();assert.equal([...h.timers.values()].filter(t=>t.kind==='timeout').length,0);await settle();
    assert.deepEqual(h.calls.filter(c=>c.name==='rgb_set_brightness').map(c=>c.args[0]),[73]);
  }
  for(const leave of ['timer','unmount']) {
    const h=harness('rgb.tsx','RgbPage');h.render();
    const breathing={...rgb,settings:{...rgb.settings,effect:'breathe'}};
    h.respond('rgb_get_status',breathing);await settle();
    find(h.render(),'Speed').props.onChange(0);await settle();
    assert.equal(h.calls.filter(c=>c.name==='rgb_set_speed').length,0,'Speed edits debounce before hardware I/O.');
    assert.equal(find(h.render(),'Speed').props.disabled,false,'A speed gesture stays responsive while its timer is pending.');
    for(const t of h.timers.values())if(t.kind==='interval')t.fn();
    await settle();
    assert.equal(h.calls.filter(c=>c.name==='rgb_get_status').length,1,'Polling cannot replace an unsaved speed draft.');
    const obsolete=[...h.timers.values()].find(t=>t.kind==='timeout').fn;
    find(h.render(),'Speed').props.onChange(100);obsolete();await settle();
    assert.equal(h.calls.filter(c=>c.name==='rgb_set_speed').length,0,'Superseded speed timers cannot queue a save.');
    if(leave==='unmount')h.unmount();
    else for(const[id,t]of [...h.timers])if(t.kind==='timeout'){h.timers.delete(id);t.fn();t.fn();}
    await settle();
    const writes=h.calls.filter(c=>c.name==='rgb_set_speed');
    assert.equal(writes.length,1,'Only the final speed is saved, once, including on close.');
    assert.equal(writes[0].args[0],100);
    h.respond('rgb_set_speed',{ok:true,state:{...breathing,settings:{...breathing.settings,speed:100}}});await settle();
    if(leave==='timer')h.unmount();
  }
  {
    const h=harness('rgb.tsx','RgbPage');h.render();h.respond('rgb_get_status',rgb);await settle();
    const tree=h.render(),gestures=[()=>find(tree,'Hue').props.onChange(120),
      ()=>find(tree,'Brightness').props.onChange(80),()=>find(tree,'Enable lighting control').props.onChange(false)];
    h.unmount();const writes=h.writes,calls=h.calls.length;
    gestures.forEach(run=>run());
    for(const [id,t] of [...h.timers])if(t.kind==='timeout'){h.timers.delete(id);t.fn();}
    await settle();assert.equal(h.writes,writes,'Closed RGB controls cannot create new drafts.');
    assert.equal(h.calls.length,calls,'Closed RGB controls cannot start new writes.');
  }
  {
    const h = harness('rgb.tsx', 'RgbPage'); h.render(); h.respond('rgb_get_status', rgb); await settle();
    find(h.render(), 'Hue').props.onChange(120);
    for (const [id,t] of [...h.timers]) if (t.kind==='timeout') { h.timers.delete(id); t.fn(); }
    await settle(); h.reject('rgb_set_color'); await settle();
    find(h.render(), 'Brightness').props.onChange(90);
    for (const [id,t] of [...h.timers]) if (t.kind==='timeout') { h.timers.delete(id); t.fn(); }
    await settle(); h.respond('rgb_set_brightness',{ok:true,state:{...rgb,settings:{...rgb.settings,brightness:90}}});
    await settle(); assert.equal(find(h.render(),'Brightness').props.value,90);
    assert.equal(find(h.render(),'Hue').props.value,rgb.settings.hue,'a failed old draft cannot be resurrected by the next verified result');
    h.unmount();
  }
  {
    const h = harness('rgb.tsx', 'RgbPage'); h.render(); h.respond('rgb_get_status', rgb); await settle();
    find(h.render(), 'Hue').props.onChange(120);
    const oldTimer = [...h.timers.values()].find(t => t.kind === 'timeout').fn;
    find(h.render(), 'Hue').props.onChange(240);
    oldTimer();
    for (const [id, timer] of [...h.timers]) if (timer.kind === 'timeout') { h.timers.delete(id); timer.fn(); }
    await settle();
    assert.equal(h.calls.filter(c => c.name === 'rgb_set_color').length, 1, 'superseded RGB callback cannot enqueue obsolete work');
    assert.equal(h.calls.find(c => c.name === 'rgb_set_color').args[0], 240);
    h.respond('rgb_set_color', {ok:true,state:{...rgb,settings:{...rgb.settings,hue:240}}}); await settle(); h.unmount();
  }
  {
    const h = harness('rgb.tsx', 'RgbPage'); h.render(); h.respond('rgb_get_status', rgb); await settle();
    find(h.render(), 'Hue').props.onChange(120);
    for (const [id, timer] of [...h.timers]) if (timer.kind === 'timeout') { h.timers.delete(id); timer.fn(); }
    await settle();
    find(h.render(), 'Brightness').props.onChange(90);
    h.respond('rgb_set_color', {ok:true,state:{...rgb,settings:{...rgb.settings,hue:120}}}); await settle();
    assert.equal(find(h.render(), 'Brightness').props.value, 90, 'old RGB reply preserves a newer unsaved slider draft');
    for (const [id, timer] of [...h.timers]) if (timer.kind === 'timeout') { h.timers.delete(id); timer.fn(); }
    await settle();
    h.respond('rgb_set_brightness', {ok:true,state:{...rgb,settings:{...rgb.settings,hue:120,brightness:90}}});
    await settle(); assert.equal(find(h.render(), 'Hue').props.value, 120); h.unmount();
  }
  // The rules both UIs share (src/rgb.tsx and the Desktop ModulePage.qml import the same module).
  const R = await import(require('node:url').pathToFileURL(require('node:path').join(__dirname, '../desktop/native/rgb.mjs')).href);
  assert.equal(R.effectsEditable({ control_enabled: true, rings_enabled: false }), false, 'effects wait for the stick lights');
  assert.equal(R.effectsEditable({ control_enabled: false, rings_enabled: true }), false);
  assert.deepEqual([R.speedStep(25), R.speedStep(26), R.speedStep(75)], [0, 50, 100]);
  assert.equal(R.ringsNote({ rgb: { drift: true } }), 'Restoring saved state…');
  assert.equal(R.powerChecked({ settings: { power_led_managed: false }, power_led: { current: false } }), false, 'what the light shows until Companion manages it');
  assert.equal(R.powerNote({ power_led: { supported: false, reason: 'No LED.' } }), 'No LED.');
  console.log('RGB page verified.');
});
