#!/usr/bin/env node
// Ratspeak's welcome tour, step 1, in Ratspeak Core: official servers only,
// the address field's parsing, where Ratspeak Core lives, and the hand back,
// on the kit dialog.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.join(__dirname, '..', '..', 'dashboard');
const source = fs.readFileSync(path.join(root, 'static/js/connect_tour.js'), 'utf8');
const indexSource = fs.readFileSync(path.join(root, 'index.html'), 'utf8');
const navSource = fs.readFileSync(path.join(root, 'static/js/nav.js'), 'utf8');
const modalsSource = fs.readFileSync(path.join(root, 'static/js/modals.js'), 'utf8');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });
const flush = async () => { for (let i = 0; i < 12; i++) await Promise.resolve(); };
const same = (actual, expected) => assert.equal(JSON.stringify(actual), JSON.stringify(expected));

function element(id) {
    let html = '';
    return {
        id, hidden: false, value: '', textContent: '', className: '', children: [], listeners: {}, attrs: {},
        get innerHTML() { return html; },
        set innerHTML(value) { html = value; if (value === '') this.children = []; },
        setAttribute(k, v) { this.attrs[k] = String(v); },
        getAttribute(k) { return Object.hasOwn(this.attrs, k) ? this.attrs[k] : null; },
        addEventListener(type, fn) { this.listeners[type] = fn; },
        appendChild(child) { this.children.push(child); },
        focus() {}
    };
}

function harness(options = {}) {
    const byId = {};
    ['connect-tour', 'connect-tour-servers', 'connect-tour-status', 'connect-tour-error', 'connect-tour-home',
        'connect-tour-other', 'connect-tour-other-toggle', 'connect-tour-address', 'connect-tour-address-btn',
        'connect-tour-skip', 'connect-tour-done', 'connect-tour-close', 'connect-tour-title', 'connect-tour-note']
        .forEach(id => { byId[id] = element(id); });
    const calls = { invoke: [], dialogs: [], confirms: [], android: 0 };
    const servers = [];
    const publicList = vm.runInNewContext(
        modalsSource.slice(modalsSource.indexOf('var PUBLIC_TCP_SERVERS = ['), modalsSource.indexOf('];', modalsSource.indexOf('var PUBLIC_TCP_SERVERS = [')) + 2) +
        '\nPUBLIC_TCP_SERVERS;');
    const context = {
        console, Array, Object, String, JSON, Promise,
        setTimeout: () => 1, clearTimeout() {}, setInterval: () => 1, clearInterval() {},
        navigator: { userAgent: options.userAgent || 'Macintosh' },
        document: {
            readyState: 'complete',
            getElementById: id => byId[id] || null,
            createElement: () => { const el = element(''); servers.push(el); return el; },
            addEventListener() {}
        },
        PUBLIC_TCP_SERVERS: publicList,
        _publicServerMatchesEndpoint: (server, host, port) => server.host === host && server.port === port,
        escapeHtml: text => String(text),
        rsConfirm(opts) { calls.confirms.push(opts); return Promise.resolve(options.confirm !== false); },
        isTouchDevice: () => false,
        isAndroid: () => !!options.android,
        isIOS: () => !!options.ios,
        hasAndroidBridge: () => !!options.android,
        isTauriMobile: () => !!(options.android || options.ios),
        getInterfaceLiveStatus: () => null,
        RatspeakAndroid: { returnToRatspeak() { calls.android++; } },
        RS: {
            invoke(name, args) { calls.invoke.push([name, args]); return Promise.resolve({ delivered: true }); },
            kit: {
                icon: name => '<' + name + '>',
                dialog(opts) {
                    let open = true;
                    const dialog = { opts, closes: 0, isOpen: () => open,
                        close(value) { if (!open) return; open = false; dialog.closes++; opts.onClose(value); } };
                    calls.dialogs.push(dialog);
                    return dialog;
                }
            }
        }
    };
    context.window = context;
    vm.runInNewContext(source, context, { filename: 'connect_tour.js' });
    return { context, byId, calls, servers, tour: context.RS.connectTour };
}

test('only the three official servers are offered', () => {
    const h = harness();
    h.tour.open();
    assert.equal(h.byId['connect-tour-servers'].children.length, 3);
    const labels = h.byId['connect-tour-servers'].children.map(card => card.attrs['aria-label']);
    same(labels, ['Connect to Ruby', 'Connect to Emerald', 'Connect to Diamond']);
    assert.equal(h.calls.dialogs.length, 1, 'one kit dialog');
    assert.match(h.calls.dialogs[0].opts.head, /1 of 2/);
    assert.match(h.calls.dialogs[0].opts.head, /Connect via internet/);
    assert.match(h.calls.dialogs[0].opts.foot, /id="connect-tour-done" aria-disabled="true">Back to Ratspeak</, 'it returns where you came from: no external glyph (§15.2-3)');
    assert(h.byId['connect-tour-servers'].children.every(row => /\bui-row\b/.test(row.className)), 'servers are kit rows');
    h.tour.open();
    assert.equal(h.calls.dialogs.length, 1, 'opening twice keeps one dialog');
});

test('a row connects through add_tcp_connection and holds the others', async () => {
    const h = harness();
    h.tour.open();
    h.byId['connect-tour-servers'].children[1].listeners.click();
    await flush();
    const add = h.calls.invoke.find(([name]) => name === 'add_tcp_connection');
    same(add[1], { args: { host: '2.ratspeak.org', port: 4242, name: 'Emerald', ifac_enabled: false, ifac_network_name: '', ifac_passphrase: '' } });
    const cards = h.byId['connect-tour-servers'].children;
    assert.equal(cards[1].attrs['aria-label'], 'Connecting to Emerald');
    assert.equal(cards[0].attrs['aria-disabled'], 'true', 'one server at a time');
    assert.equal(h.byId['connect-tour-status'].textContent, 'Connecting to Emerald…');
});

test('Diamond shows its limits before joining, and a no joins nothing', async () => {
    const h = harness({ confirm: false });
    h.tour.open();
    h.byId['connect-tour-servers'].children[2].listeners.click();
    await flush();
    assert.equal(h.calls.confirms.length, 1);
    assert.equal(h.calls.confirms[0].title, 'Join Diamond?');
    assert(h.calls.confirms[0].points.length > 0, 'its limits are listed');
    assert(!h.calls.invoke.some(([name]) => name === 'add_tcp_connection'));
    const yes = harness();
    yes.tour.open();
    yes.byId['connect-tour-servers'].children[2].listeners.click();
    await flush();
    assert(yes.calls.invoke.some(([name, args]) => name === 'add_tcp_connection' && args.args.name === 'Diamond'));
});

test('the address field parses what people type', () => {
    const { parseAddress } = harness().tour;
    same(parseAddress('example.org'), { host: 'example.org', port: 4242 });
    same(parseAddress(' tcp://Example.org:4343/path '), { host: 'example.org', port: 4343 });
    same(parseAddress('[2001:db8::1]:4242'), { host: '2001:db8::1', port: 4242 });
    assert.equal(parseAddress('').error, 'Enter a server address.');
    assert.equal(parseAddress('host:99999').error, 'The port must be a number from 1 to 65535.');
    assert.equal(parseAddress('host:0').error, 'The port must be a number from 1 to 65535.');
    assert.equal(parseAddress('bad host').error, 'That isn’t a server address.');
});

test('each system is told where Ratspeak Core lives, without mechanics', () => {
    const line = (ua, android, ios) => harness({ userAgent: ua, android, ios }).tour.homeLine();
    const lead = 'This is Ratspeak\u00a0Core. It keeps you connected, and ';
    assert.equal(line('Macintosh'), lead + 'you’ll find it in the menu bar.');
    assert.equal(line('Windows NT 10.0'), lead + 'you’ll find it in the notification area of the taskbar.');
    assert.equal(line('X11; Linux x86_64'), lead + 'you can open it from your apps.');
    assert.equal(line('Linux; Android 16', true), lead + 'you can open it from Ratspeak’s Settings.');
    assert.equal(line('iPhone; CPU iPhone OS 26_2 like Mac OS X', false, true), lead + 'you’ll find it on your Home Screen.');
    assert(!/tray|background/i.test(line('X11; Linux x86_64')));
});

test('finishing hands the tour back to Ratspeak and steps aside', async () => {
    const h = harness();
    h.tour.open();
    h.byId['connect-tour-servers'].children[0].listeners.click();
    await flush();
    h.byId['connect-tour-done'].listeners.click();
    await flush();
    const route = h.calls.invoke.find(([name]) => name === 'request_app_route');
    same(route[1], { args: { app: 'messenger', route: 'tour', arg: 'announce' } });
    assert(h.calls.invoke.some(([name]) => name === 'hide_window'));

    const skipped = harness({ android: true });
    skipped.tour.open();
    skipped.byId['connect-tour-skip'].listeners.click();
    await flush();
    same(skipped.calls.invoke.find(([name]) => name === 'request_app_route')[1],
        { args: { app: 'messenger', route: 'tour', arg: 'skipped' } });
    assert.equal(skipped.calls.android, 1, 'Android returns to Ratspeak');
    assert(!skipped.calls.invoke.some(([name]) => name === 'hide_window'));

    // iOS has no hide_window: Ratspeak is opened.
    const ios = harness({ ios: true, userAgent: 'iPhone' });
    ios.tour.open();
    ios.byId['connect-tour-skip'].listeners.click();
    await flush();
    assert(ios.calls.invoke.some(([name]) => name === 'open_ratspeak'), 'iOS opens Ratspeak');
    assert(!ios.calls.invoke.some(([name]) => name === 'hide_window'));
});

test('Close, Esc, the scrim, and a swipe down end the step like Skip tour', async () => {
    const h = harness();
    h.tour.open();
    const dialog = h.calls.dialogs[0];
    dialog.close(null);
    await flush();
    same(h.calls.invoke.find(([name]) => name === 'request_app_route')[1],
        { args: { app: 'messenger', route: 'tour', arg: 'skipped' } });
    assert.equal(h.calls.invoke.filter(([name]) => name === 'request_app_route').length, 1, 'handed back once');
    assert.equal(dialog.closes, 1);
    h.tour.open();
    assert.equal(h.calls.dialogs.length, 2, 'the step opens again later');
});

test('Back to Ratspeak waits for a server; the other field steps aside while one connects', async () => {
    const h = harness();
    h.tour.open();
    assert.equal(h.byId['connect-tour-done'].attrs['aria-disabled'], 'true');
    h.byId['connect-tour-done'].listeners.click();
    await flush();
    assert(!h.calls.invoke.some(([name]) => name === 'request_app_route'), 'a disabled Back does nothing');
    assert.equal(h.byId['connect-tour-other-toggle'].hidden, false);
    h.byId['connect-tour-servers'].children[0].listeners.click();
    await flush();
    assert.equal(h.byId['connect-tour-done'].attrs['aria-disabled'], 'false');
    assert.equal(h.byId['connect-tour-other-toggle'].hidden, true);
    assert.equal(h.byId['connect-tour-other'].hidden, true);
    assert.equal(h.byId['connect-tour-note'].textContent, '', 'the cards show the state; no duplicate line');
});

test('routes: restore during setup, the recovery phrase, the connect step (nav.js)', () => {
    assert(navSource.includes("if (route.setup === 'restore') {"));
    assert(navSource.indexOf("route.setup === 'restore'") < navSource.indexOf("if (typeof needsSetup !== 'undefined' && needsSetup) return;\n    if (route.tour === 'connect')"),
        'restore is honoured during setup');
    assert(navSource.includes("if (route.action === 'backup') revealActiveRecoveryPhraseWhenLoaded();"));
    assert(navSource.includes("tour_connect: function() { return { tour: 'connect' }; },"),
        'the shared tour_connect route opens the step (test_host_routes.js covers the vocabulary)');
    assert(navSource.includes("if (typeof isTauriMobile === 'function' && isTauriMobile() && applyHostRoute(payload)) return;"));
    assert(indexSource.indexOf('static/js/modals.js') < indexSource.indexOf('static/js/connect_tour.js'));
    assert(source.includes('RS.kit.dialog({'), 'the tour is the kit dialog');
});

(async () => {
    let failures = 0;
    for (const { name, fn } of tests) {
        try {
            await fn();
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
    console.log('all ' + tests.length + ' connect tour checks passed');
})();
