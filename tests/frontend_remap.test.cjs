// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
const { assert, run, settle, find, findButton, findSection, harness, remap } = require('./legion_page_harness.cjs');
const { nodes, text } = require('./legion_harness.cjs');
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
    assert.deepEqual(h.calls.findLast(c => c.name === 'remap_set_action').args, ['m2', 'f3', '']);
    h.respond('remap_set_action', { ok: true, state: { ...remap, m2_action: 'f3' } }); await settle();
    assert.deepEqual(['Desktop', 'Page', 'M1', 'M2'].map(b => find(h.render(), `${b} button`).props.selectedOption),
      ['f1', 'f2', 'default', 'f3']);
    h.unmount();
  }
  {
    // A pressed button holds a saved change back: no error, what to do instead, and a read each second.
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    const note = () => find(h.render(), 'Enable button mapping').props;
    find(h.render(), 'Page button').props.onChange({ data: 'f3' }); h.render(); await settle();
    h.respond('remap_set_action', { ok: true, state: { ...remap, page_action: 'f3', waiting: true } }); await settle();
    assert.equal(h.toasts.at(-1).body, M.RELEASE_NOTE);
    assert.equal(note().description, 'Release the button to finish the change.');
    assert.equal(find(h.render(), 'Page button').props.selectedOption, 'f3');
    await settle();
    if (h.calls.at(-1).name === 'remap_get_status') { h.respond('remap_get_status', { ...remap, waiting: true }); await settle(); }
    assert.deepEqual([...h.timers.values()].map(timer => timer.delay), [1000]);
    note().onChange(false); await settle();
    h.respond('remap_set_enabled', { ok: true, state: { ...remap, enabled: false, waiting: true } }); await settle();
    assert.deepEqual([note().checked, note().description, h.toasts.at(-1).body], [false, M.RELEASE_NOTE, M.RELEASE_NOTE]);
    h.advance(1000); h.fire(); await settle();
    h.respond('remap_get_status', { ...remap, enabled: false }); await settle();
    assert.match(note().description, /^Change what/);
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
  {
    // The running game (111 in the harness): its own buttons or the global ones, and every change names whose it is.
    const game = { ...remap, app_id: '111' }, own = { ...game, per_game: true, page_action: 'f3' };
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    assert.equal(find(h.render(), 'Settings for Game'), undefined, 'no game runs');
    h.advance(10000); h.fire(); await settle(); h.respond('remap_get_status', game); await settle();
    const use = () => find(h.render(), 'Settings for Game').props;
    assert.deepEqual([use().selectedOption, use().description], ['global', 'Game uses Global settings, shared by all games.']);
    use().onChange({ data: 'global' }); await settle();
    assert.equal(h.calls.filter(c => c.name === 'remap_set_per_game').length, 0);
    use().onChange({ data: 'game' }); assert.equal(use().selectedOption, 'game'); await settle();
    assert.deepEqual(h.calls.at(-1).args, ['111', true]);
    h.respond('remap_set_per_game', { ok: false, error: 'The running game changed.', state: game }); await settle();
    assert.deepEqual([use().selectedOption, use().description], ['global', 'The running game changed.']);
    use().onChange({ data: 'game' }); h.render(); await settle();
    h.respond('remap_set_per_game', { ok: true, state: own }); await settle();
    assert.deepEqual([use().description, find(h.render(), 'Page button').props.selectedOption], ['Only Game uses these settings.', 'f3']);
    find(h.render(), 'M1 button').props.onChange({ data: 'f1' }); h.render(); await settle();
    assert.deepEqual(h.calls.at(-1).args, ['m1', 'f1', '111']);
    h.respond('remap_set_action', { ok: true, state: own }); await settle();
    findButton(h.render(), 'Restore defaults').props.onClick(); await settle();
    assert.deepEqual(h.calls.at(-1).args, ['111']);
    h.respond('remap_restore_defaults', { ok: true, state: { ...own, app_id: '222' } }); await settle();
    assert.ok(find(h.render(), 'Settings for App 222'), 'a game Steam does not show in front');
    h.unmount();
  }
  {
    // The game is told at once, every 6 s and again after a failure; the open page then reads whose buttons are in use.
    const h = harness('remap.tsx', 'RemapPage'), { startRemapWatcher, stopRemapWatcher } = h.moduleExports;
    const told = () => h.calls.filter(c => c.name === 'remap_set_active_app').map(c => c.args[0]);
    const reads = () => h.calls.filter(c => c.name === 'remap_get_status').length;
    h.render(); h.respond('remap_get_status', remap); await settle();
    startRemapWatcher(); startRemapWatcher(); await settle(); assert.deepEqual(told(), ['111']);
    h.advance(6000); h.fire(); await settle(); assert.equal(told().length, 1, 'one call at a time');
    const before = reads();
    h.respond('remap_set_active_app', { ok: true }); await settle();
    if (reads() === before) { h.respond('remap_get_status', remap); await settle(); }
    assert.ok(reads() > before, 'another game: the page reads again');
    h.advance(6000); h.fire(); await settle(); assert.equal(told().length, 2);
    h.reject('remap_set_active_app'); await settle();
    h.advance(2000); h.fire(); await settle(); assert.equal(told().length, 3, 'told again after a failure');
    h.advance(20000); h.fire(); await settle(); assert.equal(told().length, 4, 'a call that hangs is given up');
    h.unmount(); stopRemapWatcher(); assert.equal(h.timers.size, 0);
  }
  {
    // A macro: its page has one more key row than keys, and every change saves the whole of it.
    const macro = (keys, gap_ms = 50, together = false) => ({ keys, gap_ms, together });
    const status = m => ({ ...remap, m1_action: 'macro', m1_macro: m });
    const h = harness('remap.tsx', 'RemapPage'); h.render(); h.respond('remap_get_status', remap); await settle();
    let props = { macro: null, onMacro: macro => { props = { ...props, macro }; } };
    const row = label => find(h.render(props), label)?.props;
    const sent = () => h.calls.filter(c => c.name === 'remap_set_action').map(c => structuredClone(c.args));
    const answer = async m => { await settle(); h.respond('remap_set_action', { ok: true, state: status(m) }); await settle(); };
    const rows = () => [0, 1, 2, 3, 4].map(i => row(`Key ${i + 1}`)?.selectedOption);
    assert.equal(row('Key 1'), undefined, 'no macro, no editor');
    row('M1 button').onChange({ data: 'macro' }); assert.equal(row('Key 1'), undefined, 'its keys come with the answer');
    await answer(macro(['1', '2']));
    assert.deepEqual(sent().at(-1), ['m1', 'macro', '']);
    assert.equal(row('M1 button').description, 'Default: SteamOS behavior.', 'the warning is on the macro page');
    assert.deepEqual([rows()[0], props.macro], [undefined, null], 'the page stays, with a row to the keys');
    findSection(h.render(props), 'Edit macro').props.onOpen();
    assert.deepEqual({ ...props.macro }, { button: 'm1', scope: '' });
    assert.equal(row('M1 button'), undefined);
    assert.deepEqual(rows(), ['1', '2', '', undefined, undefined]);
    assert.equal(row('Key 2').rgOptions.length, 4, 'two keys stay');
    assert.deepEqual([row('Key 3').rgOptions[0].label, row('Key 3').rgOptions.length], ['Not used', 5]);

    row('Key 3').onChange({ data: '' }); await settle(); assert.equal(sent().length, 1, 'nothing changed');
    row('Key 3').onChange({ data: 'a' }); assert.deepEqual(rows(), ['1', '2', 'a', '', undefined]);
    await answer(macro(['1', '2', 'a']));
    assert.deepEqual(sent().at(-1), ['m1', macro(['1', '2', 'a']), '']);
    row('Key 1').onChange({ data: 'ctrl' }); await answer(macro(['ctrl', '2', 'a']));
    assert.deepEqual(sent().at(-1)[1].keys, ['ctrl', '2', 'a']);
    row('Key 4').onChange({ data: 'a' }); await answer(macro(['ctrl', '2', 'a', 'a']));
    row('Key 3').onChange({ data: '' }); assert.deepEqual(rows(), ['ctrl', '2', 'a', '', undefined], 'the next one moves up');
    await answer(macro(['ctrl', '2', 'a']));
    assert.deepEqual(sent().at(-1)[1].keys, ['ctrl', '2', 'a']);
    assert.deepEqual(M.withKey(macro(['a', 'a', 'a', 'a']), 4, '1').keys.length, 5);
    assert.equal(M.macroRows(macro(['a', 'a', 'a', 'a', 'a'])), 5, 'no sixth row');

    // Together there is no gap, and a refusal is shown at its control.
    assert.deepEqual([row('Gap between keys').value, row('Gap between keys').valueSuffix], [50, ' ms']);
    row('Press together').onChange(true); assert.equal(row('Gap between keys'), undefined, 'as pressed until the answer'); await settle();
    h.respond('remap_set_action', { ok: false, error: 'Reserved for the system.', state: status(macro(['ctrl', '2', 'a'])) }); await settle();
    assert.deepEqual([row('Press together').checked, row('Press together').description], [false, 'Reserved for the system.']);
    row('Press together').onChange(true); await answer(macro(['ctrl', '2', 'a'], 50, true));
    assert.equal(row('Gap between keys'), undefined);
    row('Press together').onChange(false); await answer(macro(['ctrl', '2', 'a']));

    // The slider saves once after a pause, before another change, and on close.
    let before = sent().length;
    for (const gap of [60, 70, 80]) row('Gap between keys').onChange(gap);
    assert.equal(row('Gap between keys').value, 80); await settle(); assert.equal(sent().length, before);
    const pause = [...h.timers.values()].find(timer => timer.delay === 450);
    pause.fn(); h.render(); await answer(macro(['ctrl', '2', 'a'], 80));
    assert.deepEqual(sent().slice(before), [['m1', macro(['ctrl', '2', 'a'], 80), '']]);
    before = sent().length;
    row('Gap between keys').onChange(90); row('Key 1').onChange({ data: '1' }); h.render();
    await answer(macro(['ctrl', '2', 'a'], 90)); await answer(macro(['1', '2', 'a'], 90));
    assert.deepEqual(sent().slice(before).map(args => args[1]), [macro(['ctrl', '2', 'a'], 90), macro(['1', '2', 'a'], 90)]);
    before = sent().length;
    row('Gap between keys').onChange(100); const late = row('Gap between keys'); h.unmount(); await settle();
    assert.deepEqual(sent().slice(before).map(args => args[1].gap_ms), [100], 'saved on close');
    late.onChange(110); await settle(); assert.equal(sent().length, before + 1);
    h.respond('remap_set_action', { ok: true, state: remap }); await settle();
    assert.ok(![...h.timers.values()].some(timer => timer.delay === 450));
  }
  {
    // One "Edit macro" row under each button with a macro: the macro in one line, and the way to its page.
    const macro = (keys, gap_ms = 50, together = false) => ({ keys, gap_ms, together });
    const both = { ...remap, desktop_action: 'macro', desktop_macro: macro(['ctrl', 'a'], 50, true),
      m1_action: 'macro', m1_macro: macro(['a', '1', 'gone'], 200) };
    const own = { ...both, app_id: '111', per_game: true };
    const h = harness('remap.tsx', 'RemapPage');
    let props = { macro: null, left: null, onMacro: open => { props = { ...props, macro: open }; } };
    const draw = () => h.render(props), row = label => find(draw(), label)?.props;
    const links = () => nodes(draw()).filter(node => node.props?.title === 'Edit macro').map(node => node.props);
    const read = async status => { h.advance(10000); h.fire(); await settle(); h.respond('remap_get_status', status); await settle(); draw(); };
    const open = index => { props = { ...props, left: null }; links()[index].onOpen(); draw(); };
    const main = () => props.macro === null && !!row('M1 button');
    draw(); h.respond('remap_get_status', both); await settle();
    assert.deepEqual(links().map(link => link.description), ['Ctrl + A', 'A → 1 → gone · 200 ms']);
    assert.deepEqual(nodes(draw()).map(node => node.props?.label ?? node.props?.title).filter(name => /button$|^Edit/.test(name ?? '')),
      ['Desktop button', 'Edit macro', 'Page button', 'M1 button', 'Edit macro', 'M2 button']);
    assert.deepEqual(links().map(link => link.focus), [false, false], 'a row that appears leaves the focus alone');
    props = { ...props, left: 'm1' }; assert.deepEqual(links().map(link => link.focus), [false, true]);
    h.visible(false); assert.deepEqual(links().map(link => link.focus), [false, false], 'not while Quick Access is closed'); h.visible(true);
    await settle(); h.respond('remap_get_status', both); await settle();

    // The last row can take the focus; the game is named only when the macro is its own.
    open(1);
    const last = nodes(draw()).filter(node => node.type === 'Field').at(-1).props;
    assert.deepEqual([last.focusable, last.description], [true, M.MACRO_NOTE]);
    assert.equal(find(draw(), 'Settings for Game'), undefined);

    // The page goes back by itself: another action, other settings, mapping off, no controller.
    const gone = { ...both, m1_action: 'f1', m1_macro: null };
    for (const [why, next] of Object.entries({ action: gone, scope: own, off: { ...both, enabled: false }, away: { ...both, supported: false } })) {
      await read(both); if (!props.macro) open(1);
      assert.ok(row('Key 1'), why); await read(next); assert.ok(props.macro === null, why);
      if (why !== 'away') assert.ok(main(), why);
      if (why === 'off') assert.equal(links().length, 0, 'nothing to edit while mapping is off');
    }
    await read({ ...both, app_id: '111' }); open(1); await read({ ...both, app_id: '222' });
    assert.ok(row('Key 1'), 'another game with the same global buttons changes nothing');
    await read(own); assert.ok(main()); open(1);
    assert.equal(row('Settings for Game').description, 'Only Game uses these settings.');

    // Going back saves the gap at once, for the settings it was changed in; a refusal then shows at the row.
    row('Gap between keys').onChange(300); props = { ...props, macro: null, left: 'm1' }; draw();
    assert.equal(links()[1].description, 'A → 1 → gone · 300 ms'); await settle();
    assert.deepEqual(structuredClone(h.calls.at(-1).args), ['m1', macro(['a', '1', 'gone'], 300), '111']);
    h.respond('remap_set_action', { ok: false, error: 'The running game changed.', state: own }); await settle();
    assert.deepEqual(links().map(link => link.description), ['Ctrl + A', 'The running game changed.']);
    assert.ok(![...h.timers.values()].some(timer => timer.delay === 450));

    // A failed read is told on this page too.
    open(1); h.advance(10000); h.fire(); await settle(); h.reject('remap_get_status'); await settle();
    assert.match(text(draw()), /Button mapping status not updated/);
    h.unmount();
    assert.deepEqual(M.BUTTONS.map(({ id }) => M.macroTitle(id)), ['Desktop macro', 'Page macro', 'M1 macro', 'M2 macro']);
  }
  console.log('Remap page verified.');
});
