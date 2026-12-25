// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
const { assert, run, mount, find } = require('./legion_harness.cjs');
const rpcCalls = [];
let visible = true, modules = {}, refNode = null;
const h = mount('index.tsx', {
  component: 'TestedContent', ui: { staticClasses: {} },
  append: 'export { Controls as TestedContent, SectionLink as TestedLink, PageHeader as TestedHeader };',
  api: { useQuickAccessVisible: () => visible,
    callable: name => async () => { rpcCalls.push(name); return { version: 'test', blocked: false }; } },
  modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) =>
    k.startsWith('get') ? async () => { rpcCalls.push(k); return {}; } : /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k }) : undefined,
  onRender: tree => { if (refNode) find(tree, n => n.props?.ref).props.ref.current = refNode; },
});
const { UPDATE_WATCH_MS } = mount('@rayek/deckykit/frontend/about').exports;  // the updater's own timer is not the panel's
const timers = { get size() { return h.intervals().filter(t => t.delay !== UPDATE_WATCH_MS).length; } };
let plugin;
// A module page is named by the L1/R1 bar, About and Manage modules by their header.
const shows = (tree, title) => !!find(tree, n => n.props?.title === title && n.props?.onBack)
  || !!find(tree, n => n.props?.tabs?.some(tab => tab.id === n.props.active && tab.title === title));
function render() {
  // Decky 3.2.8 PluginView unmounts content on hide unless alwaysRender is set.
  // Merely changing useQuickAccessVisible in a mounted component misses this.
  if (!visible && !plugin.alwaysRender) { h.reset(); return null; }
  let tree, passes = 0;
  do {
    assert.ok(++passes < 10, 'render loop'); h.changed = false;
    tree = h.render({ modules });
  } while (h.changed);
  return tree;
}
run(async () => {
plugin = h.exports.default();
// Controls consume the compatibility snapshot already read by the parent.
for (let i = 0; i < 16; i++) await Promise.resolve();
for (const title of ['TDP', 'Fan Control', 'Vibration', 'Lighting', 'Button mapping', 'Controller', 'Battery', 'Display', 'Wi-Fi', 'About', 'Manage modules']) {
  const link = find(render(), n => n.props?.title === title && n.props?.onOpen);
  assert.ok(link, `section link: ${title}`); link.props.onOpen();
  for (let cycle = 0; cycle < 3; cycle++) {
    visible = false; render(); visible = true;
    const page = render();
    assert.ok(shows(page, title),
      `${title} must stay open after overlay dismissal or QAM reopening`);
    assert.equal(timers.size, 0, 'overview must not poll while a section is open');
  }
  find(render(), n => n.props?.onBack).props.onBack();
  const returned = find(render(), n => n.props?.title === title && n.props?.onOpen);
  assert.ok(returned, 'explicit back works');
  assert.equal(returned.props.focus, true, 'back restores the selected native module row');
  assert.ok(timers.size > 0, 'returning to the overview resumes polling');
}
// B on a page goes back one page (UI.md §2) with the focus on its row; on the overview it stays Steam's (closes the QAM).
const shellB = () => { const shell = find(render(), n => n.type?.name === 'PageShell');
  return find(shell.type(shell.props), n => n.type === 'Focusable' && n.props?.onCancelButton); };
find(render(), n => n.props?.title === 'Wi-Fi' && n.props?.onOpen).props.onOpen();
const pressB = { preventDefault() { this.prevented = true; }, stopPropagation() { this.stopped = true; } };
shellB().props.onCancelButton(pressB);
assert.ok(pressB.prevented && pressB.stopped, 'B is consumed by the page');
assert.equal(find(render(), n => n.props?.title === 'Wi-Fi' && n.props?.onOpen).props.focus, true, 'B returns with the row focused');
assert.equal(shellB(), undefined, 'the overview leaves B to Steam');
find(render(), n => n.props?.title === 'Battery' && n.props?.onOpen).props.onOpen();
// Complete the earlier overview read before testing the next visibility cycle.
for (let i = 0; i < 12; i++) await Promise.resolve();
modules = Object.fromEntries(['tdp','fan','vibration','rgb','remap','controller','battery','display','wifi'].map(k=>[k,{enabled:false}]));
rpcCalls.length = 0;
const disabled = render();
assert.deepEqual(rpcCalls, [], 'disabled modules are not polled and Controls does not duplicate the guard read');
assert.ok(!find(disabled, n => n.props?.onBack), 'disabling an open module returns to the overview');
for (const title of ['TDP','Fan Control','Vibration','Lighting','Button mapping','Controller','Battery','Display','Wi-Fi']) {
  assert.ok(!find(disabled, n => n.props?.title === title && n.props?.onOpen), `${title} hidden when disabled`);
}
for (const title of ['About','Manage modules']) assert.ok(find(disabled, n => n.props?.title === title && n.props?.onOpen));
assert.equal(find(disabled, n => n.props?.title === 'Manage modules' && n.props?.onOpen).props.focus,
  true, 'a module withdrawn while open restores focus to module management');
const firmwareLink=find(disabled,n=>n.props?.title==='Controller firmware' && n.props?.onOpen);
assert.ok(firmwareLink,'firmware remains accessible when the gyro module is disabled');
firmwareLink.props.onOpen();
let firmwareOnly=render();
assert.ok(!find(firmwareOnly,n=>n.type==='ControllerPage'),'disabled gyro does not mount hardware polling');
assert.equal(find(firmwareOnly,n=>n.type==='FirmwarePanel').props.allowUpdates,true);
// The module runs again: the page stays, now behind Controller.
modules=Object.assign({},modules,{controller:{enabled:true,ready:true}});
assert.ok(find(render(),n=>n.type==='FirmwarePanel'));
assert.equal(find(render(),n=>n.type==='ControllerPage').props.page,'firmware');
modules=Object.assign({},modules,{controller:{enabled:true,ready:false,maintenance:true}});
firmwareOnly=render();
assert.ok(shows(firmwareOnly,'Controller firmware'),
  'firmware maintenance preserves the open progress route');
assert.ok(!find(firmwareOnly,n=>n.type==='ControllerPage'),'maintenance retires gyro polling');
assert.equal(find(firmwareOnly,n=>n.type==='FirmwarePanel').props.allowUpdates,false,
  'maintenance only admits read-only firmware status polling');
find(firmwareOnly,n=>n.props?.onBack).props.onBack();
const maintenanceLink=find(render(),n=>n.props?.title==='Controller firmware' && n.props?.onOpen);
assert.ok(maintenanceLink,'an uncertain maintenance outcome can be revisited');
maintenanceLink.props.onOpen();
assert.equal(find(render(),n=>n.type==='FirmwarePanel').props.allowUpdates,false);
find(render(),n=>n.props?.onBack).props.onBack();
visible = false; render(); assert.equal(timers.size, 0, 'hidden overview stops polling');
// Exercise native ref focus handoffs separately from the Controls hook instance.
h.reset();
visible = true;
let focusCalls = 0, activations = 0;
const nativeRender = (component, props, node) => { refNode = node; const tree = h.render(props, component); refNode = null; return tree; };
const linkProps = {section:'battery',title:'Battery',description:'Protection off · L 87% · R 64%',
  focus:true,onOpen:()=>activations++};
const nativeRow = nativeRender(h.exports.TestedLink, linkProps, {focus:()=>focusCalls++});
assert.equal(focusCalls, 1);
const nativeField = find(nativeRow, n => n.type === 'Field');
nativeField.props.onActivate(); assert.equal(activations, 1, 'native activation keeps the module action');
nativeRender(h.exports.TestedLink, {...linkProps,description:'Protection off · L 42% · R 37%'}, {focus:()=>focusCalls++});
visible = false; nativeRender(h.exports.TestedLink,linkProps,{focus:()=>focusCalls++});
visible = true; nativeRender(h.exports.TestedLink,linkProps,{focus:()=>focusCalls++});
assert.equal(focusCalls, 1, 'polls and dropdown visibility do not steal native focus');
h.reset();
const backHost = {querySelector:()=>({focus:()=>focusCalls++})};
nativeRender(h.exports.TestedHeader,{title:'Battery',back:'All Controls',onBack(){},focus:true},backHost);
assert.equal(focusCalls, 2, 'page entry focuses its native Back control');
nativeRender(h.exports.TestedHeader,{title:'Battery',back:'All Controls',onBack(){},focus:true},backHost);
visible = false; nativeRender(h.exports.TestedHeader,{title:'Battery',back:'All Controls',onBack(){},focus:true},backHost);
visible = true; nativeRender(h.exports.TestedHeader,{title:'Battery',back:'All Controls',onBack(){},focus:true},backHost);
assert.equal(focusCalls, 2, 'reopening QAM does not overwrite a page or dropdown selection');
// Decky tab hidden (IntersectionObserver reports off-screen) while Quick Access stays open:
// every polling sub-page must be told it is not visible.
{
  let report; class Observer { constructor(fn) { report = fn; } observe() {} disconnect() {} }
  let shown = true;
  const panel = { getClientRects: () => shown ? [{}] : [], ownerDocument: { defaultView: { IntersectionObserver: Observer } } };
  const tab = mount('index.tsx', { component: 'C', append: 'export { Controls as C };', ui: { staticClasses: {} }, deferAll: true,
    modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) => /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k.startsWith('get') ? () => new Promise(() => {}) : k }) : undefined,
    onRender: t => { if (t?.props?.rootRef) t.props.rootRef.current = panel; } });
  tab.exports.default();
  const open = (state, title, type) => {
    const states = { modules: state };
    shown = true; tab.reset(); report?.([{ isIntersecting: true }]);
    find(tab.render(states), n => n.props?.title === title && n.props?.onOpen).props.onOpen();
    const visibleWhen = onScreen => { shown = onScreen; report([{ isIntersecting: onScreen }]); return find(tab.render(states), n => n.type === type).props.visible; };
    return [visibleWhen(true), visibleWhen(false)];
  };
  const on = { controller: { enabled: true }, rgb: { enabled: true }, remap: { enabled: true }, tdp: { enabled: true }, display: { enabled: true }, wifi: { enabled: true }, battery: { enabled: true } };
  assert.deepEqual(open(on, 'Controller', 'ControllerPage'), [true, false], 'gyro page stops polling when its tab is hidden');
  assert.deepEqual(open({ controller: { enabled: false } }, 'Controller firmware', 'FirmwarePanel'), [true, false], 'firmware panel stops polling when its tab is hidden');
  assert.deepEqual(open(on, 'Lighting', 'RgbPage'), [true, false], 'RGB page stops polling when its tab is hidden');
  assert.deepEqual(open(on, 'Button mapping', 'RemapPage'), [true, false], 'remap page stops polling when its tab is hidden');
  for (const [title, type] of [['TDP', 'TdpPage'], ['Display', 'DisplayPage'], ['Wi-Fi', 'WifiPage'], ['Battery', 'BatteryPage']])
    assert.deepEqual(open(on, title, type), [true, false], `${type} stops polling when its tab is hidden`);
}
// Leaving a page with unsaved edits asks "Discard changes?" first (B and ‹ All Controls); Cancel stays on the page.
{
  const modals = [];
  const guarded = mount('index.tsx', { component: 'C', append: 'export { Controls as C };', deferAll: true,
    ui: { staticClasses: {}, showModal: node => { modals.push(node); } },
    modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) => /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k.startsWith('get') ? () => new Promise(() => {}) : k }) : undefined });
  guarded.exports.default();
  const props = { modules: { tdp: { enabled: true } } };
  find(guarded.render(props), n => n.props?.title === 'TDP' && n.props?.onOpen).props.onOpen();
  let page = guarded.render(props), lost = 'Your Custom limit changes are lost.';
  find(page, n => n.type === 'TdpPage').props.guardLeave(() => lost);
  find(page, n => n.type?.name === 'PageShell').props.onBack();
  const ask = modals.at(-1).props;
  assert.deepEqual([ask.strTitle, ask.strDescription, ask.strOKButtonText, ask.strCancelButtonText, ask.bDestructiveWarning],
    ['Discard changes?', lost, 'Discard', 'Cancel', true]);
  ask.onCancel?.(); page = guarded.render(props);
  assert.ok(find(page, n => n.type === 'TdpPage'), 'Cancel stays on the page');
  ask.onOK(); page = guarded.render(props);
  assert.equal(find(page, n => n.type === 'TdpPage'), undefined, 'Discard leaves the page');
  find(guarded.render(props), n => n.props?.title === 'TDP' && n.props?.onOpen).props.onOpen();
  page = guarded.render(props); find(page, n => n.type === 'TdpPage').props.guardLeave(() => null);
  const shown = modals.length; find(page, n => n.type?.name === 'PageHeader').props.onBack(); page = guarded.render(props);
  assert.equal(modals.length, shown, 'nothing unsaved: ‹ All Controls leaves at once');
  assert.equal(find(page, n => n.type === 'TdpPage'), undefined);
}
// L1/R1 (tabs.tsx) walk the module pages in menu order; unsaved edits ask first, as for B.
{
  const modals = [];
  const pads = mount('index.tsx', { component: 'C', append: 'export { Controls as C };', deferAll: true,
    ui: { staticClasses: {}, GamepadButton: { BUMPER_LEFT: 5, BUMPER_RIGHT: 6 }, showModal: node => { modals.push(node); } },
    modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) => /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k.startsWith('get') ? () => new Promise(() => {}) : k }) : undefined });
  pads.exports.default();
  const off = Object.fromEntries(['vibration','rgb','remap','controller','battery','display'].map(k => [k, { enabled: false }]));
  const props = { modules: off, device: { firmware: false } };
  const tabs = () => find(pads.render(props), n => n.type?.name === 'BumperTabs');
  const press = button => { const bar = tabs(); bar.type(bar.props).props.onButtonDown(
    { detail: { button }, preventDefault() {}, stopPropagation() {} }); };
  find(pads.render(props), n => n.props?.title === 'TDP' && n.props?.onOpen).props.onOpen();
  assert.deepEqual(Array.from(tabs().props.tabs, tab => tab.id), ['tdp', 'fan', 'wifi'], 'disabled modules are skipped');
  press(5); assert.equal(tabs().props.active, 'wifi', 'L1 wraps to the last module');
  press(6); assert.equal(tabs().props.active, 'tdp');
  find(pads.render(props), n => n.type === 'TdpPage').props.guardLeave(() => 'Lost.');
  press(6); assert.equal(tabs().props.active, 'tdp', 'unsaved edits keep the page');
  assert.equal(modals.at(-1).props.strTitle, 'Discard changes?');
  find(pads.render(props), n => n.type === 'TdpPage').props.guardLeave(null);
  modals.at(-1).props.onOK(); assert.equal(tabs().props.active, 'fan', 'Discard goes where the bumper pointed');
  find(pads.render(props), n => n.type?.name === 'PageHeader').props.onBack();
  assert.equal(find(pads.render(props), n => n.props?.title === 'Fan Control' && n.props?.onOpen).props.focus, true,
    'back lands on the row of the module reached with R1');
}
// The macro page inside Button mapping: B and ‹ go back to its row, L1/R1 leave it with the module.
{
  const nested = mount('index.tsx', { component: 'C', append: 'export { Controls as C };', deferAll: true,
    ui: { staticClasses: {}, GamepadButton: { BUMPER_LEFT: 5, BUMPER_RIGHT: 6 } },
    modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) => /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k.startsWith('get') ? () => new Promise(() => {}) : k }) : undefined });
  nested.exports.default();
  const off = Object.fromEntries(['tdp','fan','vibration','rgb','controller','display','wifi'].map(k => [k, { enabled: false }]));
  let props = { modules: { ...off, remap: { enabled: true }, battery: { enabled: true } }, device: { firmware: false } };
  const draw = () => nested.render(props), row = title => find(draw(), n => n.props?.title === title && n.props?.onOpen);
  const head = () => { const { title, back, focus } = find(draw(), n => n.type?.name === 'PageHeader').props; return [title, back, focus]; };
  const page = () => find(draw(), n => n.type === 'RemapPage').props;
  const open = () => page().onMacro({ button: 'm1', scope: '' });
  const list = [undefined, 'All Controls'], macro = ['M1 macro', 'Button mapping', true];
  row('Button mapping').props.onOpen(); assert.deepEqual(head(), [...list, true]);
  const key = () => find(draw(), n => n.type?.name === 'PageHeader').key, listKey = key();
  open(); assert.notEqual(key(), listKey, 'a header of its own, so it takes the focus on entry'); page().onMacro(null); draw();
  for (const leave of ['PageShell', 'PageHeader']) {
    open(); assert.deepEqual(head(), macro);
    find(draw(), n => n.type?.name === leave).props.onBack();
    nested.changed = false;
    const back = draw();
    assert.equal(nested.changed, true, 'the page redraws by itself without the row to focus: one that mounts later takes no focus');
    assert.equal(find(back, n => n.type?.name === 'PageHeader').props.focus, false, 'the row takes the focus');
    assert.deepEqual([find(back, n => n.type === 'RemapPage').props.left, find(back, n => n.type === 'RemapPage').props.macro], ['m1', null]);
    assert.equal(page().left, null, 'only once');
  }
  open(); head(); page().onMacro(null); assert.deepEqual(head(), [...list, true], 'a macro that is gone has no row to focus');
  assert.equal(page().left, null);
  open(); nested.hide(); nested.show(); assert.deepEqual(head(), macro, 'closing Quick Access keeps the page');
  const bar = find(draw(), n => n.type?.name === 'BumperTabs');
  bar.type(bar.props).props.onButtonDown({ detail: { button: 6 }, preventDefault() {}, stopPropagation() {} });
  assert.ok(find(draw(), n => n.type === 'BatteryPage'), 'R1 leaves for the next module');
  find(draw(), n => n.type?.name === 'BumperTabs').props.onSelect('remap');
  assert.deepEqual([page().macro, ...head()], [null, ...list, true], 'the module opens on its first page');
  open(); draw(); const on = props; props = { ...on, modules: { ...on.modules, remap: { enabled: false } } };
  draw(); assert.ok(row('Battery'), 'turning the module off leaves the page');
  props = on; row('Button mapping').props.onOpen(); assert.equal(page().macro, null);
}
// The pages inside Controller: B and ‹ go back to their row, and a firmware update that pauses the module keeps its page.
{
  const nested = mount('index.tsx', { component: 'C', append: 'export { Controls as C };', deferAll: true, ui: { staticClasses: {} },
    modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, k) => /^(start|stop)/.test(k) ? () => {} : k.endsWith('Summary') ? () => '' : k.startsWith('get') ? () => new Promise(() => {}) : k }) : undefined });
  nested.exports.default();
  const off = Object.fromEntries(['tdp','fan','vibration','rgb','remap','display','wifi'].map(k => [k, { enabled: false }]));
  let controller = { enabled: true, ready: true };
  const draw = () => nested.render({ modules: { ...off, battery: { enabled: true }, controller }, device: { firmware: true } });
  const row = title => find(draw(), n => n.props?.title === title && n.props?.onOpen);
  const header = () => find(draw(), n => n.type?.name === 'PageHeader');
  const head = () => { const { title, back, focus } = header().props; return [title, back, focus]; };
  const page = () => find(draw(), n => n.type === 'ControllerPage')?.props;
  const firmware = () => find(draw(), n => n.type === 'FirmwarePanel');
  const list = [undefined, 'All Controls', true];
  row('Controller').props.onOpen(); assert.deepEqual(head(), list); assert.equal(firmware(), undefined);
  for (const [id, title] of [['test', 'Controller test'], ['firmware', 'Controller firmware']]) for (const leave of ['PageShell', 'PageHeader']) {
    page().onPage(id); assert.deepEqual([...head(), page().page], [title, 'Controller', true, id]);
    assert.equal(!!firmware(), id === 'firmware');
    find(draw(), n => n.type?.name === leave).props.onBack();
    const back = draw();
    assert.equal(find(back, n => n.type?.name === 'PageHeader').props.focus, false, 'the row takes the focus');
    assert.deepEqual([find(back, n => n.type === 'ControllerPage').props.left, find(back, n => n.type === 'ControllerPage').props.page], [id, null]);
    assert.equal(page().left, null, 'only once');
  }
  page().onPage('firmware'); const key = header().key;
  controller = { enabled: true, ready: false, maintenance: true };
  assert.ok(firmware()); assert.equal(page(), undefined); assert.equal(firmware().props.allowUpdates, false);
  assert.equal(header().key, key, 'the header does not take the focus again');
  controller = { enabled: true, ready: true };
  assert.deepEqual(head(), ['Controller firmware', 'Controller', true], 'the result is on the same page');
  find(draw(), n => n.type?.name === 'BumperTabs').props.onSelect('battery'); draw();
  find(draw(), n => n.type?.name === 'BumperTabs').props.onSelect('controller');
  assert.deepEqual([page().page, ...head()], [null, ...list], 'the module opens on its first page');
}
console.log('Ten sections retain navigation; disabled modules are hidden; explicit Back restores native focus.');
});
