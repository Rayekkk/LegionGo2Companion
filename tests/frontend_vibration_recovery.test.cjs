// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Execute the actual TSX with controlled RPC completion and browser timers.
const { assert, run, settle: wait, deferred, mount: load } = require('./legion_harness.cjs');
const settle = () => wait(24);
const values = { level: 2, mode: 1, touchpadIntensity: 2, touchpadEnabled: true };
// A backend refusal (D2) with the state it carries; every other fixture is the state of an accepted call.
const refused = (error, state) => ({ ok: false, error, ...(state ? { state } : {}) });
const settings = (app = '0', level = 2, overwrite = false) => ({ settings: { ...values, level }, app_id: app, profile_id: overwrite ? app : '0', overwrite });
const base = {
  vibe_is_ready: { ready: true, error: '' }, vibe_get_settings: settings(),
  vibe_get_driver_status: { found: true, paths: ['fixture'] },
  vibe_get_capabilities: { mode: ['fps', 'racing'] },
};
function mount(responses = {}, appid = 0) {
  const toasts = [], router = { MainRunningApp: appid ? { appid, display_name: `Game ${appid}` } : null };
  const h = load('vibration.tsx', { component: 'Tested', append: 'export { LGoVibeControl as Tested, AppWatcher };', clock: 100000,
    window: { SleepManager: { RegisterForNotifyResumeFromSuspend() { return () => {}; } } },
    ui: { Router: router, findModuleExport() {} }, api: { toaster: { toast: item => toasts.push(item) } },
    // Preserve explicit false replies; a falsy fixture is not a successful RPC.
    responses: { ...base, ...responses } });
  return {
    calls: h.calls, timers: h.timers, toasts, responses: h.responses, getOverviewSettings: () => h.exports.getVibrationSettings(),
    get writes() { return h.writes; },
    render: () => h.render(), hide: h.hide, show: h.show, flush: h.flushTimeouts,
    startWatcher() { h.exports.AppWatcher.start(); },
    async game(app) { router.MainRunningApp = app ? { appid: app, display_name: `Game ${app}` } : null; await h.exports.AppWatcher.check(); },
    async heartbeat() { h.advance(6001); await h.exports.AppWatcher.check(); },
    unmount() { h.unmount(); h.exports.AppWatcher.stop(); },
    remount: () => h.remount(),
  };
}
function find(node, label, type) {
  if (!node || typeof node !== 'object') return;
  if (type === 'ButtonItem' ? node.type === type && node.props?.children === label : node.props?.label === label) return node;
  for (const child of Array.isArray(node) ? node : [node.props?.children]) { const match = find(child, label, type); if (match) return match; }
}
const button = (tree, label) => find(tree, label, 'ButtonItem');
const use = tree => find(tree, 'Settings for Game 111') ?? find(tree, 'Settings for Game 222');
const useOf = tree => use(tree).props;
const count = (h, name) => h.calls.filter(call => call.name === name).length;
async function ready(h) { h.render(); await settle(); return h.render(); }
run(async () => {
  // Gestures which outlive the debounce window must also coalesce while a
  // previous hardware write is pending. Closing still commits the final edit.
  for (const failed of [false, true]) {
    const first = deferred(); let writes = 0;
    const h = mount({ vibe_set_intensity: level => ++writes === 1 ? first.promise : { ...settings('0', level) } });
    await ready(h);
    for (const level of [0, 1, 2, 3, 1, 2, 0]) {
      const slider = find(h.render(), 'Vibration strength'); assert.equal(slider.props.disabled, false);
      slider.props.onChange(level); h.flush(); await settle();
    }
    find(h.render(), 'Vibration strength').props.onChange(3); h.unmount(); await settle();
    assert.equal(writes, 1);
    if (failed) first.reject(Error('old write failed')); else first.resolve({ ...settings('0', 0) });
    for (let i = 0; i < 20; i++) await settle();
    assert.deepEqual(h.calls.filter(c => c.name === 'vibe_set_intensity').map(c => c.args[0]), [0, 3]);
    assert.equal(h.toasts.length, 0, 'An obsolete failure cannot replace the latest accepted edit.');
  }
  {
    const first = deferred(), order = []; let writes = 0;
    const h = mount({
      vibe_set_intensity: level => { order.push(['level', level]); return ++writes === 1 ? first.promise : { ...settings('0', level) }; },
      vibe_set_rumble_mode: mode => { order.push(['mode', mode]); return { settings: { ...values, mode } }; },
      vibe_reset_to_default: () => { order.push(['reset']); return { settings: values }; },
    });
    await ready(h);
    for (const [label, value] of [['Vibration strength', 0], ['Vibration mode', 0], ['Vibration strength', 1], ['Vibration mode', 1], ['Vibration strength', 3]]) {
      find(h.render(), label).props.onChange(value); h.flush(); await settle();
    }
    const reset = button(h.render(), 'Restore defaults').props.onClick(); await settle();
    first.resolve({ ...settings('0', 0) }); await reset; await settle();
    assert.deepEqual(order, [['level', 0], ['mode', 1], ['level', 3], ['reset']], 'Each field keeps its latest value before the reset barrier.');
    find(h.render(), 'Vibration strength').props.onChange(1); h.flush(); await settle();
    assert.deepEqual(order.at(-1), ['level', 1], 'A new edit after reset is applied normally.'); h.unmount();
  }
  {
    const first = deferred(); let writes = 0;
    const h = mount({ vibe_get_settings: settings('111', 2, true),
      vibe_set_active_app: app => ({ changed: true, ...settings(app, 2, true) }),
      vibe_set_intensity: level => ++writes === 1 ? first.promise : { settings: { ...values, level } },
    }, 111);
    await ready(h); h.startWatcher(); await settle();
    for (const level of [0, 1]) { find(h.render(), 'Vibration strength').props.onChange(level); h.flush(); await settle(); }
    await h.game(222); find(h.render(), 'Vibration strength').props.onChange(3); h.flush(); await settle();
    first.resolve({ ...settings('111', 0, true) });
    for (let i = 0; i < 10; i++) await settle();
    assert.deepEqual(h.calls.filter(c => c.name === 'vibe_set_intensity').map(c => Array.from(c.args)),
      [[0, '111', '111'], [1, '111', '111'], [3, '222', '222']], 'Coalescing never mixes different profile contexts.'); h.unmount();
  }
  {
    const pending=deferred(),h=mount({vibe_set_intensity:()=>pending.promise});
    find(await ready(h),'Vibration strength').props.onChange(3);h.unmount();await settle();
    const overview=h.getOverviewSettings();await settle();
    assert.equal(count(h,'vibe_get_settings'),1,'The main-menu vibration getter follows saves from the closed page.');
    h.responses.vibe_get_settings=settings('0',3);pending.resolve({...settings('0',3)});
    const current=await overview;assert.equal(current.settings.level,3);assert.equal(count(h,'vibe_get_settings'),2);
  }

  for (const failed of [false,true]) {
    const first=deferred(),second=deferred();
    const h=mount({vibe_set_intensity:()=>first.promise,vibe_set_rumble_mode:()=>second.promise});
    let tree=await ready(h);find(tree,'Vibration strength').props.onChange(3);find(tree,'Vibration mode').props.onChange(0);
    h.unmount();await settle();h.remount();await settle();
    assert.equal(count(h,'vibe_get_settings'),1,'A reopened vibration page waits for all accepted slider saves.');
    first.resolve({...settings('0',3)});await settle();
    assert.equal(count(h,'vibe_set_rumble_mode'),1);
    assert.equal(count(h,'vibe_get_settings'),1,'The second queued save still precedes the initial snapshot.');
    h.responses.vibe_get_settings={...settings('0',3),settings:{...values,level:3,mode:failed?1:0}};
    if(failed)second.reject(new Error('mode change interrupted'));
    else second.resolve({...h.responses.vibe_get_settings});
    await settle();tree=h.render();
    assert.equal(count(h,'vibe_get_settings'),2,'A settled mutation tail immediately admits the new snapshot, including after failure.');
    assert.equal(find(tree,'Vibration strength').props.value,3);assert.equal(find(tree,'Vibration mode').props.value,failed?1:0);
    h.unmount();
  }

  for (const pendingName of ['vibe_get_driver_status','vibe_get_capabilities']) {
    const delayed=deferred();let failed=true;
    const h=mount({vibe_get_settings:()=>{if(failed)throw Error('temporary settings failure');return settings('0',3);},
      [pendingName]:()=>delayed.promise});
    let tree=await ready(h);
    assert.ok(button(tree,'Try again'),'An initial rejection is visible even while another read is pending.');
    failed=false;button(tree,'Try again').props.onClick();h.render();await settle();
    assert.equal(count(h,'vibe_get_settings'),1,'Retry waits for the previous initial snapshot to settle.');
    assert.equal(count(h,pendingName),1,'A retry cannot duplicate an unfinished hardware read.');
    h.responses[pendingName]=base[pendingName];delayed.resolve(base[pendingName]);await settle();tree=h.render();
    assert.equal(count(h,'vibe_get_settings'),2);
    assert.equal(find(tree,'Vibration strength').props.value,3,'The requested retry runs as soon as the preceding attempt finishes.');
    h.unmount();
  }

  for (const metadata of [false,true]) {
    const saved={...values,level:1,mode:0};
    const h=mount({vibe_reset_to_default:refused('hardware disconnected',{settings:saved,
      ...(metadata?{app_id:'0',profile_id:'0',overwrite:false}:{})})});
    await button(await ready(h),'Restore defaults').props.onClick();await settle();
    assert.equal(find(h.render(),'Vibration strength').props.value,1,'Failed hardware apply still displays the settings committed by Reset.');
    assert.equal(find(h.render(),'Vibration mode').props.value,0);
    assert.ok(h.toasts.some(t=>t.title==='Vibration'&&t.body.startsWith('Reset failed: ')),'The hardware failure remains visible.');h.unmount();
  }
  for (const failed of [false,true]) {
    const playing=deferred(),h=mount({vibe_test_vibration:()=>playing.promise});
    const click=button(await ready(h),'Test vibration').props.onClick;
    click();click();await settle();
    assert.equal(count(h,'vibe_test_vibration'),1,'Repeated taps start one vibration test.');
    h.unmount();const writes=h.writes;
    if(failed)playing.reject(new Error('test disconnected'));else playing.resolve({ok:true});
    await settle();assert.equal(h.writes,writes,'A completed vibration test cannot update an unmounted page.');
    click();await settle();assert.equal(count(h,'vibe_test_vibration'),1);
  }
  for (const leave of [false,true]) {
    const writing=deferred(),h=mount({vibe_set_intensity:()=>writing.promise});
    await ready(h);find(h.render(),'Vibration strength').props.onChange(3);
    button(h.render(),'Test vibration').props.onClick();await settle();
    assert.equal(count(h,'vibe_set_intensity'),1,'Testing flushes the latest slider gesture.');
    assert.equal(count(h,'vibe_test_vibration'),0,'The test waits for the current settings to finish saving.');
    if(leave)h.unmount();
    writing.resolve({...settings('0',3)});await settle();
    assert.equal(count(h,'vibe_test_vibration'),leave?0:1,'A queued test is cancelled when its page closes.');
    h.unmount();
  }
  {
    const h=mount({vibe_get_settings:settings('111')},111);const tree=await ready(h);
    const gestures=[()=>find(tree,'Vibration strength').props.onChange(3),
      ()=>useOf(tree).onChange({ data: 'game' }),()=>button(tree,'Restore defaults').props.onClick()];
    h.unmount();const writes=h.writes,calls=h.calls.length;
    gestures.forEach(run=>run());h.flush();await settle();
    assert.equal(h.writes,writes,'Closed vibration controls cannot create new state changes.');
    assert.equal(h.calls.length,calls,'Closed vibration controls cannot start new writes.');
  }
  {
    const writing=deferred(),heartbeat=deferred();let stored=settings('111',1);
    const h=mount({vibe_get_settings:()=>structuredClone(stored),
      vibe_set_active_app:()=>({...stored,changed:false}),vibe_set_intensity:()=>writing.promise},111);
    await ready(h);h.startWatcher();await settle();
    find(h.render(),'Vibration strength').props.onChange(3);h.flush();await settle();
    h.responses.vibe_set_active_app=()=>heartbeat.promise;const checking=h.heartbeat();await settle();
    stored=settings('111',3);writing.resolve({...stored});await settle();
    heartbeat.resolve({...settings('111',1),changed:false});await checking;await settle();
    assert.equal(find(h.render(),'Vibration strength').props.value,3,'heartbeat started during a write cannot undo its completion');h.unmount();
  }
  {
    const old=deferred();const h=mount({vibe_get_settings:settings('111'),
      vibe_set_active_app:id=>({...settings(id,2,id!=='0'),changed:true})},111);
    await ready(h);h.startWatcher();await settle();
    h.responses.vibe_set_active_app=id=>id==='111'?old.promise:({...settings(id,3,true),changed:true});
    const checking=h.heartbeat();await settle();await h.game(222);
    old.resolve({...settings('111'),changed:false});await checking;await settle();
    assert.equal(find(h.render(),'Vibration strength').props.value,3,'new game is delivered immediately after a busy old heartbeat');
    assert.equal(useOf(h.render()).selectedOption, 'game');
    find(h.render(),'Vibration strength').props.onChange(1);h.flush();await settle();
    assert.equal(h.calls.find(c=>c.name==='vibe_set_intensity').args[1],'222');h.unmount();
  }
  for (const action of ['toggle', 'slider']) {
    const oldHeartbeat = deferred(); let stored = settings('111', 1, false);
    const h = mount({
      vibe_get_settings: () => structuredClone(stored),
      vibe_set_active_app: () => ({changed:false,...structuredClone(stored)}),
      vibe_set_profile_overwrite: (_app, enabled) => { stored = settings('111', 2, enabled); return {...structuredClone(stored)}; },
      vibe_set_intensity: level => { stored = {...stored,settings:{...stored.settings,level}}; return {...structuredClone(stored)}; },
    }, 111);
    await ready(h); h.startWatcher(); await settle();
    const captured = structuredClone(stored); h.responses.vibe_set_active_app = () => oldHeartbeat.promise;
    const heartbeat = h.heartbeat(); await settle();
    if (action === 'toggle') await useOf(h.render()).onChange({ data: 'game' });
    else { find(h.render(), 'Vibration strength').props.onChange(3); h.flush(); }
    await settle(); oldHeartbeat.resolve({changed:false,...captured}); await heartbeat; await settle();
    assert.equal(useOf(h.render()).selectedOption, action === 'toggle' ? 'game' : 'global', 'delayed heartbeat cannot undo committed profile scope');
    assert.equal(find(h.render(), 'Vibration strength').props.value, action === 'toggle' ? 2 : 3, 'delayed heartbeat cannot undo a committed slider');
    find(h.render(), 'Vibration strength').props.onChange(0); h.flush(); await settle();
    assert.equal(h.calls.filter(c=>c.name==='vibe_set_intensity').at(-1).args[2], action === 'toggle' ? '111' : '0');
    h.unmount();
  }
  // A reset is ordered after every deferred gesture, so no old timer can undo it.
  let stored = { ...values };
  const reset = mount({
    vibe_set_intensity: level => { stored.level = level; return { settings: { ...stored } }; },
    vibe_set_rumble_mode: mode => { stored.mode = mode; return { settings: { ...stored } }; },
    vibe_reset_to_default: () => { stored = { ...values }; return { settings: { ...stored } }; },
  });
  let tree = await ready(reset);
  find(tree, 'Vibration strength').props.onChange(3); find(tree, 'Vibration mode').props.onChange(0); tree = reset.render();
  const alreadyQueued = [...reset.timers.values()].filter(t => t.kind === 'timeout').map(t => t.fn);
  await button(tree, 'Restore defaults').props.onClick(); await settle(); tree = reset.render();
  assert.equal([...reset.timers.values()].filter(t => t.kind === 'timeout').length, 0);
  assert.deepEqual(reset.calls.filter(call => /^vibe_(set_intensity|set_rumble_mode|reset_to_default)$/.test(call.name)).map(call => call.name),
    ['vibe_set_intensity', 'vibe_set_rumble_mode', 'vibe_reset_to_default']);
  assert.deepEqual(Array.from(reset.calls.find(call => call.name === 'vibe_reset_to_default').args), ['0', '0']);
  assert.equal(stored.level, 2); assert.equal(stored.mode, 1); assert.equal(find(tree, 'Vibration strength').props.value, 2);
  reset.flush(); alreadyQueued.forEach(fn => fn()); await settle(); assert.equal(stored.level, 2);
  assert.equal(count(reset, 'vibe_set_intensity'), 1, 'A cleared callback cannot replay a gesture after Reset'); reset.unmount();

  const coalesced = mount({ vibe_set_intensity: level => ({ settings: { ...values, level } }) });
  tree = await ready(coalesced); find(tree, 'Vibration strength').props.onChange(1);
  const superseded = [...coalesced.timers.values()].find(t => t.kind === 'timeout').fn;
  tree = coalesced.render(); find(tree, 'Vibration strength').props.onChange(3); superseded(); coalesced.flush(); await settle();
  assert.equal(count(coalesced, 'vibe_set_intensity'), 1); assert.equal(coalesced.calls.find(call => call.name === 'vibe_set_intensity').args[0], 3); coalesced.unmount();

  // A reset also waits for a write already in flight, and duplicate activation coalesces.
  const writing = deferred(), order = [];
  const serial = mount({ vibe_set_intensity: () => { order.push('write'); return writing.promise; },
    vibe_reset_to_default: () => { order.push('reset'); return { settings: values }; } });
  tree = await ready(serial); const resetCallback = button(tree, 'Restore defaults').props.onClick;
  find(tree, 'Vibration strength').props.onChange(3); serial.flush(); await settle();
  const one = resetCallback(), two = resetCallback(); await settle(); assert.deepEqual(order, ['write']);
  writing.resolve({ settings: { ...values, level: 3 } }); await one; await two; await settle();
  assert.deepEqual(order, ['write', 'reset']); assert.equal(find(serial.render(), 'Vibration strength').props.value, 2); serial.unmount();

  // Success, rejection payloads and thrown errors from old games cannot change the new page.
  for (const action of ['toggle', 'reset']) for (const result of ['success', 'failure', 'throw']) {
    const delayed = deferred();
    const h = mount({ vibe_get_settings: settings('111', 1, false),
      vibe_set_active_app: app => ({ changed: true, ...settings(app, app === '222' ? 0 : 1, app === '222') }),
      vibe_set_profile_overwrite: () => delayed.promise, vibe_reset_to_default: () => delayed.promise,
    }, 111);
    tree = await ready(h); h.startWatcher(); await settle(); tree = h.render();
    const pending = action === 'toggle' ? useOf(tree).onChange({ data: 'game' }) : button(tree, 'Restore defaults').props.onClick();
    await settle(); await h.game(222); tree = h.render();
    assert.equal(find(tree, 'Vibration strength').props.value, 0); assert.equal(useOf(tree).selectedOption, 'game');
    if (result === 'throw') delayed.reject(Error('old game failed'));
    else if (result === 'success') delayed.resolve({ settings: { ...values, level: 3 }, overwrite: true });
    else delayed.resolve(refused('old game failed', { settings: { ...values, level: 3 }, overwrite: true }));
    await pending; await settle(); tree = h.render();
    assert.equal(find(tree, 'Vibration strength').props.value, 0, `${action}/${result} keeps the new game's values`);
    assert.equal(useOf(tree).selectedOption, 'game', `${action}/${result} keeps the new game's profile enabled`);
    assert.equal(h.toasts.length, 0, `${action}/${result} does not report an old result on the new game`);
    if (action === 'reset') assert.deepEqual(Array.from(h.calls.find(call => call.name === 'vibe_reset_to_default').args), ['111', '0']);
    h.unmount();
  }

  // A first RPC failure hides unconfirmed defaults and supports an explicit retry.
  for (const failed of ['vibe_is_ready', 'vibe_get_settings', 'vibe_get_driver_status']) {
    let reject = true;
    const replies = { vibe_get_settings: settings('0', 0), [failed]: () => {
      if (reject) throw Error(`${failed} disconnected`);
      return failed === 'vibe_get_settings' ? settings('0', 0) : base[failed];
    } };
    const h = mount(replies); tree = await ready(h);
    assert.ok(find(tree, 'Vibration settings unavailable')); assert.ok(button(tree, 'Try again'));
    assert.equal(find(tree, 'Vibration strength'), undefined, 'An unread profile never exposes editable defaults');
    assert.ok(JSON.stringify(tree).includes(`${failed} disconnected`));
    h.hide(); h.show(); await settle(); assert.equal(count(h, failed), 1, 'Reopening does not start a duplicate failed read');
    reject = false; const retry = button(tree, 'Try again').props.onClick; retry(); retry();
    h.render(); await settle(); tree = h.render();
    assert.equal(count(h, failed), 2, 'Repeated retry activation creates one new batch');
    assert.equal(find(tree, 'Vibration strength').props.value, 0); assert.equal(button(tree, 'Try again'), undefined); h.unmount();
  }

  // Slow initialization and heartbeat snapshots cannot roll back a newer game or draft.
  const caps = deferred();
  const initial = mount({ vibe_get_settings: settings('111', 1), vibe_get_capabilities: () => caps.promise,
    vibe_set_active_app: app => ({ changed: true, ...settings(app, app === '222' ? 0 : 1, true) }),
  }, 111);
  initial.render(); await settle(); initial.startWatcher(); await settle(); await initial.game(222);
  caps.resolve({ mode: ['fps', 'racing'] }); await settle(); tree = initial.render();
  assert.equal(find(tree, 'Vibration strength').props.value, 0); initial.unmount();
  const field = deferred();
  const heartbeat = mount({ vibe_get_settings: settings('111', 1, true),
    vibe_set_active_app: app => ({ changed: false, ...settings(app, 1, true) }), vibe_set_intensity: () => field.promise }, 111);
  tree = await ready(heartbeat); heartbeat.startWatcher(); await settle(); tree = heartbeat.render();
  find(tree, 'Vibration strength').props.onChange(3); heartbeat.flush(); await settle(); await heartbeat.heartbeat();
  assert.equal(find(heartbeat.render(), 'Vibration strength').props.value, 3);
  field.resolve({ settings: { ...values, level: 3 } }); await settle();
  assert.equal(find(heartbeat.render(), 'Vibration strength').props.value, 3); heartbeat.unmount();

  // Pending gestures survive both temporary hiding and closing the page.
  for (const leave of ['hide', 'unmount']) {
    const h = mount({ vibe_get_settings: settings('111', 1, true), vibe_set_intensity: { settings: { ...values, level: 3 } } }, 111);
    tree = await ready(h); find(tree, 'Vibration strength').props.onChange(3); h[leave](); if (leave === 'hide') h.flush(); await settle();
    assert.equal(count(h, 'vibe_set_intensity'), 1); assert.deepEqual(Array.from(h.calls.find(call => call.name === 'vibe_set_intensity').args), [3, '111', '111']);
    assert.equal([...h.timers.values()].filter(t => t.kind === 'timeout').length, 0, `no debounce timer survives ${leave}`);
    if (leave === 'hide') h.unmount();
  }
  // A queued browser gesture cannot obscure a same-game toggle failure.
  const switching = deferred();
  const failedSwitch = mount({ vibe_get_settings: settings('111', 1, false),
    vibe_set_profile_overwrite: () => switching.promise }, 111);
  tree = await ready(failedSwitch);
  const gesture = find(tree, 'Vibration strength').props.onChange;
  const toggle = useOf(tree).onChange({ data: 'game' });
  await settle(); tree = failedSwitch.render();
  for (const label of ['Vibration strength', 'Vibration mode', 'Touchpad vibration', 'Touchpad strength'])
    assert.equal(find(tree, label).props.disabled, true);
  gesture(3); failedSwitch.flush(); await settle();
  assert.equal(count(failedSwitch, 'vibe_set_intensity'), 0);
  switching.reject(Error('commit failed')); await toggle; await settle(); tree = failedSwitch.render();
  assert.equal(useOf(tree).selectedOption, 'global');
  assert.equal(find(tree, 'Vibration strength').props.value, 1);
  assert.equal(find(tree, 'Vibration strength').props.disabled, false);
  find(tree, 'Vibration strength').props.onChange(3); failedSwitch.flush(); await settle();
  assert.deepEqual(Array.from(failedSwitch.calls.find(c => c.name === 'vibe_set_intensity').args), [3, '111', '0']);
  failedSwitch.unmount();
  // A hardware failure after a successful commit must adopt the committed scope.
  const savedSwitch = mount({ vibe_get_settings: settings('111', 1, false),
    vibe_set_profile_overwrite: refused('device unplugged', settings('111', 2, true)) }, 111);
  tree = await ready(savedSwitch); await useOf(tree).onChange({ data: 'game' }); await settle(); tree = savedSwitch.render();
  assert.equal(useOf(tree).selectedOption, 'game');
  find(tree, 'Vibration strength').props.onChange(3); savedSwitch.flush(); await settle();
  assert.deepEqual(Array.from(savedSwitch.calls.find(c => c.name === 'vibe_set_intensity').args), [3, '111', '111']);
  savedSwitch.unmount();
  const rejectedField = mount({ vibe_get_settings: settings('111', 1, true),
    vibe_set_intensity: refused('profile changed', settings('111', 2, false)) }, 111);
  tree = await ready(rejectedField); find(tree, 'Vibration strength').props.onChange(3); rejectedField.flush(); await settle();
  tree = rejectedField.render(); assert.equal(useOf(tree).selectedOption, 'global');
  find(tree, 'Vibration strength').props.onChange(1); rejectedField.flush(); await settle();
  assert.deepEqual(Array.from(rejectedField.calls.filter(c => c.name === 'vibe_set_intensity').at(-1).args), [1, '111', '0']);
  rejectedField.unmount();
  {
    // "Settings for <game>" as on TDP and Button mapping: Global keeps the game's own settings in the backend.
    const h = mount({ vibe_get_settings: settings('111', 1, true),
      vibe_set_profile_overwrite: (app, own) => settings(app, own ? 1 : 2, own) }, 111);
    tree = await ready(h);
    assert.equal(use(tree).type, 'DropdownItem');
    assert.equal(useOf(tree).rgOptions.map(option => option.label).join(), 'Global,This game');
    assert.equal(useOf(tree).description, 'Only Game 111 uses these settings.');
    useOf(tree).onChange({ data: 'game' }); await settle();
    assert.equal(count(h, 'vibe_set_profile_overwrite'), 0, 'the same choice changes nothing');
    await useOf(tree).onChange({ data: 'global' }); await settle(); tree = h.render();
    assert.deepEqual(Array.from(h.calls.find(c => c.name === 'vibe_set_profile_overwrite').args), ['111', false, 'Game 111']);
    assert.equal(useOf(tree).selectedOption, 'global');
    assert.equal(useOf(tree).description, 'Game 111 uses Global settings, shared by all games.');
    assert.equal(find(tree, 'Vibration strength').props.value, 2);
    h.unmount();
  }
  // An ambiguous transport failure cannot leave an editor with an unconfirmed scope.
  const unknownSwitch = mount({ vibe_get_settings: settings('111', 1, false),
    vibe_set_profile_overwrite: () => { throw Error('connection lost after commit'); } }, 111);
  tree = await ready(unknownSwitch);
  unknownSwitch.responses.vibe_get_settings = () => { throw Error('resync offline'); };
  await useOf(tree).onChange({ data: 'game' }); await settle(); tree = unknownSwitch.render();
  assert.equal(find(tree, 'Vibration strength'), undefined); assert.ok(button(tree, 'Try again'));
  unknownSwitch.responses.vibe_get_settings = settings('111', 2, true);
  button(tree, 'Try again').props.onClick(); unknownSwitch.render(); await settle(); tree = unknownSwitch.render();
  assert.equal(useOf(tree).selectedOption, 'game'); unknownSwitch.unmount();
  // Presentation must retain native stepped controls and real driver details
  // without issuing hardware mutations when a diagnostic disclosure is opened.
  const endpointPaths = [
    '/sys/devices/pci0000:00/0000:00:08.3/0000:c4:00.0/usb3/3-1/3-1:1.2/0003:17EF:61EB.0002',
    '/sys/devices/pci0000:00/0000:00:08.3/0000:c4:00.0/usb3/3-2/3-2:1.2/0003:17EF:61EB.0003',
  ];
  const presentation = mount({ vibe_get_driver_status: { found: true,
    paths: endpointPaths, method: 'pyudev', ids: '17ef:61eb' } });
  tree = await ready(presentation);
  for (const label of ['Vibration strength', 'Vibration mode', 'Touchpad strength']) {
    const slider = find(tree, label);
    assert.equal(slider.type, 'SliderField'); assert.equal(slider.props.step, 1);
    assert.ok(slider.props.notchLabels.length > 1, `${label} names its steps on the notches`);
  }
  assert.equal(use(tree), undefined, 'no game runs');
  assert.equal(button(tree, 'Test vibration').props.description, 'A short buzz with the current settings.');
  assert.equal(find(tree, 'Endpoints'), undefined);
  const beforeDetails = presentation.calls.length;
  button(tree, 'Show details').props.onClick(); tree = presentation.render();
  const endpoints = find(tree, 'Endpoints');
  const renderedText=node=>node===null || node===undefined || node===false?'':typeof node!=='object'?String(node):
    (Array.isArray(node)?node:[node.props?.children]).map(renderedText).join(' ');
  const endpointText=renderedText(endpoints.props.description);
  for(const endpoint of endpointPaths)assert.ok(endpointText.includes(endpoint),'Every endpoint remains complete regardless of markup or separator');
  // Wrapping is a browser layout concern; checking one inline CSS spelling
  // cannot establish whether a long endpoint fits the native description.
  assert.equal(presentation.calls.length, beforeDetails, 'Presentation disclosure never touches hardware');
  presentation.hide(); presentation.show(); await settle(); tree = presentation.render();
  assert.ok(find(tree, 'Endpoints'), 'QAM visibility does not reset disclosure/navigation');
  button(tree, 'Hide details').props.onClick(); tree = presentation.render();
  assert.equal(find(tree, 'Endpoints'), undefined);
  assert.ok(find(tree, 'Vibration strength')); assert.ok(button(tree, 'Test vibration'));
  presentation.unmount();

  // No controller: the backend keeps the change; the panel shows it with the Desktop app's text. A rejected change
  // shows the value the controller kept.
  for (const [saved, error, body] of [
    [3, 'Controller not connected. The change is saved and applies when it connects.', 'Controller not connected. The change is saved and applies when it connects.'],
    [2, "The change wasn't confirmed. Check the current value.", "Could not apply setting: The change wasn't confirmed. Check the current value."],
  ]) {
    const h = mount({ vibe_set_intensity: () => refused(error, settings('0', saved)) });
    find(await ready(h), 'Vibration strength').props.onChange(3); h.flush(); await settle();
    assert.equal(find(h.render(), 'Vibration strength').props.value, saved);
    assert.deepEqual(h.toasts.map(t => t.body), [body]); h.unmount();
  }
  // A refusal without a state (the module guard) reads as a failed call: its text, and the panel re-reads the profile.
  {
    const h = mount({ vibe_set_intensity: refused('Vibration is turned off in Manage modules.') });
    find(await ready(h), 'Vibration strength').props.onChange(3); h.flush(); await settle();
    assert.deepEqual(h.toasts.map(t => t.body), ['Could not apply setting: Vibration is turned off in Manage modules.']);
    assert.equal(count(h, 'vibe_get_settings'), 2, 'The refused edit re-reads the saved profile.');
    assert.equal(find(h.render(), 'Vibration strength').props.value, 2); h.unmount();
  }
  for (const answer of [{ ok: true }, refused('Intensity is Off - raise it to feel the test')]) {
    const h = mount({ vibe_test_vibration: answer });
    await button(await ready(h), 'Test vibration').props.onClick(); await settle();
    assert.deepEqual(h.toasts.map(t => t.body), answer.ok ? [] : ['Test vibration failed: Intensity is Off - raise it to feel the test']);
    h.unmount();
  }

  // The names and rule both UIs share (src/vibration.tsx and the Desktop ModulePage.qml import the same module).
  const V = await import(require('node:url').pathToFileURL(require('node:path').join(__dirname, '../desktop/native/vibration.mjs')).href);
  assert.deepEqual(V.FALLBACK_MODES.map(V.modeShort), ['FPS', 'Race', 'Std', 'SPG', 'RPG'], 'the panel notches fit the QAM width');
  assert.deepEqual(V.FALLBACK_MODES.map(V.modeLabel), ['FPS', 'Racing', 'Standard', 'SPG', 'RPG']);
  assert.equal(V.modeLabel('turbo_mode'), 'Turbo_mode'); assert.equal(V.modeShort('turbo_mode'), 'Turbo');
  assert.deepEqual([V.LEVELS[2], V.LEVELS_SHORT[2]], ['Medium', 'Med']);
  assert.equal(V.touchpadStrengthEditable({ touchpadEnabled: false }), false, 'touchpad strength waits for touchpad vibration');
  console.log('Vibration recovery: serialized mutations, scoped late replies, retries, stable drafts, save-on-close and failed profile transitions pass.');
});
