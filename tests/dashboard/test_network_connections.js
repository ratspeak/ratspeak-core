#!/usr/bin/env node
// Network's Connectivity, run from the shipped health.js, network_view.js and the kit
// against a stub page: one entry per saved connection (a server's clients and the
// devices Local Network finds are part of it, counted once), a connection that could
// not start says so where it is listed, and the tray's New Interface opens each kind.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const js = name => fs.readFileSync(path.join(__dirname, '..', '..', 'dashboard', 'static', 'js', name), 'utf8');
const modals = js('modals.js');
const range = (src, from, to) => {
    const a = src.indexOf(from), b = src.indexOf(to, a);
    assert(a >= 0 && b > a, from);
    return src.slice(a, b);
};
const fn = (src, name) => {
    const start = src.indexOf('function ' + name + '(');
    assert(start >= 0, name);
    let depth = 0;
    for (let i = src.indexOf('{', start); i < src.length; i++) {
        if (src[i] === '{') depth++;
        if (src[i] === '}' && --depth === 0) return src.slice(start, i + 1);
    }
    throw new Error('unterminated ' + name);
};

function stubEl() {
    const classes = new Set();
    return {
        style: { setProperty() {} }, dataset: {}, children: [], childElementCount: 0, scrollTop: 0,
        classList: { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c), toggle() {} },
        setAttribute() {}, getAttribute() { return null; }, addEventListener() {}, appendChild() {}, remove() {},
        querySelector() { return null; }, querySelectorAll() { return []; }, closest() { return null; },
        getBoundingClientRect() { return { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }; },
        scrollIntoView() {}, focus() {},
    };
}

function page(opts) {
    opts = opts || {};
    const calls = [], opened = [];
    const root = stubEl(), servers = stubEl();
    root.listeners = {};
    root.addEventListener = (type, f) => { root.listeners[type] = f; };
    let html = '', serversHtml = '';
    Object.defineProperty(root, 'innerHTML', { get: () => html, set: v => { html = v; root.childElementCount = v ? 1 : 0; } });
    Object.defineProperty(servers, 'innerHTML', { get: () => serversHtml, set: v => { serversHtml = v; servers.childElementCount = v ? 1 : 0; } });
    servers.listeners = {};
    servers.addEventListener = (type, f) => { servers.listeners[type] = f; };
    servers.contains = () => true;
    // Ways exist as cards so showWay can reach them.
    root.querySelector = sel => (/^\.net-way\.k-/.test(sel) ? stubEl() : null);
    const context = {
        console, Object, Array, JSON, Math, Date, Number, String, Promise, Set, Map, RegExp, isFinite, parseInt, parseFloat,
        setTimeout: f => { f(); return 1; }, clearTimeout() {}, setInterval: () => 1, requestAnimationFrame: () => 1,
        getComputedStyle: () => ({ getPropertyValue: () => '', position: 'static' }),
        navigator: { userAgent: 'Macintosh' },
        document: {
            readyState: 'complete', visibilityState: 'visible', hidden: false,
            documentElement: stubEl(), body: stubEl(),
            getElementById: id => (id === 'network-root' ? root : id === 'hosting-servers-body' ? servers : null),
            querySelector: () => null, querySelectorAll: () => [], createElement: () => stubEl(), addEventListener() {},
        },
        escapeHtml: v => String(v).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;'),
        isCompactLayout: () => false,
        isViewActive: () => true,
        showToast() {},
        openRnodeModal: mode => opened.push(['radio', mode]),
        openHostModal: () => opened.push(['host']),
        switchView: view => opened.push(['view', view]),
        openConnectModal: () => opened.push(['server']),
        showAutoInterfaceConfigSheet: () => opened.push(['local']),
        lastStats: null,
    };
    context.window = context;
    context.addEventListener = () => {};
    context.matchMedia = () => ({ matches: false, addEventListener() {} });
    context.MutationObserver = function() { this.observe = () => {}; };
    context.RS = {
        listen() {},
        invoke(name, args) {
            calls.push([name, args === undefined ? null : JSON.parse(JSON.stringify(args))]);
            if (name === 'api_ble_peer_available') return Promise.resolve({ available: true });
            if (name === 'api_ble_peer_status') return Promise.resolve(opts.bleStatus || { enabled: false, state: 'off' });
            if (name === 'set_ble_peer_duration') return Promise.resolve({ enabled: true, paused: false, expires_at: 99, duration: args.durationSecs });
            return Promise.resolve(null);
        },
    };
    vm.createContext(context);
    vm.runInContext(js('ui_kit.js'), context, { filename: 'ui_kit.js' });
    vm.runInContext(
        range(modals, '// The Network screen lists these', 'function _trapFocus') +
        fn(modals, '_statsNameMatchesConfig') + '\n' + fn(modals, 'getInterfaceLiveStatus') + '\n' +
        fn(modals, '_connectMatchingPublicInterface') + '\n' + fn(modals, 'connectTroubleText') + '\n' +
        fn(modals, '_publicServerState') + '\n' + 'var _publicServerJoins = {};',
        context, { filename: 'modals-slice.js' });
    if (opts.android) {
        // Nearby devices through the window's gate: each ask is recorded by kind and answered with
        // opts.android.answer (granted, denied, or blocked once Android stops asking).
        const android = opts.android;
        android.asks = [];
        android.settings = 0;
        context.hasAndroidBridge = () => true;
        context.RatspeakAndroid = {
            hasBlePermissions: () => !!android.granted,
            blePermissionStatus: () => (android.granted ? 'granted' : android.status || 'prompt'),
            askBlePermission(kind) {
                android.asks.push(kind);
                const answer = android.answer;
                android.granted = answer === 'granted';
                Promise.resolve().then(() => context._onBlePermissionResult(answer === 'granted', answer));
            },
            openAppPermissionSettings() { android.settings++; return true; },
        };
        vm.runInContext(range(modals, "// Android's Nearby devices, asked through the window", 'function updateBlePeerToggle'),
            context, { filename: 'modals-permissions.js' });
    }
    vm.runInContext(js('health.js'), context, { filename: 'health.js' });
    context.networkStartupWarnings = () => opts.warnings || [];
    vm.runInContext(js('network_view.js'), context, { filename: 'network_view.js' });
    const NV = context.RS.networkView;
    NV.mapCollapsed = true;
    return { context, calls, opened, NV, root, servers, html: () => html, serversHtml: () => serversHtml };
}

const CONFIG = {
    rnode: [{ name: 'Radio', port: '/dev/ttyACM0', frequency: '915000000', enabled: true },
        { name: 'Radio 2', port: '/dev/ttyACM1', frequency: '868100000', enabled: true }],
    auto: [{ name: 'Default Interface', enabled: true }],
    tcp_client: [], backbone_client: [], backbone_server: [],
    tcp_server: [{ name: 'Home server', listen_ip: '0.0.0.0', listen_port: '4242', enabled: true }],
    lifecycle: { paused_all: false, paused_names: [], ble_peer_paused: false, paused_count: 0, off: [] },
    mobile_hardware: {},
};
function stats(radio2Online) {
    return {
        connected: true,
        interface_stats: { interfaces: [
            { name: 'Home server', type: 'TCPServerInterface', online: true, txb: 1000, rxb: 2000, clients: 2 },
            { name: 'Client on Home server', type: 'TCPClientInterface', parent: 'Home server', online: true, txb: 600, rxb: 900 },
            { name: 'Client on Home server 2', type: 'TCPClientInterface', parent: 'Home server', online: true, txb: 400, rxb: 1100 },
            { name: 'Default Interface', type: 'AutoInterface', online: true, txb: 50, rxb: 70, peers: 3 },
            { name: 'AutoInterfacePeer[en0/fe80::1]', type: 'AutoInterfacePeer', parent: 'Default Interface', online: true, txb: 50, rxb: 70 },
            { name: 'Radio', type: 'RNodeInterface', online: true, txb: 10, rxb: 20 },
            { name: 'Radio 2', type: 'RNodeInterface', online: !!radio2Online, txb: 0, rxb: 0 },
        ] },
    };
}

const tests = [];
const test = (name, f) => tests.push({ name, f });

test('one entry per saved connection; clients and found devices are part of theirs', () => {
    const p = page();
    p.context.lastStats = stats(true);
    p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
    const items = p.context.networkConnectionItems().map(i => [i.iface.name, i.section]);
    assert.deepEqual(JSON.parse(JSON.stringify(items)), [['Home server', 'host'], ['Default Interface', 'local'], ['Radio', 'lora'], ['Radio 2', 'lora']]);
    // A client whose server row is missing for a poll still never becomes a connection.
    const orphaned = stats(true);
    orphaned.interface_stats.interfaces = orphaned.interface_stats.interfaces.filter(r => r.name !== 'Home server');
    p.context.lastStats = orphaned;
    const names = p.context.networkConnectionItems().map(i => i.iface.name);
    assert(!names.some(n => /^Client on/.test(n)), 'a server client is never a row of its own');
    assert(names.includes('Home server'), 'the saved server still shows');
    const totals = p.context.interfaceStatsTotals(stats(true).interface_stats.interfaces);
    assert.deepEqual(JSON.parse(JSON.stringify(totals)), { txb: 1060, rxb: 2090 }, "a server's bytes count once, with its clients'");
});

test("Local Network counts its devices on the card; a hosted server lives on Hosting with its clients", () => {
    const p = page();
    p.context.lastStats = stats(true);
    p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
    p.NV.render(true);
    assert.match(p.html(), /On · 3 peers/);
    assert.doesNotMatch(p.html(), /Home server/, 'hosted servers are not on Network');
    assert.doesNotMatch(p.html(), /k-host/, 'no Host way');
    assert.doesNotMatch(p.html(), /AutoInterfacePeer/, 'no row for a found device');

    // Hosting › Servers: the server, its port and clients, its switch, and Add a server.
    const servers = p.serversHtml();
    assert.doesNotMatch(servers, /ui-section-title">Servers/, 'Hosting\'s panel header names Servers');
    assert.match(servers, /Home server/);
    assert.match(servers, /Port 4242 · 2 clients/);
    assert.match(servers, /data-act="host-one" data-id="Home server" checked/);
    assert.match(servers, /data-act="host-add"/);
    assert.doesNotMatch(servers, /Client on Home server/, 'no row for a client');
    p.context.openInterfaceEdit = (type, name) => p.opened.push(['edit', type, name]);
    p.servers.listeners.click({ target: { closest: () => ({ getAttribute: n => (n === 'data-act' ? 'host-edit' : 'Home server') }) } });
    p.servers.listeners.click({ target: { closest: () => ({ getAttribute: n => (n === 'data-act' ? 'host-add' : null) }) } });
    assert.deepEqual(JSON.parse(JSON.stringify(p.opened.slice(-2))), [['edit', 'tcp_server', 'Home server'], ['host']]);
    p.servers.listeners.change({ target: { checked: false, getAttribute: n => (n === 'data-act' ? 'host-one' : 'Home server') } });
    assert.deepEqual(JSON.parse(JSON.stringify(p.calls.at(-1))),
        ['pause_interface', { args: { name: 'Home server', iface_type: 'tcp_server', off: true } }]);
});

test('a connection that could not start says so on its row; one that is up does not', () => {
    const p = page({ warnings: [{ interface: 'Radio 2', message: 'The serial port could not be opened.' },
        { interface: 'Radio', message: 'Recovered since.' }] });
    p.context.lastStats = stats(false);
    p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
    p.NV.render(true);
    const html = p.html();
    assert.match(html, /aria-label="Radio 2, Could not start\. Show details"/);
    assert.match(html, /aria-label="Radio, Connected\. Show details"/);
    assert.equal(p.context.interfaceHasConnectionRow('Radio 2'), true);
    assert.equal(p.context.interfaceHasConnectionRow('Serial port'), false, 'a kind without a row still toasts');
    const early = page();
    assert.equal(early.context.interfaceHasConnectionRow('Radio 2'), null, 'unknown before the interface list');
});

test("New Interface opens each kind's own setup", async () => {
    const p = page();
    p.context.lastStats = stats(true);
    p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
    assert.equal(p.NV.openAdd('lora'), true);
    assert.equal(p.NV.openAdd('host'), true);
    assert.deepEqual(JSON.parse(JSON.stringify(p.opened)), [['radio', 'ble'], ['view', 'hosting'], ['host']], 'a new server opens on Hosting');
    assert.equal(p.NV.openAdd('tcp'), true);
    assert.match(p.html(), /Add your own server/, 'the Internet way shows its servers to join');
    assert.equal(p.NV.openAdd('ble'), true);
    for (let i = 0; i < 10; i++) await Promise.resolve();
    assert(p.calls.some(c => c[0] === 'enable_ble_peer_interface'), 'Bluetooth Peer turns on');
    assert.equal(p.NV.openAdd('elsewhere'), false);
    const nav = js('nav.js');
    const kinds = nav.slice(nav.indexOf('var APP_ROUTE_ADD_KINDS = ['), nav.indexOf('];', nav.indexOf('var APP_ROUTE_ADD_KINDS = [')));
    for (const kind of ['tcp', 'ble', 'local', 'lora', 'host']) assert(kinds.includes("'" + kind + "'"), kind);
});

// On a Pixel, Bluetooth Peer came on without Nearby devices, so Ratspeak said "Needs permission"
// and nothing asked. Turning it on asks first; once only Settings can grant it, they open and it turns
// on anyway, so the host starts it when allowed.
test('Bluetooth Peer on Android asks for Nearby devices before it turns on', async () => {
    const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
    for (const [answer, on, settings] of [['granted', true, 0], ['denied', false, 0], ['blocked', true, 1]]) {
        const android = { granted: false, answer };
        const p = page({ android });
        p.context.lastStats = stats(true);
        p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
        p.NV.openAdd('ble');
        await settle();
        assert.deepEqual(android.asks, ['user'], answer + ': asked once');
        assert.equal(p.calls.some(c => c[0] === 'enable_ble_peer_interface'), on, answer);
        assert.equal(android.settings, settings, answer + ': Settings');
    }
});

// The hand-off from Ratspeak's "Needs permission" asks (the window's gate holds it until the window is in
// front); the host, waiting for the permission, starts Bluetooth Peer itself, so nothing is turned off and on.
test("Ratspeak's hand-off asks for the permission Bluetooth Peer waits for", async () => {
    const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
    const waiting = { enabled: true, state: 'permission_needed' };
    const android = { granted: false, answer: 'granted' };
    const p = page({ android, bleStatus: waiting });
    p.context._blePeerEnabled = true;
    p.context._blePeerDuration = 3600;
    p.context.lastStats = stats(true);
    p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
    p.NV.openAdd('ble');
    await settle();
    assert.deepEqual(android.asks, ['user']);
    assert.equal(p.calls.some(c => /ble_peer_interface$/.test(c[0])), false, 'nothing turned off and on');
    const blocked = { granted: false, answer: 'blocked', status: 'blocked' };
    const q = page({ android: blocked, bleStatus: waiting });
    q.context._blePeerEnabled = true;
    q.NV.openAdd('ble');
    await settle();
    assert.equal(blocked.settings, 1, 'only Settings can grant it: they open');
    for (const status of [{ enabled: true, state: 'starting' }, { enabled: false, state: 'off' }]) {
        const quiet = { granted: false, answer: 'granted' };
        const r = page({ android: quiet, bleStatus: status });
        r.context._blePeerEnabled = status.enabled;
        r.context.lastStats = stats(true);
        r.context.applyNetworkInterfacePayload(CONFIG, { render: false });
        r.NV.openAdd('ble');
        await settle();
        assert.equal(r.calls.some(c => c[0] === 'api_ble_peer_status'), true, status.state);
        assert.deepEqual(quiet.asks, status.enabled ? [] : ['user'], status.state + ': only turning it on asks');
    }
});

// Coming to the front or attached again with Bluetooth Peer waiting asks as an arrival (the gate asks once);
// on, starting or off it asks nothing.
test('arriving with Bluetooth Peer waiting for its permission asks', async () => {
    const settle = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };
    for (const [status, asks] of [[{ enabled: true, state: 'permission_needed' }, ['arrival']], [{ enabled: true, state: 'starting' }, []],
        [{ enabled: false, state: 'off' }, []], [{ enabled: true, state: 'on' }, []]]) {
        const android = { granted: false, answer: 'denied' };
        const p = page({ android, bleStatus: status });
        p.context._askBlePermissionOnArrival();
        await settle();
        assert.deepEqual(android.asks, asks, status.state);
    }
    const host = js('host.js');
    assert.match(fn(host, 'applyHostState'), /_hostWasReady = true;[\s\S]*_askBlePermissionOnArrival\(\)/, 'each attach asks');
    assert.match(modals, /addEventListener\('rs-window-resumed', _askBlePermissionOnArrival\)/, 'each return to the front asks');
});

// Read on the Pixel linked to a Mac running rnsd-rs: "Nobody found yet" while a device was connected.
test('Bluetooth Peer counts linked devices that have not sent their name yet', () => {
    for (const [unnamed, title, sub] of [[1, '1 device connected', 'Waiting for its name'], [2, '2 devices connected', 'Waiting for their names']]) {
        const p = page();
        p.context._blePeerEnabled = true;
        p.context._blePeerUnnamed = unnamed;
        p.context._deriveBlePeerState = () => 'starting';
        p.context.lastStats = stats(true);
        p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
        p.NV.render(true);
        const html = p.html();
        assert.match(html, new RegExp(title), title);
        assert.match(html, new RegExp(sub), sub);
        assert.doesNotMatch(html, /Nobody found yet/, 'not while a device is linked');
    }
});

// Both read on the Pixel: "Bluetooth permission needed" over a "Looking nearby…" row, "Connecting…" on its map
// node, and a row that said to turn it off and on. Blocked, it is not looking: one word everywhere, one way to allow it.
test('Bluetooth Peer blocked by the phone says so once, with the way to allow it', () => {
    for (const [state, looking] of [['starting', true], ['permission_needed', false], ['bluetooth_off', false]]) {
        const p = page();
        p.context._blePeerEnabled = true;
        p.context._deriveBlePeerState = () => state;
        p.context.lastStats = stats(true);
        p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
        p.NV.render(true);
        assert.equal(/Looking nearby…/.test(p.html()), looking, state);
    }
    for (const [status, action] of [['prompt', 'Allow Nearby devices'], ['blocked', 'Allow in Settings']]) {
        const android = { granted: false, answer: 'granted', status };
        const p = page({ android });
        p.context._blePeerEnabled = true;
        p.context._deriveBlePeerState = () => 'permission_needed';
        p.context.applyNetworkInterfacePayload(CONFIG, { render: false });
        p.NV.render(true);
        const ble = p.html().slice(p.html().indexOf('net-way k-ble'), p.html().indexOf('net-way k-local'));
        assert.equal((ble.match(/Needs permission/g) || []).length >= 2, true, 'the way and its row');
        assert.doesNotMatch(ble, /Looking nearby…|Connecting…|Bluetooth permission needed|off and on|Nobody found yet/);
        assert.match(ble, new RegExp('data-act="ble-allow"[^>]*>' + action + '<'), status);
    }
});

// The contract is { durationSecs }; { args: { duration } } was refused, so no pick ever took.
test("Bluetooth Peer's Stay on for sends the contract's argument", async () => {
    const p = page();
    const pick = { tagName: 'BUTTON', textContent: '1 hour', getAttribute: n => (n === 'data-act' ? 'ble-dur' : n === 'data-v' ? '3600' : null) };
    p.root.listeners.click({ target: { closest: sel => (sel === '[data-act]' ? pick : null) } });
    for (let i = 0; i < 5; i++) await Promise.resolve();
    assert.deepEqual(JSON.parse(JSON.stringify(p.calls.filter(c => c[0] === 'set_ble_peer_duration'))),
        [['set_ble_peer_duration', { durationSecs: 3600 }]]);
    assert.equal(p.context._blePeerDuration, 3600);
    assert.equal(p.context._blePeerExpiresAt, 99);
});

test('Local Network from New Interface switches on when it is off', () => {
    const p = page();
    const off = Object.assign({}, CONFIG, { auto: [] });
    p.context.lastStats = { connected: true, interface_stats: { interfaces: [] } };
    p.context.applyNetworkInterfacePayload(off, { render: false });
    p.NV.openAdd('local');
    assert.deepEqual(JSON.parse(JSON.stringify(p.opened)), [['local']]);
});

test('Local Network with none set up: the switch stays on while its setup is open; off turns it off at once', () => {
    const p = page();
    const off = Object.assign({}, CONFIG, { auto: [] });
    p.context.lastStats = { connected: true, interface_stats: { interfaces: [] } };
    p.context.applyNetworkInterfacePayload(off, { render: false });
    const flip = checked => ({ target: { closest: sel => (sel === 'input[data-act]' ? { getAttribute: () => 'local', checked } : null) } });
    const card = () => p.html().split('Local Network')[1].split('net-way')[0];
    p.root.listeners.change(flip(true));
    assert.deepEqual(JSON.parse(JSON.stringify(p.opened)), [['local']]);
    assert.ok(/data-act="local" checked/.test(p.html()), 'on while setup is open');
    assert.ok(!/>Off</.test(card()), 'never "Off" beside a switch that is on');
    p.root.listeners.change(flip(false));
    assert.ok(!/data-act="local" checked/.test(p.html()), 'off at once');
    assert.equal(p.calls.some(c => c[0] === 'disable_auto_interface'), false, 'nothing to turn off');
});

test('the reminder to save a phrase stays until it is saved or closed', () => {
    const p = page();
    const noted = [], viewed = [], exported = [];
    let ident = { hash: 'a1', display_name: 'Rat <One>', has_mnemonic: true, backup: 'unsaved' };
    p.context.activeIdentity = () => ident;
    p.context.activeIdentityHash = 'a1';
    p.context.identityDisplayName = i => i.display_name;
    p.context.exportIdentityBackup = hash => exported.push(hash);
    p.context.RS.recoveryPhrase = { note: (hash, backup) => noted.push([hash, backup]), view: i => viewed.push(i.hash) };
    const press = act => p.root.listeners.click({
        target: { closest: sel => (sel === '[data-act]' ? { tagName: 'BUTTON', getAttribute: name => (name === 'data-act' ? act : null) } : null) }
    });
    p.NV.render();
    assert.ok(p.html().includes('<b>Save your recovery phrase.</b> Without it, you could lose Rat &lt;One&gt; and your messages.'));
    assert.ok(/data-act="backup-dismiss" aria-label="Dismiss"/.test(p.html()));
    press('backup-save');
    press('backup-dismiss');
    assert.deepEqual([viewed, noted], [['a1'], [['a1', 'dismissed']]]);
    ident = Object.assign({}, ident, { has_mnemonic: false });
    p.NV.render();
    assert.ok(p.html().includes('<b>Save a backup.</b>'));
    press('backup-save');
    assert.deepEqual(exported, ['a1']);
    for (const quiet of [{ backup: 'dismissed' }, { backup: 'saved' }, { backup: undefined }, { backup: 'unsaved', is_hardware: true }]) {
        ident = Object.assign({ hash: 'a1', display_name: 'Rat', has_mnemonic: true }, quiet);
        p.NV.render();
        assert.ok(!p.html().includes('net-backup'), JSON.stringify(quiet));
    }
});

(async () => {
    let failures = 0;
    for (const { name, f } of tests) {
        try {
            await f();
            console.log('  ok  ' + name);
        } catch (error) {
            failures++;
            console.error('FAIL  ' + name);
            console.error(error && error.stack ? error.stack : error);
        }
    }
    if (failures) {
        console.error(failures + ' failure(s)');
        process.exit(1);
    }
    console.log('all ' + tests.length + ' Network connection checks passed');
})();
