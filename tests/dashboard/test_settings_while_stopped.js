#!/usr/bin/env node
'use strict';

// Settings stays reachable while the network service is stopped: the empty
// state yields to it, the rows this app answers itself keep working, and
// every other row is inert until the network runs.

var assert = require('assert');
var fs = require('fs');
var path = require('path');
var vm = require('vm');

var root = path.join(__dirname, '..', '..', 'dashboard');
function read(relative) { return fs.readFileSync(path.join(root, relative), 'utf8'); }
function functionSource(source, name) {
    var start = source.indexOf('function ' + name + '(');
    assert.notStrictEqual(start, -1, name + ' must exist');
    var depth = 0;
    for (var index = source.indexOf('{', start); index < source.length; index++) {
        if (source[index] === '{') depth++;
        if (source[index] === '}' && --depth === 0) return source.slice(start, index + 1);
    }
    throw new Error('unterminated function ' + name);
}

var host = read('static/js/host.js');
var nav = read('static/js/nav.js');
var html = read('index.html');
var css = read('static/css/11-network-app.css');
var settingsSource = read('static/js/settings.js');

// A small element tree: a panel with a host row, a wrapper holding a shell row
// beside a host row, and a shell row directly in the panel.
function node(name, attrs, children) {
    var el = {
        name: name,
        attrs: attrs || {},
        children: children || [],
        inert: false,
        classes: {},
        hasAttribute: function(key) { return Object.prototype.hasOwnProperty.call(this.attrs, key); },
        querySelector: function(selector) {
            assert.strictEqual(selector, '[data-shell-setting]');
            return find(this);
        },
        classList: null
    };
    el.classList = {
        toggle: function(cls, on) { el.classes[cls] = !!on; }
    };
    return el;
}
function find(el) {
    for (var i = 0; i < el.children.length; i++) {
        var child = el.children[i];
        if (child.hasAttribute('data-shell-setting') || find(child)) return child;
    }
    return null;
}

var theme = node('theme');
var loginItem = node('login', { 'data-shell-setting': '' });
var transport = node('transport');
var wrapper = node('wrapper', {}, [transport, loginItem]);
var closeBehavior = node('close', { 'data-shell-setting': '' });
var appearance = node('panel', {}, [theme]);
var network = node('panel', {}, [wrapper, closeBehavior]);
var view = {
    querySelectorAll: function(selector) {
        assert.strictEqual(selector, '.settings-panel');
        return [appearance, network];
    }
};

var context = {
    hostState: { state: 'absent' },
    document: { getElementById: function(id) { return id === 'view-settings' ? view : null; } }
};
vm.runInNewContext(functionSource(host, 'syncSettingsHostAvailability'), context);

context.syncSettingsHostAvailability();
assert.strictEqual(theme.inert, true, 'a host-stored row is inert while stopped');
assert.strictEqual(transport.inert, true, 'a host row beside a shell row is inert');
assert.strictEqual(wrapper.inert, false, 'a wrapper holding a shell row stays live');
assert.strictEqual(loginItem.inert, false, 'Start at login works while stopped');
assert.strictEqual(closeBehavior.inert, false, 'Stop on close works while stopped');
assert.strictEqual(theme.classes['settings-host-inert'], true);
assert.strictEqual(loginItem.classes['settings-host-inert'], false);

context.hostState = { state: 'ready' };
context.syncSettingsHostAvailability();
[theme, transport, wrapper, loginItem, closeBehavior].forEach(function(el) {
    assert.strictEqual(el.inert, false, el.name + ' is live once the network runs');
});

context.hostState = { state: 'version_mismatch' };
context.syncSettingsHostAvailability();
assert.strictEqual(theme.inert, false, 'only a stopped service disables rows');

// Wiring: every host render syncs; the nav marks the open view; the empty
// state yields to Settings only; the shell-answered rows are marked.
assert(/function renderHost\(\) \{[\s\S]*?syncSettingsHostAvailability\(\);[\s\S]*?\n\}/.test(host));
assert(/_markNavigation\(viewId\);[\s\S]{0,160}document\.body\.dataset\.view = viewId;/.test(nav));
assert(css.includes('body[data-host-state="absent"][data-view="settings"] .main-content > #view-settings.active { display: block; }'));
assert(css.includes('body[data-host-state="absent"][data-view="settings"] .host-gate { display: none; }'));
assert(!/body\[data-host-state="version_mismatch"\]\[data-view="settings"\]/.test(css),
    'an incompatible service keeps every view behind the update prompt');
assert(css.includes('body[data-host-state="absent"][data-host-turn-on="helps"] .settings-stopped-banner { display: flex;'));
assert(html.includes('id="settings-row-login-item" data-shell-setting'));
assert(html.includes('id="settings-row-close-behavior" data-shell-setting'));
assert(/class="ui-group host-card" id="host-card"[^>]* data-shell-setting/.test(html), 'the service card stays readable while stopped');
assert(/class="settings-about-block" data-shell-setting/.test(html), 'About and the update check work while stopped');
var banner = html.slice(html.indexOf('id="settings-stopped-banner"'));
banner = banner.slice(0, banner.indexOf('</button>'));
assert(banner.includes('data-host-action="start"'), 'the banner starts the network');
assert(banner.includes('<strong>Ratspeak Core is off.</strong> Turn it on to change these settings.'));
assert(banner.includes('data-host-action="start">Turn on'), 'one vocabulary: off and on');
// The second sentence shows only on a panel that holds a shell-answered row.
assert(banner.includes('<span id="settings-stopped-shell-note" hidden> Rows that don’t need it still work.</span>'));
assert(/function syncSettingsStoppedNote\(\) \{[\s\S]*?querySelectorAll\('\[data-shell-setting\]'\)[\s\S]*?!row\.hidden[\s\S]*?note\.hidden = !live;/.test(host),
    'only a shown shell-answered row earns the note');
assert(host.includes("    if (typeof syncSettingsStoppedNote === 'function') syncSettingsStoppedNote();\n}"), 'availability sync refreshes the note');
assert(settingsSource.includes("if (typeof syncSettingsStoppedNote === 'function') syncSettingsStoppedNote();"), 'switching panels refreshes the note');

// The note runs over what the selected panel shows: a hidden shell row (Linux-only Window
// rows elsewhere) earns no note.
function noteFor(rows) {
    var note = { hidden: true };
    var panel = { querySelectorAll: function() { return rows; } };
    var ctx = { document: {
        getElementById: function(id) { return id === 'settings-stopped-shell-note' ? note : null; },
        querySelector: function() { return panel; }
    } };
    vm.runInNewContext(functionSource(host, 'syncSettingsStoppedNote'), ctx);
    ctx.syncSettingsStoppedNote();
    return note.hidden;
}
var shown = { hidden: false, parentElement: { closest: function() { return null; } } };
var hiddenRow = { hidden: true, parentElement: null };
var insideHidden = { hidden: false, parentElement: { closest: function() { return {}; } } };
assert.strictEqual(noteFor([shown]), false, 'a shown shell row earns the note');
assert.strictEqual(noteFor([hiddenRow, insideHidden]), true, 'hidden shell rows do not');
assert.strictEqual(noteFor([]), true);

// The banner offers Turn on only where that is the answer.
var helps = {};
vm.runInNewContext(functionSource(host, 'hostTurnOnHelps') + functionSource(host, 'hostEncrypting') + functionSource(host, 'hostStatusModel'), helps);
[undefined, 'stopped', 'not_added', 'storage', 'keystore_unavailable'].forEach(function(blocked) {
    assert.strictEqual(helps.hostTurnOnHelps({ state: 'absent', blocked: blocked }), true, String(blocked));
});
['key_lost', 'moving', 'adopting'].forEach(function(blocked) {
    assert.strictEqual(helps.hostTurnOnHelps({ state: 'absent', blocked: blocked }), false, blocked);
});

console.log('test_settings_while_stopped: ok');
