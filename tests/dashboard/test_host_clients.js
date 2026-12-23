#!/usr/bin/env node
'use strict';

// Connected apps on the network service card: payload validation, ordering,
// labels, visibility and safe rendering.

var assert = require('assert');
var fs = require('fs');
var path = require('path');
var vm = require('vm');

var dashboardRoot = path.join(__dirname, '..', '..', 'dashboard');
function read(relative) {
    return fs.readFileSync(path.join(dashboardRoot, relative), 'utf8');
}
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

var hostSource = read('static/js/host.js');
var stateSource = read('static/js/state.js');
var html = read('index.html');
var relativeStart = stateSource.indexOf('window.RS.relativeTimeFrom = function');
var helpers = stateSource.slice(relativeStart, stateSource.indexOf('\n};\n', relativeStart) + 3) + '\n' +
    functionSource(stateSource, 'escapeHtml');

function plain(value) { return JSON.parse(JSON.stringify(value)); }
function flush() {
    return new Promise(function(resolve) { setImmediate(resolve); });
}
function element() {
    return {
        hidden: false, textContent: '', innerHTML: '', dataset: {},
        addEventListener: function() {}
    };
}

function loadHost(hostState, clients) {
    var elements = {};
    ['host-card', 'host-card-meta', 'host-clients', 'host-clients-list'].forEach(function(id) {
        elements[id] = element();
    });
    elements['host-clients'].hidden = true;
    var listeners = {};
    var invokes = [];
    var RS = {
        invoke: function(name) {
            invokes.push(name);
            if (name === 'host_state') return Promise.resolve(hostState);
            if (name === 'host_clients') return Promise.resolve(clients);
            return new Promise(function() {});
        },
        listen: function(name, handler) {
            listeners[name] = handler;
            return Promise.resolve(function() {});
        }
    };
    var context = {
        RS: RS,
        window: { RS: RS, location: { reload: function() {} } },
        document: {
            body: { dataset: {} },
            getElementById: function(id) { return elements[id] || null; },
            addEventListener: function() {}
        }
    };
    vm.createContext(context);
    vm.runInContext(helpers, context, { filename: 'host-helpers.js' });
    vm.runInContext(hostSource, context, { filename: 'host.js' });
    return { context: context, elements: elements, listeners: listeners, invokes: invokes };
}

var NOW = 1800000000;
var READY = { state: 'ready', host_version: '1.0.31', identity: { locked: false, active: 'a1b2' } };

async function main() {
    var harness = loadHost(READY, []);
    var c = harness.context;
    assert(harness.invokes.includes('host_clients'), 'the list must load with the page');
    assert.strictEqual(typeof harness.listeners.host_clients, 'function', 'the list must follow host_clients events');

    var rows = plain(c.hostClientRows([
        { id: 'cli-1', kind: 'cli', app_version: '', visible: false, connected_at: NOW - 30 },
        { id: 'net-1', kind: 'network_app', app_version: '1.0.31', visible: true, connected_at: NOW - 600 },
        { id: 'msg-late', kind: 'messenger', app_version: '1.0.31', visible: false, connected_at: NOW - 7200 },
        { id: 'msg-early', kind: 'messenger', app_version: '1.0.30', visible: true, connected_at: NOW - 90000 },
        { id: 'bad-kind', kind: 'robot', visible: true, connected_at: NOW },
        { kind: 'browser', visible: true, connected_at: NOW },
        null
    ], NOW));
    assert.deepStrictEqual(rows.map(function(row) { return row.id; }), ['msg-early', 'msg-late', 'net-1', 'cli-1'],
        'apps group by kind, oldest connection first, and malformed entries are dropped');
    assert.deepStrictEqual(rows[0], {
        id: 'msg-early', kind: 'messenger', name: 'Ratspeak', current: false, visible: true,
        meta: 'v1.0.30 · Open · Connected 1d ago'
    });
    assert.strictEqual(rows[1].meta, 'v1.0.31 · In the background · Connected 2h ago');
    assert.strictEqual(rows[2].name, 'Ratspeak Core');
    assert.strictEqual(rows[2].current, true, 'the network app marks itself');
    assert.strictEqual(rows[3].meta, 'In the background · Connected 30s ago',
        'missing versions are omitted rather than shown blank');
    var merged = plain(c.hostClientRows([
        { id: 'window', kind: 'messenger', app_version: '1.1.0', visible: true, connected_at: NOW - 60 },
        { id: 'alerts', kind: 'messenger', app_version: '1.1.0', visible: false, connected_at: NOW - 600 }
    ], NOW));
    assert.deepStrictEqual(merged, [{
        id: 'alerts', kind: 'messenger', name: 'Ratspeak', current: false, visible: true,
        meta: 'v1.1.0 · Open · Connected 10m ago'
    }], 'one app with two connections is one row, open if either is, since its first');
    assert.strictEqual(plain(c.hostClientRows([{ id: 'x', kind: 'third_party', connected_at: 0 }], NOW))[0].meta,
        'In the background', 'an unknown connection time is omitted');
    assert.deepStrictEqual(plain(c.hostClientRows(null, NOW)), []);
    assert.deepStrictEqual(Object.keys(c.HOST_CLIENT_NAMES).sort(), plain(c.HOST_CLIENT_KINDS).sort(),
        'every client kind needs a display name');

    // Apps seen before (attached false) are not connected; the host's name wins.
    var seen = plain(c.hostClientRows([
        { id: 'known-browser', kind: 'browser', app_version: '0.1.0', visible: false, connected_at: NOW - 3600, attached: false, name: 'Ratspeak Browser' },
        { id: 'tp', kind: 'third_party', app_version: '2.0', visible: false, connected_at: NOW - 60, attached: true, name: 'Sideband' },
        { id: 'old-host', kind: 'messenger', app_version: '1.1.2', visible: false, connected_at: NOW - 60 }
    ], NOW));
    assert.deepStrictEqual(seen.map(function(row) { return [row.id, row.name]; }), [['old-host', 'Ratspeak'], ['tp', 'Sideband']],
        'only connected apps are listed; an entry without `attached` (an older host) is connected');

    // Turn off names the apps attached now, but never this one or the command line, once each, in kind order.
    var turnOff = [
        { id: 'c', kind: 'cli', attached: true },
        { id: 'known-browser', kind: 'browser', attached: false, name: 'Ratspeak Browser' },
        { id: 'n', kind: 'network_app', attached: true, name: 'Ratspeak Core' },
        { id: 't', kind: 'third_party', attached: true, name: ' Sideband ' },
        { id: 'm1', kind: 'messenger', attached: true },
        { id: 'm2', kind: 'messenger', attached: false, name: 'Ratspeak' },
        { id: 'r', kind: 'robot', name: 'Robot' }
    ];
    assert.deepStrictEqual(plain(c.hostOfflineAppNames(turnOff)), ['Ratspeak', 'Sideband'], 'an app that isn\'t running loses nothing');
    assert.deepStrictEqual(plain(c.hostOfflineAppNames([{ id: 'known-browser', kind: 'browser', attached: false, name: 'Ratspeak Browser' }])), []);
    assert.deepStrictEqual(plain(c.hostOfflineAppNames([{ id: 'b', kind: 'browser' }])), ['Ratspeak Browser'], 'an older host lists only attached apps');
    assert.strictEqual(c.hostTurnOffMessage(['Ratspeak', 'Ratspeak Browser', 'Sideband']),
        'Ratspeak, Ratspeak Browser, and Sideband go offline. Messages wait until you turn it on again.');
    assert.strictEqual(c.hostTurnOffMessage(['Ratspeak', 'Ratspeak Browser']),
        'Ratspeak and Ratspeak Browser go offline. Messages wait until you turn it on again.');
    assert.strictEqual(c.hostTurnOffMessage(['Ratspeak']), 'Ratspeak goes offline. Messages wait until you turn it on again.');
    assert.strictEqual(c.hostTurnOffMessage(c.hostOfflineAppNames(null)), 'Messages wait until you turn it on again.');

    await flush();
    harness.listeners.host_clients([
        { id: 'net-1', kind: 'network_app', app_version: '1.0.31', visible: true, connected_at: Math.floor(Date.now() / 1000) - 5 },
        { id: 'tp-1', kind: 'third_party', app_version: '<img src=x onerror=alert(1)>', visible: false, connected_at: 0 }
    ]);
    var list = harness.elements['host-clients-list'].innerHTML;
    assert.strictEqual(harness.elements['host-clients'].hidden, false);
    assert.strictEqual((list.match(/<div class="ui-prop host-client" role="listitem"/g) || []).length, 2);
    assert(list.includes('data-kind="network_app" data-visible="true"'));
    assert(list.includes('data-kind="third_party" data-visible="false"'));
    assert.strictEqual((list.match(/<span class="ui-tag">This app<\/span>/g) || []).length, 1, 'only this app carries the tag');
    assert.strictEqual((list.match(/ui-dot--online/g) || []).length, 1, 'an open window shows the online dot');
    assert(!list.includes('<img'), 'client-supplied text must be escaped');
    assert(list.includes('v&lt;img src=x onerror=alert(1)&gt;'));

    harness.listeners.host_state({ state: 'absent' });
    assert.strictEqual(harness.elements['host-clients'].hidden, true, 'a stopped service lists no apps');
    assert.strictEqual(harness.elements['host-clients-list'].innerHTML, '');
    harness.listeners.host_state({ state: 'connecting' });
    harness.listeners.host_clients('not a list');
    assert.deepStrictEqual(plain(c.hostClients), [], 'a malformed event clears the list');

    var empty = loadHost(READY, []);
    await flush();
    assert.strictEqual(empty.elements['host-clients'].hidden, true, 'the section stays hidden with no apps');

    assert(html.includes('<div class="host-clients" id="host-clients" hidden>'));
    assert(html.includes('<div class="ui-group" id="host-clients-list" role="list" aria-labelledby="host-clients-title"></div>'));

    console.log('Host clients tests passed');
}

main().catch(function(error) {
    console.error(error);
    process.exitCode = 1;
});
