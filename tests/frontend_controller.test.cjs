// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
const { assert, run, settle: wait, mount, find, text } = require('./legion_harness.cjs');
const settle = () => wait(16);
const status = {
  available: true, reason: '', gyro_source: 'system', applied_source: null,
  controlled: false, conflict: false, error: '', physical: { path: '/dev/test-physical', pid: 1, driver: 'test' },
  virtual: { path: '/dev/test-virtual', pid: 2 }, diagnostics_active: false,
};
const emptyStream = () => ({ received: false, reports: 0, rate_hz: null, age_ms: null, sample: null });
const snapshot = (token = 'test-token', overrides = {}) => ({
  token, active: true, reason: '', elapsed_s: 0, remaining_s: 30,
  physical: emptyStream(), virtual: emptyStream(), ...overrides,
});

function harness(initiallyVisible = true, initialProps = {}) {
  let visible = initiallyVisible, props = { firmware: false, page: null, onPage: page => { opened.push(page); }, ...initialProps };
  const opened = [];
  const h = mount('controller.tsx', { component: 'ControllerPage', deferAll: true,
    modules: { './firmware': { getFirmwareStatus: () => h.callable('firmware_get_status')() } } });
  const render = () => h.render({ visible, ...props });
  return {
    calls: h.calls, timers: h.timers, render, exports: h.exports, opened, toasts: h.toasts,
    page(page, left = null) { props = { ...props, page, left }; return render(); },
    respond: (name, value, rejected = false) => rejected ? h.reject(name, value) : h.respond(name, value),
    get writes() { return h.writes; }, count: h.count,
    visible(value) { visible = value; return render(); },
    fire(kind) {
      const found = [...h.timers].find(([, value]) => value.kind === kind);
      if (!found) return false;
      const [id, entry] = found;
      if (kind === 'timeout') h.timers.delete(id);
      entry.fn();
      return true;
    },
    unmount: h.unmount,
  };
}
const onTest = { page: 'test' };
const startButton = h => find(h.render(), node => node.type === 'ButtonItem' && node.props.children === 'Start controller test');
async function ready(h) {
  h.render(); h.respond('controller_get_status', status); await settle(); h.render();
}
async function start(h, token = 'test-token') {
  startButton(h).props.onClick(); await settle();
  h.respond('controller_start_diagnostics', snapshot(token)); await settle(); h.render();
}

run(async () => {
  // A mounted but hidden page performs no work. Reads and lease renewals do not overlap.
  const h = harness(false, onTest);
  h.render(); assert.equal(h.calls.length, 0); assert.equal(h.timers.size, 0);
  h.visible(true); h.respond('controller_get_status', status); await settle();
  await start(h);
  assert.equal(h.fire('timeout'), true);
  assert.equal(h.fire('timeout'), false, 'one diagnostic RPC at a time');
  assert.equal(h.count('controller_get_diagnostics'), 1);
  h.visible(false);
  assert.equal(h.timers.size, 0, 'all timers cleared on hide');
  assert.equal(h.count('controller_stop_diagnostics'), 1);
  h.respond('controller_get_diagnostics', snapshot());
  h.respond('controller_stop_diagnostics', snapshot('test-token', { active: false, reason: 'Stopped' }));
  await settle();
  assert.equal(h.timers.size, 0, 'late poll does not restart a hidden lease');
  assert.equal(h.count('controller_get_diagnostics'), 1);
  h.unmount();

  // A start reply arriving after unmount must close its newly created token.
  const late = harness(true, onTest); await ready(late);
  startButton(late).props.onClick(); await settle();
  late.unmount(); const writesAfterUnmount = late.writes;
  late.respond('controller_start_diagnostics', snapshot('late-token')); await settle();
  assert.equal(late.count('controller_stop_diagnostics'), 1);
  assert.equal(late.calls.find(call => call.name === 'controller_stop_diagnostics').args[0], 'late-token');
  late.respond('controller_stop_diagnostics', snapshot('late-token', { active: false })); await settle();
  assert.equal(late.timers.size, 0);
  assert.equal(late.writes, writesAfterUnmount, 'late start does not update an unmounted page');

  // Backend expiration ends polling; unknown samples stay distinct from legitimate zeros.
  const expired = harness(true, onTest); await ready(expired); await start(expired, 'bounded-token');
  assert.match(text(expired.render()), /Left gyro — · No reports yet\./, 'an empty stream is not shown as zero');
  assert.match(text(expired.render()), /Stop test · 30 s left/);
  expired.fire('timeout');
  expired.respond('controller_get_diagnostics', snapshot('bounded-token', {
    active: false, elapsed_s: 30, remaining_s: 0, reason: '30-second limit reached',
    physical: { received: true, reports: 100, rate_hz: 20, age_ms: 10, sample: {
      gyro_left: { x: 0, y: 0, z: 0 }, gyro_right: null, touchpad: { x: 0, y: 0, is_touching: true },
    } },
  })); await settle();
  assert.equal([...expired.timers.values()].filter(timer => timer.kind === 'timeout').length, 0);
  assert.match(text(expired.render()), /Left gyro X 0 · Y 0 · Z 0 · 100 reports · 20\.0 Hz/);
  assert.match(text(expired.render()), /Right gyro —/);
  assert.match(text(expired.render()), /Touchpad Physical: touch at 0\.00,0\.00 · Steam: —/);
  assert.equal(startButton(expired).props.description, '30-second limit reached', 'a finished test says why and can start again');
  expired.unmount();

  // An older status response must not overwrite a user's source selection.
  const source = harness(); await ready(source); source.fire('interval');
  const dropdown = find(source.render(), node => node.type === 'DropdownItem');
  dropdown.props.onChange({ data: 'left' });
  await settle(); assert.equal(source.count('controller_set_gyro_source'), 0, 'write waits for the earlier read');
  source.respond('controller_get_status', { ...status, gyro_source: 'combined' }); await settle();
  assert.equal(source.count('controller_set_gyro_source'), 1, 'the write starts once the earlier read has finished');
  assert.equal(source.calls.find(call => call.name === 'controller_set_gyro_source').args[0], 'left');
  assert.equal(find(source.render(), node => node.type === 'DropdownItem').props.selectedOption, 'left', 'stale read ignored');
  source.respond('controller_set_gyro_source', { ...status, controlled: true, gyro_source: 'left', applied_source: 'left' });
  await settle(); assert.equal(find(source.render(), node => node.type === 'DropdownItem').props.selectedOption, 'left');
  assert.equal(source.count('controller_start_diagnostics'), 0, 'saving does not start diagnostics');
  source.unmount();
  // Native Steam dropdowns hide QAM before delivering the selected option.
  const overlay = harness(); await ready(overlay);
  const nativeDropdown = find(overlay.render(), node => node.type === 'DropdownItem');
  overlay.visible(false);
  nativeDropdown.props.onChange({ data: 'right' }); await settle();
  assert.equal(overlay.count('controller_set_gyro_source'), 1, 'native dropdown selection must save while QAM is hidden');
  overlay.respond('controller_set_gyro_source', { ...status, controlled: true, gyro_source: 'right', applied_source: 'right' });
  await settle(); overlay.unmount();
  // A change that waits for a sleeping controller goes on by itself: nothing offers to undo it. An error or another app does.
  const restore = h => find(h.render(), node => node.type === 'ButtonItem' && node.props.children === 'Restore previous controller settings');
  const choice = { ...status, gyro_source: 'left', recovery_pending: true };
  for (const [change, says, summary, button] of [
    [{}, /Waiting for a controller Your choice is saved/, 'Gyro: Left controller · finishes when a controller wakes', false],
    [{ error: 'No answer.' }, /A controller change didn't finish/, 'An interrupted gyro change needs recovery', true],
    [{ conflict: true, reason: 'Changed.' }, /Another app changed the controller settings Changed\./, 'Controller control is in use elsewhere', true],
    [{ available: false, reason: 'No answer.', gyro_source: 'system' }, /Waiting for a controller Your choice is saved/, 'Gyro: System default · finishes when a controller wakes', false],
    [{ available: false, reason: 'No InputPlumber.' }, /Gyro not available No InputPlumber\./, 'No InputPlumber.', false],
  ]) {
    const waiting = harness(); waiting.render();
    waiting.respond('controller_get_status', { ...choice, ...change }); await settle();
    assert.match(text(waiting.render()).replace(/\s+/g, " "), says);
    assert.equal(waiting.exports.controllerSummary({ ...choice, ...change }), summary);
    assert.equal(!!restore(waiting), button);
    waiting.unmount();
  }
  // Controller sleep: only where both pads have the timer, and nothing is written until the user picks a time.
  const sleepRow = h => find(h.render(), node => node.type === 'DropdownItem' && node.props.label === 'Turn off after');
  const noTimer = harness(); noTimer.render();
  noTimer.respond('controller_get_status', { ...status, sleep: { available: false, minutes: null, error: '' } }); await settle();
  assert.equal(sleepRow(noTimer), undefined, 'no timer on these pads: no row');
  assert.doesNotMatch(text(noTimer.render()), /Turn off after/);
  noTimer.unmount();
  const sleep = harness(); sleep.render();
  sleep.respond('controller_get_status', { ...status, sleep: { available: true, minutes: null, error: '' } }); await settle();
  assert.equal(sleepRow(sleep).props.selectedOption, 'default', 'a stale driver value is never shown as the choice');
  assert.equal(sleepRow(sleep).props.description, 'Turns the detached controllers off after this long without use.');
  assert.equal(sleepRow(sleep).props.rgOptions.map(option => option.label).join(','),
    'Controller default,Never,5 min,10 min,15 min,30 min,45 min,60 min');
  sleepRow(sleep).props.onChange({ data: 'default' }); await settle();
  assert.equal(sleep.count('controller_set_sleep_time'), 0, 'picking the default again writes nothing');
  sleepRow(sleep).props.onChange({ data: 30 }); await settle();
  assert.equal(sleep.count('controller_set_sleep_time'), 1);
  assert.equal(JSON.stringify(sleep.calls.find(call => call.name === 'controller_set_sleep_time').args), '[30]');
  sleep.respond('controller_set_sleep_time', { ...status, sleep: { available: true, minutes: 30, error: '' } }); await settle();
  assert.equal(sleepRow(sleep).props.selectedOption, 30);
  assert.equal(sleepRow(sleep).props.rgOptions[0].label, 'Never', 'after a choice the default is gone');
  sleepRow(sleep).props.onChange({ data: 5 }); await settle();
  sleep.respond('controller_set_sleep_time', { ...status, sleep: { available: true, minutes: 30, error: 'No answer.' } }); await settle();
  assert.equal(sleepRow(sleep).props.selectedOption, 30, 'a refused time leaves the list');
  sleep.unmount();
  // Mouse mode: hidden where the driver tells nothing of it, and nothing is written until the user picks a sensitivity.
  const mouseRow = h => find(h.render(), node => node.type === 'DropdownItem' && node.props.label === 'Mouse sensitivity');
  const mouse = harness(); mouse.render();
  mouse.respond('controller_get_status', { ...status, mouse: { available: false, dpi: null, switch: null, error: '' } }); await settle();
  assert.doesNotMatch(text(mouse.render()), /Mouse sensitivity|FPS switch/);
  mouse.unmount();
  const desk = harness(); desk.render();
  desk.respond('controller_get_status', { ...status, mouse: { available: true, dpi: null, switch: 'gamepad', error: '' } }); await settle();
  assert.match(text(desk.render()), /FPS switch\s+Off · gamepad\./);
  assert.doesNotMatch(text(desk.render()), /act as a keyboard and mouse/);
  assert.equal(mouseRow(desk).props.selectedOption, 'default');
  assert.equal(mouseRow(desk).props.rgOptions.map(option => option.label).join(','), 'Controller default,500 DPI,800 DPI,1200 DPI,1800 DPI');
  mouseRow(desk).props.onChange({ data: 'default' }); await settle();
  assert.equal(desk.count('controller_set_mouse_dpi'), 0, 'picking the default again writes nothing');
  mouseRow(desk).props.onChange({ data: 1200 }); await settle();
  assert.equal(JSON.stringify(desk.calls.find(call => call.name === 'controller_set_mouse_dpi').args), '[1200]');
  desk.respond('controller_set_mouse_dpi', { ...status, mouse: { available: true, dpi: 1200, switch: 'fps', error: '' } }); await settle();
  assert.equal(mouseRow(desk).props.selectedOption, 1200);
  assert.equal(mouseRow(desk).props.rgOptions[0].label, '500 DPI', 'after a choice the default is gone');
  assert.match(text(desk.render()), /On · mouse\. The controllers now act as a keyboard and mouse, so A, B, X, Y and the right stick do nothing\. Button mapping and the gyro source do not work either\./);
  desk.unmount();
  // The attributes are gone, for example with the switch on: the choice stays, locked, and it is no error.
  const away = harness(); away.render();
  away.respond('controller_get_status', { ...status, mouse: { available: false, dpi: 1200, switch: null, error: '' } }); await settle();
  assert.equal(mouseRow(away).props.disabled, true);
  assert.equal(mouseRow(away).props.selectedOption, 1200);
  assert.match(mouseRow(away).props.description, /Not available right now\.$/);
  assert.doesNotMatch(text(away.render()), /FPS switch/);
  away.unmount();
  const refused = harness(); await ready(refused);
  const gyro = () => find(refused.render(), node => node.type === 'DropdownItem' && node.props.label === 'Gyro source').props;
  gyro().onChange({ data: 'left' }); await settle();
  refused.respond('controller_set_gyro_source', { ok: false, error: 'No answer.' }); await settle();
  assert.deepEqual([gyro().selectedOption, gyro().description], ['system', 'No answer.'], 'a refused source leaves the list');
  refused.unmount();
  {
    // The controller Steam sees: shown only with a choice, on trial until Keep, and read each second meanwhile.
    const DECK = { id: 'deck-uhid', label: 'Steam Deck' }, EDGE = { id: 'ds5-edge', label: 'DualSense Edge' };
    const type = (change = {}) => ({ ...status, type: { options: [DECK, EDGE], chosen: DECK.id, active: null, trial: null, error: '', ...change } });
    const trial = left => type({ active: EDGE.id, trial: { id: EDGE.id, seconds_left: left } });
    const row = h => find(h.render(), node => node.type === 'DropdownItem' && node.props.label === 'Steam sees')?.props;
    const keep = h => find(h.render(), node => node.type === 'ButtonItem' && node.props.children === 'Keep')?.props;
    for (const none of [status, { ...status, type: null }, type({ options: [DECK] })]) {
      const one = harness(); one.render(); one.respond('controller_get_status', none); await settle();
      assert.equal(row(one), undefined, 'no choice');
      one.unmount();
    }
    const pad = harness(); pad.render(); pad.respond('controller_get_status', type()); await settle();
    assert.deepEqual([row(pad).selectedOption, row(pad).rgOptions.length, row(pad).disabled], [DECK.id, 2, false]);
    assert.match(row(pad).description, /^Close your game/);
    assert.equal(keep(pad), undefined);
    assert.match(text(pad.render()), /Steam sees.*Gyro source.*/s, 'the first row');
    row(pad).onChange({ data: DECK.id }); await settle();
    assert.equal(pad.count('controller_set_type'), 0, 'the one it has');
    // The saved type does not run: the note says to try again, so the same choice is sent.
    for (const error of ['Try again.', '']) {
      const failed = harness(); failed.render();
      failed.respond('controller_get_status', type({ chosen: EDGE.id, active: DECK.id, error })); await settle();
      assert.equal(row(failed).selectedOption, EDGE.id);
      row(failed).onChange({ data: EDGE.id }); await settle();
      assert.equal(JSON.stringify(failed.calls.at(-1)?.args), '["ds5-edge"]');
      failed.respond('controller_set_type', type({ chosen: EDGE.id, active: EDGE.id })); await settle();
      row(failed).onChange({ data: EDGE.id }); await settle();
      assert.equal(failed.count('controller_set_type'), 1, 'it runs now');
      failed.unmount();
    }

    row(pad).onChange({ data: EDGE.id }); await settle();
    assert.equal(JSON.stringify(pad.calls.at(-1).args), '["ds5-edge"]');
    pad.respond('controller_set_type', { ok: false, error: 'Turn off the FPS switch.' }); await settle();
    pad.render(); assert.equal(pad.calls.at(-1).name, 'controller_get_status', 'what is in use now is read again');
    pad.respond('controller_get_status', type()); await settle();
    assert.deepEqual([row(pad).selectedOption, row(pad).description], [DECK.id, 'Turn off the FPS switch.'], 'a refusal goes back and stays');
    const gyro = find(pad.render(), node => node.props?.label === 'Gyro source').props;
    assert.doesNotMatch(gyro.description, /FPS/, 'at its own control');

    row(pad).onChange({ data: EDGE.id }); await settle();
    pad.respond('controller_set_type', trial(15)); await settle();
    assert.equal(row(pad).selectedOption, EDGE.id);
    assert.equal(keep(pad).label, 'Keep this controller? · 15 s left');
    await settle();
    if (pad.calls.at(-1).name === 'controller_get_status') { pad.respond('controller_get_status', trial(15)); await settle(); }
    pad.render();
    assert.deepEqual([...pad.timers.values()].map(timer => timer.delay), [1000]);
    pad.unmount();

    // Quick Access was closed by the new pad: the page takes the trial up again.
    const back = harness(); back.render(); back.respond('controller_get_status', trial(9)); await settle();
    back.render(); if (back.calls.at(-1).name === 'controller_get_status') { back.respond('controller_get_status', trial(9)); await settle(); }
    assert.equal(keep(back).label, 'Keep this controller? · 9 s left');
    keep(back).onClick(); await settle();
    assert.equal(back.count('controller_keep_type'), 1);
    back.respond('controller_keep_type', type({ chosen: EDGE.id, active: EDGE.id })); await settle();
    assert.equal(keep(back), undefined);
    assert.equal(row(back).selectedOption, EDGE.id);
    const { controllerSummary } = back.exports;
    back.unmount();

    // The menu names it only when it is not the usual one.
    assert.equal(controllerSummary(type()), 'Enable gyro · test gyro and touchpad');
    assert.equal(controllerSummary(type({ chosen: EDGE.id })), 'Steam sees DualSense Edge');
    assert.equal(controllerSummary({ ...type({ chosen: EDGE.id }), controlled: true, gyro_source: 'left' }), 'Steam sees DualSense Edge · Gyro: Left controller');
    assert.equal(controllerSummary(type({ error: 'It failed.' })), 'Controller setting needs attention');
  }
  {
    // The test and the firmware are pages of their own, behind the last two rows.
    const link = (h, title) => find(h.render(), node => node.props?.title === title && node.props?.onOpen)?.props;
    const pages = harness(true, { firmware: true }); pages.render();
    pages.respond('controller_get_status', status); pages.respond('firmware_get_status', { phase: 'idle' }); await settle();
    assert.equal(startButton(pages), undefined);
    assert.equal(link(pages, 'Controller firmware').description, 'Controller update status and Lenovo firmware updates');
    for (const [phase, says] of [['available', 'Update available'], ['downloading', 'Downloading update']]) {
      [...pages.timers.values()].filter(timer => timer.kind === 'interval').at(-1).fn();
      pages.respond('firmware_get_status', { phase }); await settle();
      assert.equal(link(pages, 'Controller firmware').description, says);
    }
    link(pages, 'Controller test').onOpen(); assert.deepEqual(Array.from(pages.opened), ['test']);
    const reads = pages.count('firmware_get_status');
    pages.page('test');
    assert.equal(link(pages, 'Controller test'), undefined);
    if (pages.calls.at(-1).name === 'controller_get_status') { pages.respond('controller_get_status', status); await settle(); }
    await start(pages);
    pages.page(null, 'test');
    assert.equal(pages.count('controller_stop_diagnostics'), 1, 'leaving the page ends its test');
    assert.equal(link(pages, 'Controller test').focus, true, 'the row that was left takes the focus');
    pages.respond('controller_stop_diagnostics', snapshot('test-token', { active: false })); await settle();
    pages.page('test'); pages.render();
    assert.equal(startButton(pages).props.description, 'Move the controllers and touch the touchpad for 30 s to see live readings.', 'a fresh page');
    // The menu shows the firmware page itself: nothing is read here beside it.
    assert.equal(pages.page('firmware'), null);
    assert.equal(pages.timers.size, 0);
    assert.equal(pages.count('firmware_get_status'), reads + 1, 'read again only on the first page');
    pages.unmount();
    // Without a status the way to the firmware stays.
    const lost = harness(true, { firmware: true }); lost.render();
    lost.respond('controller_get_status', 'No answer.', true); await settle();
    assert.ok(link(lost, 'Controller firmware'));
    lost.unmount();
  }
  // The rules both UIs share (src/controller.tsx and the Desktop ModulePage.qml import the same module).
  const G = await import(require('node:url').pathToFileURL(require('node:path').join(__dirname, '../desktop/native/controller.mjs')).href);
  const edge = { options: [{ id: 'deck-uhid' }, { id: 'ds5-edge' }], chosen: 'ds5-edge', active: 'deck-uhid', trial: null, error: '' };
  assert.match(G.typeNote({ type: edge }), /^Not active/);
  assert.equal(G.typeNote({ type: { ...edge, error: 'It failed.' } }), 'It failed.');
  assert.doesNotMatch(G.limitsNote({ type: edge }), /Xbox/);
  assert.match(G.limitsNote({ type: { options: [{ id: 'xbox-elite' }] } }), /Xbox Elite has no gyro/);
  assert.equal(G.typeShown({}), false, 'a status without the choice');
  assert.match(G.sourceNote({ gyro_source: 'left', applied_source: 'left', controlled: false }), /Not confirmed yet…$/,
    'matching filters alone are not confirmed routing');
  assert.doesNotMatch(G.sourceNote({ gyro_source: 'left', controlled: true }), /Not confirmed/);
  assert.doesNotMatch(G.sourceNote({ gyro_source: 'left', controlled: false, recovery_pending: true }), /Not confirmed/);
  assert.doesNotMatch(G.sourceNote({ gyro_source: 'system', controlled: false }), /Not confirmed/);
  assert.equal(G.sourceLocked({ available: true }, true), true, 'no gyro change during the controller test');
  assert.equal(G.sourceLocked({ available: true, conflict: false }, false), false);
  assert.equal(G.streamText({ received: true, reports: 120, rate_hz: 125.44 }), '120 reports · 125.4 Hz');
  assert.equal(G.reportingText({ imu: { actual: null } }), 'left Unknown · right Unknown');
  console.log('Controller UI: bounded leases, hidden/unmount cleanup, late replies, unknown readings and source-write races verified.');
});
