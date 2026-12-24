// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
const { assert, run, settle, find, findButton, harness, remap } = require('./legion_page_harness.cjs');
run(async () => {
  for (const queued of [false,true]) {
    const h=harness('remap.tsx','RemapPage');h.render();h.respond('remap_get_status',remap);await settle();
    const change=find(h.render(),'Desktop button').props.onChange;
    if(queued)change({data:'f3'});
    h.unmount();const before=h.writes;
    if(!queued)change({data:'f3'});
    await settle();assert.equal(h.writes,before,'Unmounted remap callbacks never update React state.');
    assert.equal(h.calls.filter(c=>c.name==='remap_set_action').length,queued?1:0,
      'A previously accepted mapping still saves; a new callback after unmount is ignored.');
    if(queued){h.respond('remap_set_action',{ok:true,state:remap});await settle();}
  }
  {
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    find(h.render(), 'Desktop button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.reject('remap_set_action'); await settle();
    assert.equal(h.calls.filter(c => c.name === 'remap_get_status').length, 2, 'a rejected remap write re-reads the status');
    h.respond('remap_get_status', remap); await settle();
    assert.equal(find(h.render(), 'Desktop button').props.selectedOption, 'f1', 'the unsaved dropdown value is dropped');
    h.unmount();
  }
  {
    // A poll read already in flight when a write is rejected is stale (revision bumped): a fresh read must follow it.
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    const reads = () => h.calls.filter(c => c.name === 'remap_get_status').length;
    h.advance(10000); h.fire(); await settle(); assert.equal(reads(), 2, 'the poll tick starts a read');
    find(h.render(), 'Desktop button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.reject('remap_set_action'); await settle();
    h.respond('remap_get_status', remap); await settle();
    assert.equal(reads(), 3, 'the stale poll read is followed by a fresh one');
    h.respond('remap_get_status', remap); await settle();
    assert.equal(find(h.render(), 'Desktop button').props.selectedOption, 'f1', 'the rejected dropdown value is dropped');
    h.unmount();
  }
  {
    // D2 answers: a refusal with the current status shows its own text at once; one without status (refused before
    // any change) shows the generic text and re-reads, as a rejected call does.
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    const reads = () => h.calls.filter(c => c.name === 'remap_get_status').length;
    find(h.render(), 'Desktop button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.respond('remap_set_action', { ok: false, error: 'D-Bus unavailable.', state: remap }); await settle();
    assert.equal(find(h.render(), 'Desktop button').props.description, 'D-Bus unavailable.');
    assert.equal(find(h.render(), 'Desktop button').props.selectedOption, 'f1', 'the refusal status replaces the choice');
    assert.equal(reads(), 1, 'a refusal with its status needs no re-read');
    find(h.render(), 'Desktop button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.respond('remap_set_action', { ok: false, error: 'This module is disabled. Enable it in Manage modules.' }); await settle();
    assert.match(find(h.render(), 'Desktop button').props.description, /could not be confirmed/);
    assert.equal(reads(), 2, 'a refusal without status re-reads it');
    h.respond('remap_get_status', remap); await settle();
    find(h.render(), 'Desktop button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.respond('remap_set_action', { ok: true, state: { ...remap, desktop_action: 'f3' } }); await settle();
    assert.equal(h.toasts.at(-1).body, 'Desktop button: F3.');
    h.unmount();
  }
  {
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    const enable = () => find(h.render(), 'Enable button mapping').props;
    enable().onChange(false); assert.equal(enable().checked, false, 'as pressed until the answer'); await settle();
    h.respond('remap_set_enabled', { ok: false, error: 'D-Bus unavailable.', state: remap }); await settle();
    assert.deepEqual([enable().checked, enable().description], [true, 'D-Bus unavailable.'], 'a refused switch goes back');
    h.unmount();
  }
  const hidden = harness('remap.tsx', 'RemapPage'); hidden.render(); hidden.respond('remap_get_status', remap); await settle();
  const menu = find(hidden.render(), 'Desktop button'); hidden.visible(false); menu.props.onChange({ data: 'f3' }); await settle();
  assert.equal(hidden.calls.filter(c => c.name === 'remap_set_action').length, 1, 'a dropdown choice still saves while QAM is hidden');
  hidden.respond('remap_set_action', { ok: true, state: { ...remap, desktop_action: 'f3' } }); await settle(); hidden.unmount();
  // The rules both UIs share (src/remap.tsx and the Desktop ModulePage.qml import the same module).
  const M = await import(require('node:url').pathToFileURL(require('node:path').join(__dirname, '../desktop/native/remap.mjs')).href);
  assert.equal(M.mappingEditable({ supported: true, enabled: false }), false, 'button choices wait for mapping');
  assert.equal(M.mappingEditable({ supported: false, enabled: true }), false);
  assert.match(M.enableNote({ enabled: true, active: false }), /Waiting to reapply…$/);
  assert.deepEqual(M.BUTTONS.map(b => b.id), ['desktop', 'page', 'm1', 'm2']);
  {
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    find(h.render(), 'M2 button').props.onChange({ data: 'f3' }); h.render(); await settle();
    assert.deepEqual(h.calls.findLast(c => c.name === 'remap_set_action').args, ['m2', 'f3']);
    h.respond('remap_set_action', { ok: true, state: { ...remap, m2_action: 'f3' } }); await settle();
    assert.deepEqual(['Desktop', 'Page', 'M1', 'M2'].map(b => find(h.render(), `${b} button`).props.selectedOption),
      ['f1', 'f2', 'default', 'f3']);
    h.unmount();
  }
  {
    // The controller type: shown only with a choice, on trial until Keep, and read each second meanwhile.
    const kinds = { ...remap, controllers: [...remap.controllers, { id: 'ds5-edge', label: 'DualSense Edge' }] };
    const trial = left => ({ ...kinds, controller_active: 'ds5-edge', controller_trial: { id: 'ds5-edge', seconds_left: left } });
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    assert.equal(find(h.render(), 'Steam sees'), undefined, 'one kind is no choice');
    h.advance(10000); h.fire(); await settle(); h.respond('remap_get_status', kinds); await settle();
    const list = () => find(h.render(), 'Steam sees').props;
    assert.deepEqual([list().selectedOption, list().rgOptions.length, list().disabled], ['deck-uhid', 2, false]);
    assert.match(list().description, /^Close your game/);
    assert.equal(findButton(h.render(), 'Keep'), undefined);

    list().onChange({ data: 'ds5-edge' }); h.render(); await settle();
    assert.deepEqual(h.calls.at(-1).args, ['ds5-edge']);
    h.respond('remap_set_controller', { ok: false, error: 'Turn off the FPS switch.', state: kinds }); await settle();
    assert.deepEqual([list().selectedOption, list().description], ['deck-uhid', 'Turn off the FPS switch.'], 'a refusal goes back');

    list().onChange({ data: 'ds5-edge' }); h.render(); await settle();
    h.respond('remap_set_controller', { ok: true, state: trial(15) }); await settle();
    assert.equal(list().selectedOption, 'ds5-edge');
    assert.equal(findButton(h.render(), 'Keep').props.label, 'Keep this controller? · 15 s left');
    await settle();
    if (h.calls.at(-1).name === 'remap_get_status') { h.respond('remap_get_status', trial(15)); await settle(); }
    assert.deepEqual([...h.timers.values()].map(timer => timer.delay), [1000]);
    h.unmount();

    // Quick Access was closed by the new pad: the page takes the trial up again.
    const back = harness('remap.tsx', 'RemapPage'); back.render(); back.respond('remap_get_status', trial(9)); await settle();
    const keep = findButton(back.render(), 'Keep'); assert.equal(keep.props.label, 'Keep this controller? · 9 s left');
    keep.props.onClick(); back.render(); await settle();
    assert.equal(back.calls.filter(c => c.name === 'remap_keep_controller').length, 1);
    back.respond('remap_keep_controller', { ok: true, state: { ...kinds, controller: 'ds5-edge', controller_active: 'ds5-edge' } }); await settle();
    assert.equal(findButton(back.render(), 'Keep'), undefined);
    assert.equal(find(back.render(), 'Steam sees').props.selectedOption, 'ds5-edge');
    back.unmount();

    assert.match(M.controllerNote({ ...kinds, controller: 'ds5-edge', controller_active: 'deck-uhid' }), /^Not active/);
    assert.equal(M.controllerNote({ ...kinds, controller_error: 'It failed.' }), 'It failed.');
    assert.doesNotMatch(M.limitsNote(kinds), /Xbox/);
    assert.match(M.limitsNote({ controllers: [{ id: 'xbox-elite' }] }), /Xbox Elite has no gyro/);
    assert.equal(M.controllerShown({}), false, 'a status without the choice');
  }
  console.log('Remap page verified.');
});
