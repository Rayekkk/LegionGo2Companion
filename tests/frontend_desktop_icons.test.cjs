// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md
// UiIcon.qml draws the Overview icon for a name it does not know, so every name the Desktop app uses needs its own path.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const folder = path.join(__dirname, '../desktop/native');
const read = name => fs.readFileSync(path.join(folder, name), 'utf8');
const all = (text, pattern) => [...text.matchAll(pattern)].map(match => match[1]);

const known = all(read('UiIcon.qml'), /^\s+(\w+):"M/gm);
const menu = all(read('Main.qml'), /\{id:"(\w+)",label:/g);
// A card without its own owner belongs to its section.
const cards = all(read('ModulePage.qml'), /^\s+(\w+):\[\{title:/gm).concat(all(read('ModulePage.qml'), /\bowner:"(\w+)"/g));
const named = fs.readdirSync(folder).filter(name => name.endsWith('.qml'))
  .flatMap(name => all(read(name), /\b(?:icon|UiIcon \{[^}]*?\bname):"(\w+)"/g));
for (const [where, names, sample] of [['menu', menu, 'overview'], ['cards', cards, 'firmware'], ['named', named, 'warning']]) {
  assert.ok(names.includes(sample), `${where}: the names are found in the QML`);
  assert.deepEqual([...new Set(names)].filter(name => !known.includes(name)), [], `${where}: every icon has its own path`);
}
