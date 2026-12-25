// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// Each Legion Go shows only what applies to it (get_version modules[].applicable and device); a Go 2 83N0 keeps everything.
const { assert, run, settle, mount, find, nodes, text, label, button } = require('./legion_harness.cjs');

const NAMES = ['tdp', 'fan', 'vibration', 'rgb', 'remap', 'controller', 'battery', 'display', 'wifi'];
const TITLES = { tdp: 'TDP', fan: 'Fan Control', vibration: 'Vibration', rgb: 'Lighting', remap: 'Button mapping',
  controller: 'Controller', battery: 'Battery', display: 'Display', wifi: 'Wi-Fi' };
const status = hidden => Object.fromEntries(NAMES.map(name => [name, { enabled: true, ready: true, applicable: !hidden.includes(name) }]));
const GO2 = { modules: status([]), device: { console: 'go2', model: '83N0', firmware: true, power_led: true } };
const GO_S = { modules: status(['fan', 'vibration', 'remap', 'controller', 'display']),
  device: { console: 'gos', model: '83L3', firmware: false, power_led: false } };

run(async () => {
  {
    const reads = [];
    const h = mount('index.tsx', { component: 'C', append: 'export { Controls as C, ModulesPage as P };', ui: { staticClasses: {} },
      api: { useQuickAccessVisible: () => true, callable: name => async () => { reads.push(name); return {}; } },
      modules: name => name.startsWith('./') ? new Proxy({}, { get: (_, key) => key.startsWith('get') ? async () => { reads.push(key); return {}; }
        : /^(start|stop)/.test(key) ? () => {} : key === 'rgbSummary' ? (_status, power) => power ? 'with power light' : 'rings only'
        : key.endsWith('Summary') ? () => '' : key }) : undefined });
    const links = tree => nodes(tree).filter(n => n.props?.onOpen && typeof n.props?.title === 'string').map(n => n.props.title);
    const go2 = h.render(GO2);
    assert.deepEqual(links(go2), [...NAMES.map(n => TITLES[n]), 'Manage modules', 'About'], 'a Go 2 83N0 keeps every module');
    assert.equal(find(go2, n => n.props?.title === 'Lighting').props.description, 'with power light');
    await settle(); reads.length = 0;
    const goS = h.render(GO_S); await settle();
    assert.deepEqual(links(goS), ['TDP', 'Lighting', 'Battery', 'Wi-Fi', 'Manage modules', 'About'],
      'modules that do not apply and the controller firmware link are hidden');
    assert.equal(find(goS, n => n.props?.title === 'Lighting').props.description, 'rings only');
    assert.ok(!reads.some(name => /Fan|Vibe|Remap|Display|ControllerStatus|ControllerBattery|Driver/.test(name)),
      `a hidden module is never read: ${reads}`);

    // About offers the device report on every console, also an unknown one where no module applies.
    for (const props of [GO2, GO_S, { modules: status(NAMES), device: {} }]) {
      find(h.render(props), n => n.props?.title === 'About' && n.props?.onOpen).props.onOpen();
      const about = h.render(props);
      assert.ok(find(about, n => n.type === 'DeviceReportSection'), `device report on ${props.device.console ?? 'an unknown console'}`);
      find(about, n => n.props?.onBack).props.onBack();
    }

    // The Beta row (title and text from modules.mjs) opens the home page of a Go 1 and a Go S, never a Go 2.
    const notice = props => find(h.render(props), n => /^Beta on /.test(n.props?.label ?? ''));
    const BETA = "Built from Lenovo's firmware data, not yet tested on this console. Report problems on GitHub.";
    const OLD_FIRMWARE = 'Update the controller firmware in Legion Space to unlock vibration, lighting and gyro.';
    const go1 = driver => ({ modules: status(driver ? [] : ['vibration', 'rgb', 'controller']),
      device: { console: 'go1', model: '83E1', firmware: false, power_led: false, controller_driver: driver } });
    assert.equal(notice(GO2), undefined, 'a Go 2 shows no Beta row');
    assert.equal(notice({ modules: status([]), device: { console: 'go2', model: '83N1', controller_driver: false } }), undefined);
    assert.equal(notice({ modules: status([]), device: {} }), undefined, 'an unknown console shows none');
    assert.equal(notice(GO_S).props.label, 'Beta on Legion Go S');
    assert.equal(notice(GO_S).props.description, BETA);
    assert.equal(notice(go1(true)).props.label, 'Beta on Legion Go');
    assert.equal(notice(go1(true)).props.description, BETA, 'newer controller firmware: no firmware hint');
    assert.equal(notice(go1(false)).props.description, `${BETA} ${OLD_FIRMWARE}`, 'older controller firmware adds the hint');
    assert.equal(notice({ modules: GO_S.modules, device: { ...GO_S.device, controller_driver: false } }).props.description, BETA,
      'the firmware hint is for the Go 1 only');
    const page = props => h.render(props, h.exports.P);
    const rows = props => nodes(page(props)).filter(n => n.type === 'ToggleField').map(n => n.props.label);
    assert.deepEqual(rows(GO2), NAMES.map(n => TITLES[n]));
    assert.equal(label(page(GO2), 'Lighting').props.description, 'Stick lights and power button light. Off: the previous lighting returns.');
    assert.deepEqual(rows(GO_S), ['TDP', 'Lighting', 'Battery', 'Wi-Fi'], 'Manage modules lists only what applies');
    assert.equal(label(page(GO_S), 'Lighting').props.description, 'Stick lights. Off: the previous lighting returns.');
  }
  {
    const rgb = { settings: { configured: true, control_enabled: true, rings_enabled: true, effect: 'monocolor' },
      rgb: { supported: true, effects: [] }, power_led: { supported: false } };
    for (const powerLight of [true, false]) {
      const h = mount('rgb.tsx', { component: 'RgbPage', responses: { rgb_get_status: () => rgb } });
      h.render({ powerLight }); await settle(); const tree = h.render({ powerLight });
      assert.equal(!!label(tree, 'Power button light'), powerLight, 'the power button light only where it applies');
      assert.ok(button(tree, 'Restore original lighting'), 'restoring the lights stays');
      h.unmount();
    }
    // The Beta row sits under the switch only where the backend calls the light a beta (Legion Go, Go S).
    for (const beta of [undefined, true]) {
      const status = { ...rgb, power_led: { supported: true, current: true, beta } };
      const h = mount('rgb.tsx', { component: 'RgbPage', responses: { rgb_get_status: () => status } });
      h.render({ powerLight: true }); await settle(); const tree = h.render({ powerLight: true });
      assert.equal(label(tree, 'Beta')?.props.description, beta ? 'Beta on this console: the power-button light is set through the '
        + "same firmware field as on the Legion Go 2, checked against this console's BIOS before Companion uses it." : undefined);
      h.unmount();
    }
  }
  {
    // The Legion Go S (beta): strength and touchpad vibration with the Beta row; a Go 2 keeps every control.
    const responses = { vibe_is_ready: () => ({ ready: true, error: '' }), vibe_get_capabilities: () => ({ mode: ['fps', 'racing'] }),
      vibe_get_settings: () => ({ settings: { level: 2, mode: 0, touchpadIntensity: 2, touchpadEnabled: true }, app_id: '0', profile_id: '0', overwrite: false }),
      vibe_get_driver_status: () => ({ found: true, paths: ['fixture'], method: 'led', ids: '1a86:e310' }) };
    for (const strengthOnly of [false, true]) {
      const h = mount('vibration.tsx', { component: 'VibrationPage', responses });
      h.render({ strengthOnly }); await settle(); const tree = h.render({ strengthOnly });
      assert.ok(label(tree, 'Vibration strength') && label(tree, 'Touchpad vibration') && button(tree, 'Reset to defaults'));
      for (const name of ['Vibration mode', 'Touchpad strength']) assert.equal(!!label(tree, name), !strengthOnly, name);
      assert.equal(!!button(tree, 'Test vibration'), !strengthOnly, 'the test buzz needs the Go 2 force feedback');
      assert.equal(label(tree, 'Beta')?.props.description, strengthOnly ? 'Beta on this console: Companion sends these settings '
        + 'to the controller but cannot read them back, so the page shows what Companion set.' : undefined);
      h.unmount();
    }
    // Until its owner changes a setting the Go S is sent nothing, and the Beta row says so (Decky and Desktop share the text).
    const SENT = 'Beta on this console: Companion sends these settings to the controller but cannot read them back, so the page shows what Companion set.';
    const UNSENT = `${SENT} Companion sends nothing until you change a setting here.`;
    const unsent = mount('vibration.tsx', { component: 'VibrationPage', responses: { ...responses,
      vibe_get_settings: () => ({ ...responses.vibe_get_settings(), configured: false }), vibe_set_intensity: () => ({ ...responses.vibe_get_settings(), configured: true }) } });
    unsent.render({ strengthOnly: true }); await settle();
    assert.equal(label(unsent.render({ strengthOnly: true }), 'Beta')?.props.description, UNSENT);
    label(unsent.render({ strengthOnly: true }), 'Vibration strength').props.onChange(3);
    await settle();
    assert.equal(label(unsent.render({ strengthOnly: true }), 'Beta')?.props.description, SENT, 'the first change drops the second sentence');
    unsent.unmount();
  }
  {
    const h = mount('battery.tsx', { component: 'BatteryPage', responses: {
      battery_get_status: () => ({ supported: true, managed: false, enabled: false, capacity: 80, options: ['Standard', 'Long_Life'] }),
      battery_get_controller_levels: () => ({ available: true, left: 50, right: 60 }) } });
    h.render({ controllers: false }); await settle(); const tree = h.render({ controllers: false });
    assert.doesNotMatch(text(tree), /Controllers/, 'integrated controllers report no separate batteries');
    assert.ok(!h.calls.some(call => call.name === 'battery_get_controller_levels'));
    h.unmount();
  }
  {
    for (const firmware of [true, false]) {
      const h = mount('controller.tsx', { component: 'ControllerPage', modules: name => name === './firmware' ? { getFirmwareStatus: () => new Promise(() => {}) } : undefined });
      const tree = h.render({ visible: false, firmware });
      assert.equal(!!find(tree, n => n.props?.title === 'Controller firmware' && n.props?.onOpen), firmware, 'controller firmware only where it applies');
      h.unmount();
    }
  }
  const M = await import(require('node:url').pathToFileURL(require('node:path').join(__dirname, '../desktop/native/modules.mjs')).href);
  assert.equal(M.moduleShown({ applicable: false }), false);
  assert.equal(M.moduleShown({ enabled: false }), true, 'turned off is not the same as not applicable');
  assert.equal(M.moduleShown(undefined), true, 'an older backend without the field is shown');
  assert.equal(M.moduleShown({ applicable: null }), false, 'not detected yet: not shown');
  assert.equal(M.consoleDetecting({ tdp: { applicable: null }, fan: { applicable: null } }), true);
  assert.equal(M.consoleDetecting({ tdp: { applicable: true }, fan: { applicable: false } }), false);
  assert.equal(M.consoleDetecting({ tdp: { enabled: true } }), false, 'no field: an older backend');
  assert.equal(M.consoleDetecting(undefined), false);
  console.log('Console visibility verified.');
});
