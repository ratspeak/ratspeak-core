#!/usr/bin/env node
// First run across the page's reloads, with the network service card's controller (host.js) beside
// setup: the real index.html, setup.js and host.js over fixtures/mini_dom.js, a host that keeps its
// state across reloads, and host_state in the order a real host sends it. Setup holds the page while
// it is on screen and ends with its own reload; a setup status nobody could read never opens the app.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { createDocument, makeEvent } = require('./fixtures/mini_dom');

const dashboard = path.join(__dirname, '..', '..', 'dashboard');
const read = file => fs.readFileSync(path.join(dashboard, file), 'utf8');
const index = read('index.html');
const indexBody = /<body[^>]*>([^]*)<\/body>/.exec(index)[1].replace(/<script[^]*?<\/script>/g, '');
const bodyClass = /<body class="([^"]*)"/.exec(index)[1];
const sources = [['ui_kit.js', read('static/js/ui_kit.js')], ['locked_data.js', read('static/js/locked_data.js')],
    ['recovery_phrase.js', read('static/js/recovery_phrase.js')], ['setup.js', read('static/js/setup.js')],
    ['legal_documents.js', read('static/js/legal_documents.js')], ['host.js', read('static/js/host.js')]];

const tests = [];
const test = (name, fn) => tests.push({ name, fn });
const same = (actual, expected, message) => assert.equal(JSON.stringify(actual), JSON.stringify(expected), message);

const CURRENT = { data: '2026-11-22', terms: '2026-11-22', privacy: '2026-11-29', guidelines: '2026-11-22' };
const PHRASE = 'abandon ability able about above absent absorb abstract absurd abuse access accident';
const IDENTITY = 'a1b2c3d4e5f60718293a4b5c6d7e8f90';

function clock() {
    const c = { now: 0, timers: [], seq: 0 };
    c.setTimeout = (fn, ms) => { const id = ++c.seq; c.timers.push({ id, fn, at: c.now + (ms || 0) }); return id; };
    c.clearTimeout = id => { c.timers = c.timers.filter(t => t.id !== id); };
    c.flush = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };
    c.advance = async ms => {
        const until = c.now + ms;
        await c.flush();
        for (;;) {
            c.timers.sort((a, b) => a.at - b.at || a.id - b.id);
            const next = c.timers[0];
            if (!next || next.at > until) break;
            c.timers.shift();
            c.now = next.at;
            next.fn();
            await c.flush();
        }
        c.now = until;
        await c.flush();
    };
    return c;
}

// What outlives a page: the host, this app's preferences and the tab's sessionStorage.
function world(opts = {}) {
    const w = {
        ios: !!opts.ios,
        android: !!opts.android,
        accepted: opts.accepted === undefined ? { documents: CURRENT, at: 1 } : opts.accepted,
        session: {},
        identity: '',
        stage: 'ready',
        state: opts.state || { state: 'ready', host_version: '0.1.0', identity: { locked: false } },
        // Calls the host cannot answer, by name: how many of the next ones fail.
        failing: {},
        calls: [],
        reloads: [],
        time: clock(),
        page: null
    };
    w.unavailable = name => {
        if (!w.failing[name]) return false;
        w.failing[name]--;
        return true;
    };
    w.replies = {
        agreement_state: () => ({ accepted: w.accepted }),
        accept_agreement: args => { w.accepted = { documents: args.documents, at: 1 }; return { accepted: w.accepted }; },
        host_state: () => w.state,
        host_start: () => ({ ok: true }),
        host_clients: () => [],
        app_info: () => ({ version: '0.1.0' }),
        ratspeak_handover: () => w.handover || ({ staged: !!opts.ratspeakHolds, ratspeak_installed: !!opts.ratspeakInstalled }),
        ratspeak_start_fresh: () => ({ ok: true }),
        api_notification_settings: () => ({ enabled: false }),
        api_setup_status: () => ({ needs_setup: !w.identity }),
        api_setup_complete: () => {
            const created = !w.identity;
            w.identity = IDENTITY;
            // The host's own order: the identity is active and its runtime stopped until the restart.
            w.stage = 'stopped';
            return { ok: true, identity_hash: IDENTITY, lxmf_hash: 'f0e1d2c3b4a5968778695a4b3c2d1e0f', mnemonic: created ? PHRASE : null };
        },
        api_setup_restart: () => { w.stage = 'checking'; return { message: 'Initializing...' }; },
        api_startup_progress: () => ({ stage: w.stage, stamp: { state: 'done' } }),
        alert_permission_state: () => ({ state: w.alerts }),
        request_alert_permission: args => {
            w.asked.push(args || {});
            return w.answer ? w.answer.promise : { asked: true };
        },
        api_list_identities: () => (w.identity ? [{ hash: w.identity, display_name: 'Sam', is_active: true, has_mnemonic: true }] : []),
        hw_activate_and_unlock: () => { w.identity = IDENTITY; w.stage = 'ready'; return { ok: true }; }
    };
    // What Ratspeak holds as Core's window reads it; links opened, confirmations asked and their answer.
    w.handover = opts.handover || null;
    w.opened = [];
    w.confirms = [];
    w.confirmAnswer = true;
    // A document event the window's native side sends (rs-window-resumed, rs-ratspeak-changed).
    w.native = async type => {
        if (w.page) w.page.doc.listeners.filter(l => l.type === type).forEach(l => l.fn({ type }));
        await w.time.advance(600);
    };
    // What iOS holds for this app's alerts, and each ask.
    w.alerts = opts.alerts || 'granted';
    w.asked = [];
    // host_state as the shell sends it, to the page on screen.
    w.emit = async state => {
        w.state = Object.assign({ host_version: '0.1.0' }, state);
        if (w.page) w.page.listeners('host_state').forEach(fn => fn(w.state));
        await w.time.advance(50);
    };
    w.identityState = () => ({ state: 'ready', identity: { locked: false, active: w.identity } });
    return w;
}

// One page load over the world; a reload ends it.
async function boot(w) {
    const time = w.time;
    const doc = createDocument(indexBody);
    doc.body.className = bodyClass;
    const listeners = {};
    const page = { doc, alive: true, sheets: [] };
    const reload = by => {
        if (!page.alive) return;
        page.alive = false;
        w.page = null;
        w.reloads.push(by);
    };
    const RS = {
        appLock: { shown: () => false, clear: () => false, showRestart() {}, word: () => 'PIN', arrived() {} },
        invoke(name, args) {
            if (!page.alive) return new Promise(() => {});
            w.calls.push(name);
            if (w.missing && w.missing.includes(name)) return Promise.reject(Object.assign(new Error(name), { code: 'unknown_command' }));
            const reply = w.replies[name];
            const shell = ['agreement_state', 'accept_agreement', 'host_state', 'host_start', 'app_info', 'ratspeak_handover',
                'ratspeak_start_fresh', 'bring_ratspeak_data', 'alert_permission_state', 'request_alert_permission'].includes(name);
            if (!shell && (w.unavailable(name) || !['ready', 'starting', 'switching'].includes(w.state.state))) {
                const error = new Error('Ratspeak Core is not running');
                error.code = 'host_unavailable';
                return Promise.reject(error);
            }
            if (!reply) return Promise.resolve({});
            try { return Promise.resolve(reply(args)); } catch (error) { return Promise.reject(error); }
        },
        listen(name, fn) { (listeners[name] = listeners[name] || []).push(fn); return Promise.resolve(() => {}); },
        diag() {},
        relativeTimeFrom: () => '',
        openExternalUrl: url => { w.opened.push(url); return Promise.resolve(true); },
        copySecret: () => Promise.resolve(true)
    };
    const context = {
        window: {
            RS, matchMedia: () => ({ matches: false }), innerWidth: 390, innerHeight: 844, addEventListener() {},
            location: { href: '/', reload: () => reload('host') }
        },
        document: doc,
        MutationObserver: function() { this.observe = () => {}; },
        setTimeout: time.setTimeout, clearTimeout: time.clearTimeout,
        Intl, Math, console, Promise, JSON, Object, Number, String, Array,
        Date: class extends Date {
            constructor(...args) { if (args.length) super(...args); else super(time.now); }
            static now() { return time.now; }
        },
        sessionStorage: {
            getItem: key => (Object.hasOwn(w.session, key) ? w.session[key] : null),
            setItem: (key, value) => { w.session[key] = String(value); },
            removeItem: key => { delete w.session[key]; }
        },
        localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
        isMobile: () => w.ios || w.android,
        isTauriMobile: () => w.ios || w.android,
        isIOS: () => w.ios,
        isAndroid: () => w.android,
        escapeHtml: text => String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;'),
        showToast() {},
        loadIdentities() {},
        rsConfirm: options => { w.confirms.push(options); return Promise.resolve(w.confirmAnswer); },
        toastErrorCopy: (error, fallback) => fallback,
        RATSPEAK_DOWNLOAD_URL: 'https://ratspeak.org/download',
        // nav.js: the landing view, then a reload.
        reloadToAppLanding: () => reload('setup'),
        supportsHardwareIdentities: () => true,
        _rsBuildSheet(options, onClose) {
            const overlay = doc.createElement('div');
            const sheet = {
                options, overlay, body: doc.createElement('div'), footer: doc.createElement('div'), title: doc.createElement('h2'),
                present() {}, dismiss() { if (onClose) onClose(true); }
            };
            page.sheets.push(sheet);
            return sheet;
        }
    };
    context.window.window = context.window;
    context.RS = RS;
    vm.createContext(context);
    page.listeners = name => (page.alive ? listeners[name] || [] : []);
    w.page = page;
    doc.readyState = 'loading';
    for (const [filename, source] of sources) {
        vm.runInContext(source, context, { filename });
        await time.flush();
    }
    doc.readyState = 'interactive';
    doc.listeners.filter(l => l.type === 'DOMContentLoaded').forEach(l => l.fn());
    await time.advance(600);
    const $ = sel => doc.querySelector(sel);
    Object.assign(page, {
        context, $,
        body: () => doc.body.className.split(/\s+/).filter(Boolean),
        visible: () => doc.querySelectorAll('#view-setup .setup-step').filter(s => s.style.display !== 'none').map(s => s.id),
        // What the person sees: onboarding, the app's views, or nothing yet.
        showing() {
            const classes = page.body();
            if (classes.includes('checking-setup')) return 'nothing';
            if (classes.includes('setup-active')) return 'setup';
            return 'app';
        },
        async click(el) { assert.ok(el, 'nothing to click'); el.click(); await time.advance(600); }
    });
    return page;
}

// The steps after the identity exists: the phrase, a name, then Starting Ratspeak Core.
async function throughThePhrase(w, p) {
    same(p.visible(), ['setup-step-backup']);
    await p.click(p.$('#setup-mnemonic-cover'));
    const confirm = p.$('#setup-mnemonic-confirm');
    confirm.checked = true;
    confirm.dispatchEvent(makeEvent('change'));
    await p.click(p.$('#setup-mnemonic-continue-btn'));
    same(p.visible(), ['setup-step-2']);
    await p.click(p.$('#setup-finish-btn'));
    same(p.visible(), ['setup-step-connecting']);
}

async function createFromTheWelcome(w, p) {
    await p.click(p.$('#setup-generate-btn'));
    await w.time.advance(3000);
}

// The host's stages through api_setup_restart, as a real ratspeakd reports them (checking → stopped →
// rns → ready), and what the link makes of each.
async function runtimeStarts(w) {
    await w.emit({ state: 'starting' });
    w.stage = 'stopped';
    await w.emit(w.identityState());
    w.stage = 'rns';
    await w.emit({ state: 'starting' });
    w.stage = 'ready';
    await w.emit(w.identityState());
}

test('iOS: the page after Allow reads its setup status before it shows anything; one it could not read is asked again', async () => {
    const w = world({ ios: true, accepted: null, state: { state: 'absent', blocked: 'not_added' } });
    const welcome = await boot(w);
    same(welcome.visible(), ['setup-step-1']);
    await welcome.click(welcome.$('#setup-generate-btn'));
    for (const id of ['data', 'terms', 'privacy', 'guidelines']) {
        welcome.$('#setup-step-agreement [data-agreement-doc="' + id + '"]').click();
        await w.time.flush();
        welcome.sheets[welcome.sheets.length - 1].dismiss();
        await w.time.advance(60);
    }
    await welcome.click(welcome.$('#setup-step-agreement [data-agreement-agree]'));
    assert.equal(w.session.ratspeak_setup_path, 'create');
    // iOS asks, Allow, the tunnel starts its host.
    await w.emit({ state: 'absent' });
    await w.emit({ state: 'connecting' });
    await w.emit({ state: 'ready', identity: { locked: false } });
    assert.ok(w.reloads.length >= 1, 'the page starts over on the host');
    assert.equal(w.page, null);

    // The first call after the reload meets a link between connections (a window iOS has just made
    // inactive lets its connection go, while host_state still reads ready).
    w.failing.api_setup_status = 1;
    const resumed = await boot(w);
    assert.notEqual(resumed.showing(), 'app', 'an unknown setup status never opens the app');
    assert.equal(resumed.showing(), 'nothing', 'the page stays covered while it asks again');
    assert.equal(w.session.ratspeak_setup_path, 'create', 'the kept path waits for the answer');
    await w.time.advance(5000);
    assert.equal(resumed.showing(), 'setup');
    assert.ok(w.calls.includes('api_setup_complete'), 'the chosen path resumes once the host answers');
    same(resumed.visible(), ['setup-step-backup'], 'the recovery phrase follows');
    assert.equal(w.session.ratspeak_setup_path, undefined, 'taken once');
});

test('iOS: an unknown setup status is asked again on the next ready', async () => {
    const w = world({ ios: true });
    w.session.ratspeak_setup_path = 'create';
    w.failing.api_setup_status = 1;
    w.state = { state: 'connecting' };
    const p = await boot(w);
    assert.equal(p.showing(), 'nothing');
    await w.emit({ state: 'ready', identity: { locked: false } });
    assert.equal(p.showing(), 'setup', 'at once');
    await w.time.advance(3000);
    assert.ok(w.calls.includes('api_setup_complete'));
});

test('an unknown setup status with no host leaves the service gate to it; the host’s return asks again', async () => {
    for (const ios of [true, false]) {
        const w = world({ ios, state: { state: 'absent', blocked: 'stopped' } });
        const p = await boot(w);
        assert.equal(p.showing(), 'app', 'the gate covers every view while the network is off');
        assert.equal(p.doc.body.dataset.hostState, 'absent');
        assert.equal(p.$('#host-empty-title').textContent, 'Ratspeak Core is off');
        await w.emit({ state: 'ready', identity: { locked: false } });
        assert.ok(w.reloads.length === 1 || p.showing() === 'setup', 'the page asks again on the host');
        const again = w.page || await boot(w);
        await w.time.advance(600);
        assert.equal(again.showing(), 'setup');
        same(again.visible(), ['setup-step-1']);
    }
    // A host that goes while the status is being asked again: the gate.
    const w = world({ ios: true });
    w.failing.api_setup_status = 99;
    const p = await boot(w);
    assert.equal(p.showing(), 'nothing');
    await w.emit({ state: 'absent', blocked: 'stopped' });
    assert.equal(p.showing(), 'app');
    assert.equal(p.doc.body.dataset.hostState, 'absent');
});

test('the start screen is never reloaded under: the runtime’s start ends with setup’s own reload', async () => {
    for (const ios of [true, false]) {
        const w = world({ ios });
        w.replies.host_clients = () => [{ kind: 'messenger', attached: true }];
        const p = await boot(w);
        await createFromTheWelcome(w, p);
        // The create call changes the host's identity; the link reads it as ready with that identity.
        await w.emit(w.identityState());
        await throughThePhrase(w, p);
        same(w.reloads, [], 'nothing reloads during the steps');
        await runtimeStarts(w);
        same(w.reloads, [], 'starting, then ready on the stopped runtime, never reloads the start screen');
        assert.equal(p.$('#setup-start-network').className.includes('is-failed'), false);
        await w.time.advance(10000);
        same(w.reloads, ['setup'], (ios ? 'iOS' : 'desktop') + ': one reload, setup’s, once every row is done');
    }
});

// ---- Android: Ratspeak Core runs no host before its own agreement ----

async function agreeOnTheStep(w, p) {
    for (const id of ['data', 'terms', 'privacy', 'guidelines']) {
        p.$('#setup-step-agreement [data-agreement-doc="' + id + '"]').click();
        await w.time.flush();
        p.sheets[p.sheets.length - 1].dismiss();
        await w.time.advance(60);
    }
    assert.ok(!p.$('#setup-step-agreement').textContent.includes('VPN'), 'no iOS line once every document is viewed');
    await p.click(p.$('#setup-step-agreement [data-agreement-agree]'));
}

test('Android: before its agreement the window draws the first run without a host, and Agree starts it', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' } });
    const p = await boot(w);
    same(p.visible(), ['setup-step-1']);
    assert.ok(p.body().includes('setup-hostless'), 'no service gate over the first run');
    assert.ok(!w.calls.includes('host_start') && !w.calls.includes('api_setup_status'), 'nothing starts or asks the host');
    await p.click(p.$('#setup-generate-btn'));
    same(p.visible(), ['setup-step-agreement']);
    const step = p.$('#setup-step-agreement');
    assert.ok(!step.textContent.includes('VPN'), 'no iOS line on Android');
    assert.ok(!w.calls.includes('host_start'), 'the choice alone starts nothing');
    await agreeOnTheStep(w, p);
    assert.ok(w.accepted, 'the agreement is saved first');
    assert.ok(w.calls.indexOf('accept_agreement') < w.calls.indexOf('host_start'), 'then the service starts');
    assert.equal(w.calls.filter(name => name === 'host_start').length, 1);
    assert.equal(w.session.ratspeak_setup_path, 'create');
    await w.time.advance(30000);
    same(p.visible(), ['setup-step-agreement'], 'no VPN screen while the service starts');
    await w.emit({ state: 'connecting' });
    await w.emit({ state: 'ready', identity: { locked: false } });
    same(w.reloads, ['setup'], 'the page starts over on the host that serves');
});

test('Android: Ratspeak’s waiting profile reads as ready to move in, and moves only after Agree', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' }, ratspeakHolds: true });
    const p = await boot(w);
    same(p.visible(), ['setup-step-ready']);
    assert.ok(!w.calls.includes('host_start'));
    await p.click(p.$('#setup-ready-btn'));
    same(p.visible(), ['setup-step-agreement']);
    assert.ok(!w.calls.includes('host_start'), 'nothing moves before Agree');
    await agreeOnTheStep(w, p);
    assert.equal(w.session.ratspeak_setup_path, 'handover');
    assert.equal(w.calls.filter(name => name === 'host_start').length, 1);
});

test('Android: a start that fails after Agree shows the service gate; the setup hold does not', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' } });
    const p = await boot(w);
    await p.click(p.$('#setup-generate-btn'));
    await agreeOnTheStep(w, p);
    for (const blocked of ['not_set_up', 'stopped']) {
        await w.emit({ state: 'absent', blocked });
        assert.ok(p.body().includes('setup-hostless'), blocked + ' is the start still on its way');
    }
    await w.emit({ state: 'absent', blocked: 'storage' });
    assert.ok(!p.body().includes('setup-hostless'), 'the gate says why it could not start');
    same(w.reloads, []);
});

const PLAY = 'https://play.google.com/store/apps/details?id=org.ratspeak.android';
const OLDER = { staged: false, ratspeak_installed: false, ratspeak_waiting: { action: 'update', url: PLAY } };
const buttons = (p, id) => p.$('#' + id).querySelectorAll('button').map(b => b.textContent);

test('Android: an older Ratspeak leads to its update before any new identity', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' }, handover: OLDER });
    const p = await boot(w);
    same(p.visible(), ['setup-step-older'], 'in place of Create, Restore, and a hardware key');
    assert.equal(p.$('#setup-step-older h1').textContent, 'Welcome to Ratspeak Core');
    assert.equal(p.$('#setup-step-older .solo-lead').textContent,
        'Update Ratspeak to bring your identities and messages into Ratspeak Core.');
    same(buttons(p, 'setup-step-older'), ['Update Ratspeak', 'Start fresh instead']);
    assert.ok(p.$('#setup-older-go .ui-ico'), 'it leaves the app: the external glyph');
    await p.click(p.$('#setup-older-go'));
    same(w.opened, [PLAY], 'the store listing');
    assert.ok(!w.calls.includes('host_start') && !w.calls.includes('ratspeak_start_fresh'));
});

test('Android: Start fresh is behind a confirmation, and once confirmed the service may start beside 1.x', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' }, handover: OLDER });
    const p = await boot(w);
    w.confirmAnswer = false;
    await p.click(p.$('#setup-older-fresh'));
    assert.equal(w.confirms.length, 1);
    assert.equal(w.confirms[0].title, 'Start fresh?');
    assert.equal(w.confirms[0].message,
        'Your identities and messages stay in Ratspeak until you update it. Then Ratspeak Core offers to add them beside your new one.');
    assert.equal(w.confirms[0].confirmText, 'Start fresh');
    same(p.visible(), ['setup-step-older'], 'Cancel keeps the update first');
    assert.ok(!w.calls.includes('ratspeak_start_fresh'));
    w.confirmAnswer = true;
    await p.click(p.$('#setup-older-fresh'));
    same(p.visible(), ['setup-step-1']);
    assert.ok(w.calls.includes('ratspeak_start_fresh'), 'the service is told before any start');
    // Coming back to the window never puts the update screen back over the choice.
    await w.native('rs-window-resumed');
    same(p.visible(), ['setup-step-1']);
    await createFromTheWelcome(w, p);
    same(p.visible(), ['setup-step-agreement']);
    await agreeOnTheStep(w, p);
    assert.ok(w.calls.indexOf('ratspeak_start_fresh') < w.calls.indexOf('host_start'));
});

test('Android: a fresh welcome follows Ratspeak live: its update or Move turns it to ready, and Agree shows the move', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' }, handover: OLDER });
    const p = await boot(w);
    same(p.visible(), ['setup-step-older']);
    // Ratspeak 2.0 installed over 1.x, holding its profile for Core.
    w.handover = { staged: true, ratspeak_installed: false, ratspeak_waiting: null };
    await w.native('rs-ratspeak-changed');
    same(p.visible(), ['setup-step-ready'], 'the package broadcast switches it');
    assert.equal(p.doc.activeElement, p.$('#setup-step-ready h1'));
    // The plain welcome, then Ratspeak's Move brings this window forward.
    const w2 = world({ android: true, accepted: null, state: { state: 'absent' } });
    const p2 = await boot(w2);
    same(p2.visible(), ['setup-step-1']);
    w2.handover = { staged: true, ratspeak_installed: false };
    await w2.native('rs-window-resumed');
    same(p2.visible(), ['setup-step-ready'], 'no Create or Restore once Ratspeak holds a profile for Core');
    await p2.click(p2.$('#setup-ready-btn'));
    await agreeOnTheStep(w2, p2);
    same(p2.visible(), ['setup-step-moving'], 'a steady move while the service takes it');
    assert.equal(p2.$('#setup-step-moving h1').textContent, 'Moving your identities in');
    assert.equal(w2.calls.filter(name => name === 'host_start').length, 1);
    // Nothing on the move offers Create, and a return to the window keeps it.
    w2.handover = { staged: false, ratspeak_installed: false };
    await w2.native('rs-window-resumed');
    same(p2.visible(), ['setup-step-moving']);
    await w2.time.advance(30000);
    same(p2.visible(), ['setup-step-moving']);
    assert.ok(!w2.calls.some(name => /^api_setup_|^api_import/.test(name)), 'nothing is created here');
    await w2.emit({ state: 'ready', identity: { locked: false, active: IDENTITY } });
    same(w2.reloads, ['setup'], 'the page starts over on the moved profile, then the arrival');
    assert.equal(w2.session.ratspeak_setup_path, 'handover');
});

test('Android: no refresh while a later step or a dialog is on screen', async () => {
    const w = world({ android: true, accepted: null, state: { state: 'absent' } });
    const p = await boot(w);
    await p.click(p.$('#setup-generate-btn'));
    same(p.visible(), ['setup-step-agreement']);
    const asked = w.calls.filter(name => name === 'ratspeak_handover').length;
    w.handover = { staged: true };
    await w.native('rs-ratspeak-changed');
    same(p.visible(), ['setup-step-agreement']);
    assert.equal(w.calls.filter(name => name === 'ratspeak_handover').length, asked, 'not even asked');
});

test('desktop never shows the update screen', async () => {
    const w = world({ accepted: null, state: { state: 'absent' }, handover: OLDER });
    const p = await boot(w);
    same(p.visible(), ['setup-step-1']);
});

test('desktop: before its agreement no host starts; 1.x data reads as ready to move in, and Agree adopts it', async () => {
    const w = world({ accepted: null, state: { state: 'absent' }, ratspeakHolds: true });
    const p = await boot(w);
    same(p.visible(), ['setup-step-ready'], 'the profile in place has identities');
    assert.ok(p.body().includes('setup-hostless'));
    assert.ok(!w.calls.includes('host_start') && !w.calls.includes('api_setup_status'));
    await p.click(p.$('#setup-ready-btn'));
    same(p.visible(), ['setup-step-agreement']);
    assert.ok(!w.calls.includes('host_start'), 'nothing is adopted before Agree');
    await agreeOnTheStep(w, p);
    assert.ok(w.calls.indexOf('accept_agreement') < w.calls.indexOf('host_start'));
    assert.equal(w.calls.filter(name => name === 'host_start').length, 1);
    // Ratspeak 1.1 still open, then the one-time update: the service gate shows each.
    await w.emit({ state: 'absent', blocked: 'profile_in_use' });
    assert.ok(!p.body().includes('setup-hostless'), 'the gate says 1.1 is still open');
    await w.emit({ state: 'starting', blocked: 'adopting' });
    await w.time.advance(30000);
    same(w.reloads, []);
    await w.emit({ state: 'ready', identity: { locked: false, active: IDENTITY } });
    same(w.reloads, ['setup'], 'the page starts over on the adopted profile');
});

test('desktop: the agreement still asks the host it serves', async () => {
    const w = world({ accepted: null });
    const p = await boot(w);
    assert.ok(w.calls.includes('api_setup_status'));
    assert.ok(!p.body().includes('setup-hostless'));
});

test('a host lost during setup shows the gate; its return continues the step on screen', async () => {
    const w = world();
    const p = await boot(w);
    await createFromTheWelcome(w, p);
    same(p.visible(), ['setup-step-backup']);
    await w.emit({ state: 'connecting' });
    await w.emit({ state: 'absent', blocked: 'stopped' });
    assert.equal(p.doc.body.dataset.hostState, 'absent', 'the gate covers setup while no host serves');
    await w.emit({ state: 'starting' });
    await w.emit(w.identityState());
    same(w.reloads, [], 'the recovery phrase is not thrown away');
    assert.equal(p.doc.body.dataset.hostState, 'ready');
    same(p.visible(), ['setup-step-backup']);
    // A resync while setup is on screen leaves it there too.
    p.listeners('host_resync').forEach(fn => fn());
    same(w.reloads, []);
});

test('a host that appears under a page drawn without one starts it over, once', async () => {
    const w = world({ ios: true, accepted: null, state: { state: 'absent', blocked: 'not_added' } });
    const p = await boot(w);
    same(p.visible(), ['setup-step-1']);
    await w.emit({ state: 'ready', identity: { locked: false } });
    same(w.reloads, ['setup'], 'setup restarts the page it drew without a host');
});

test('a restart the page asked for (a hand-over taken whole) still reloads during setup', async () => {
    const w = world();
    const p = await boot(w);
    assert.equal(p.showing(), 'setup');
    assert.equal(typeof p.context.hostReloadOnReturn, 'function');
    p.context.hostReloadOnReturn();
    await w.emit({ state: 'connecting' });
    await w.emit({ state: 'ready', identity: { locked: false } });
    same(w.reloads, ['host']);
    const handover = read('static/js/import_identities.js');
    const restart = /function restartToTakeHandover\(\) \{[^]*?\n\}\n/.exec(handover)[0];
    assert.ok(restart.indexOf('hostReloadOnReturn()') !== -1 && restart.indexOf('hostReloadOnReturn()') < restart.indexOf("'host_restart'"),
        'the hand-over marks its restart before asking for it');
});

test('a set-up app still re-reads its views after the host was away', async () => {
    const w = world();
    w.identity = IDENTITY;
    w.state = w.identityState();
    const p = await boot(w);
    assert.equal(p.showing(), 'app');
    await w.emit({ state: 'starting' });
    await w.emit(w.identityState());
    same(w.reloads, ['host']);
});


// ---- Alerts on iOS: the step at the end of the first run ----

function deferred() {
    let resolve;
    const promise = new Promise(yes => { resolve = yes; });
    return { promise, resolve };
}

async function startScreenEnds(w) {
    w.stage = 'ready';
    await w.time.advance(6000);
}

// From the welcome's Create to the start screen's end.
async function createdThroughTheStart(w) {
    const p = await boot(w);
    await createFromTheWelcome(w, p);
    await throughThePhrase(w, p);
    await startScreenEnds(w);
    return p;
}

test('iOS: Create ends on Get message alerts before landing; Turn on asks iOS and continues once answered', async () => {
    const w = world({ ios: true, alerts: 'not_determined' });
    w.answer = deferred();
    const p = await createdThroughTheStart(w);
    same(p.visible(), ['setup-step-alerts'], 'after the phrase, the name and the start, before landing');
    same(w.reloads, []);
    assert.equal(p.$('#setup-step-alerts h1').textContent, 'Get message alerts');
    assert.equal(p.$('#setup-step-alerts .solo-lead').textContent,
        'Ratspeak Core shows Ratspeak’s messages and calls while Ratspeak is closed.');
    assert.equal(p.doc.activeElement, p.$('#setup-step-alerts h1'), 'its title is focused on a phone');
    same(p.$('#setup-step-alerts .solo-actions').querySelectorAll('button').map(b => b.textContent), ['Turn on notifications', 'Not now']);
    assert.equal(w.asked.length, 0, 'iOS asks only from the button');
    await p.click(p.$('#setup-alerts-on-btn'));
    same(w.asked, [{ wait: true }]);
    same(p.visible(), ['setup-step-alerts'], 'held while iOS asks');
    same(w.reloads, [], 'nothing lands under the prompt');
    assert.equal(p.$('#setup-alerts-on-btn').disabled, true);
    await p.click(p.$('#setup-alerts-on-btn'));
    assert.equal(w.asked.length, 1, 'one ask');
    w.answer.resolve({ asked: true, state: 'denied' });
    await w.time.advance(600);
    same(w.reloads, ['setup'], 'whatever the answer, it lands where it would have');
});

test('iOS: Not now continues to the same place without asking', async () => {
    const w = world({ ios: true, alerts: 'not_determined' });
    const p = await createdThroughTheStart(w);
    same(p.visible(), ['setup-step-alerts']);
    await p.click(p.$('#setup-alerts-later'));
    same(w.asked, []);
    same(w.reloads, ['setup']);
});

test('iOS: the step comes before Ratspeak Core is on, which follows either answer', async () => {
    for (const button of ['#setup-alerts-on-btn', '#setup-alerts-later']) {
        const w = world({ ios: true, alerts: 'not_determined', ratspeakInstalled: true });
        const p = await createdThroughTheStart(w);
        same(p.visible(), ['setup-step-alerts']);
        await p.click(p.$(button));
        await w.time.advance(600);
        same(p.visible(), ['setup-step-on'], button);
        assert.equal(p.$('#setup-step-on h1').textContent, 'Ratspeak Core is on');
        same(w.reloads, []);
    }
});

test('iOS: a restore, a hardware key and a hand-over’s arrival end on the step too', async () => {
    // Restore: the import dialog's identity, then the start screen.
    let w = world({ ios: true, alerts: 'not_determined' });
    let p = await boot(w);
    w.identity = IDENTITY;
    p.context.completeSetupAfterIdentityImport();
    await w.time.advance(600);
    same(p.visible(), ['setup-step-connecting']);
    await startScreenEnds(w);
    same(p.visible(), ['setup-step-alerts'], 'restore');
    await p.click(p.$('#setup-alerts-later'));
    same(w.reloads, ['setup']);
    // A hardware key.
    w = world({ ios: true, alerts: 'not_determined' });
    p = await boot(w);
    p.context.completeSetupAfterHardwareIdentity({ hash: IDENTITY }, '123456');
    await startScreenEnds(w);
    same(p.visible(), ['setup-step-alerts'], 'hardware key');
    // A hand-over taken whole: its identities load, the step, then they are here.
    w = world({ ios: true, alerts: 'not_determined' });
    w.identity = IDENTITY;
    w.stage = 'ready';
    w.state = w.identityState();
    w.session.ratspeak_handover_arrival = '1';
    p = await boot(w);
    await startScreenEnds(w);
    same(p.visible(), ['setup-step-alerts'], 'hand-over');
    await p.click(p.$('#setup-alerts-on-btn'));
    same(p.visible(), ['setup-step-arrived'], 'then the arrival');
    assert.equal(p.$('#setup-step-arrived h1').textContent, 'Sam is here');
});

test('iOS: no step once iOS has an answer, or when it cannot tell', async () => {
    for (const alerts of ['granted', 'denied', 'unknown']) {
        const w = world({ ios: true, alerts });
        const p = await createdThroughTheStart(w);
        same(w.reloads, ['setup'], alerts + ': straight to landing');
        assert.equal(p.$('#setup-step-alerts').style.display, 'none');
        same(w.asked, []);
    }
    const w = world({ ios: true, alerts: 'not_determined' });
    w.missing = ['alert_permission_state'];
    await createdThroughTheStart(w);
    same(w.reloads, ['setup'], 'a shell without the read lands as before');
});

test('desktop and Android: never the step, and no read of iOS’s answer', async () => {
    const w = world({ ios: false, alerts: 'not_determined' });
    w.replies.host_clients = () => [{ kind: 'messenger', attached: true }];
    await createdThroughTheStart(w);
    same(w.reloads, ['setup']);
    assert.equal(w.calls.includes('alert_permission_state'), false);
    same(w.asked, []);
});

test('the backstop stays: Ratspeak registering alerts asks iOS (which prompts only while undecided)', async () => {
    const w = world({ ios: true });
    w.identity = IDENTITY;
    w.state = w.identityState();
    w.replies.api_client_alerts = () => ({ apps: [{ kind: 'messenger' }] });
    const p = await boot(w);
    assert.equal(p.showing(), 'app');
    same(w.asked, [{}], 'asked at load once Ratspeak has registered');
    p.listeners('client_alerts_changed').forEach(fn => fn({ apps: [{ kind: 'messenger' }] }));
    same(w.asked, [{}, {}]);
});

(async () => {
    let failed = 0;
    for (const { name, fn } of tests) {
        try {
            await fn();
        } catch (error) {
            failed++;
            console.error('FAIL ' + name + '\n  ' + (process.env.VERBOSE ? error.stack : String(error && error.message).split('\n')[0]));
        }
    }
    if (failed) {
        console.error(failed + ' of ' + tests.length + ' first-run tests failed');
        process.exit(1);
    }
    console.log('First-run tests passed (' + tests.length + ')');
})();
