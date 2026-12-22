#!/usr/bin/env node
// Ratspeak beside Ratspeak Core on iOS (Ratspeak moving its profile here),
// over the real index.html, setup.js, import_identities.js and the shared kit on fixtures/mini_dom.js.
// Setup: the welcome that says Ratspeak's identities are ready (n2-ready) and leads to the agreement and the
// VPN prompt; the start screen after the host took them whole, then "Sam and Jo are here" (n2-arrived);
// "Ratspeak Core is on" after a first start when Ratspeak is installed and never attached (n2-new); the
// alert permission asked once Ratspeak registers. The confirmation that adds every staged identity beside
// this app's own: rows, the switch, Add only; progress, done and failure in the same sheet; a host serving
// with no identity restarted, once, to take the stage whole.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { createDocument, makeEvent } = require('./fixtures/mini_dom');

const dashboard = path.join(__dirname, '..', '..', 'dashboard');
const read = file => fs.readFileSync(path.join(dashboard, file), 'utf8');
const sources = [
    ['static/js/ui_kit.js', read('static/js/ui_kit.js')],
    ['static/js/setup.js', read('static/js/setup.js')],
    ['static/js/import_identities.js', read('static/js/import_identities.js')],
    ['static/js/legal_documents.js', read('static/js/legal_documents.js')]
];
const indexBody = /<body[^>]*>([^]*)<\/body>/.exec(read('index.html'))[1].replace(/<script[^]*?<\/script>/g, '');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });
const same = (actual, expected, message) => assert.equal(JSON.stringify(actual), JSON.stringify(expected), message);
const NBSP = ' ';

function clock() {
    const c = { now: 0, timers: [], seq: 0 };
    c.setTimeout = (fn, ms) => { const id = ++c.seq; c.timers.push({ id, fn, at: c.now + (ms || 0) }); return id; };
    c.clearTimeout = id => { c.timers = c.timers.filter(t => t.id !== id); };
    c.flush = async () => { for (let i = 0; i < 40; i++) await Promise.resolve(); };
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

const CURRENT = { data: '2026-11-22', terms: '2026-11-22', privacy: '2026-11-29', guidelines: '2026-11-22' };
const SAM = 'b7e4c2a913f0d6e85a2c9b710e4d8f36';
const JO = 'f19a07c3d84e2b6a7c51e09d3a6b4f28';
const CLUB = '3c8e51d70a9f24b6e1d73c08a5f9b2e4';
const RIVER = '6a2f9d14e07c83b5d29a4e61f0c7b385';

function offered(hash, name, extra) {
    return Object.assign({
        identity_hash: hash, lxmf_address: hash, display_name: name, messages: 0, contacts: 0,
        in_use: false, here: false, adds_messages: 0, adds_contacts: 0, protected: false, hardware: false, imported: false
    }, extra || {});
}

const TWO = [
    offered(JO, 'Jo', { messages: 214, contacts: 9 }),
    offered(SAM, 'Sam', { messages: 1284, contacts: 36, in_use: true })
];

// The page as it loads: the kit, setup and the import sheet, with a host that answers `replies`.
async function page(opts = {}) {
    const time = clock();
    const doc = createDocument(indexBody);
    doc.hidden = false;
    const calls = [];
    const listeners = {};
    const session = Object.assign({}, opts.session || {});
    const toasts = [];
    const sheets = [];
    const seen = { reloads: 0, routes: [], phrase: 0, opened: [], confirms: [], confirm: opts.confirm !== false };
    let accepted = opts.accepted === undefined ? { documents: CURRENT, at: 1 } : opts.accepted;
    const replies = Object.assign({
        agreement_state: () => ({ accepted }),
        accept_agreement: args => { accepted = { documents: args.documents, at: 1 }; return { accepted }; },
        api_setup_status: () => ({ needs_setup: opts.needsSetup === true }),
        host_state: () => opts.hostState || { state: 'ready', identity: { locked: false, active: opts.needsSetup ? '' : RIVER } },
        host_start: () => ({ ok: true }),
        host_restart: () => ({ ok: true }),
        api_notification_settings: () => ({ enabled: false }),
        api_handover: () => opts.offer || { staged: false, takes_whole: false, identities: [] },
        ratspeak_handover: () => opts.handover || { staged: false, received: null, ratspeak_installed: false },
        api_client_alerts: () => opts.clientAlerts || { apps: [] },
        request_alert_permission: () => ({ asked: true }),
        open_ratspeak: () => ({ ok: true }),
        host_clients: () => opts.clients || [],
        api_list_identities: () => opts.identities || [],
        api_startup_progress: () => ({ stage: 'ready', stamp: { state: 'done' } })
    }, opts.replies || {});
    const RS = {
        invoke(name, args) {
            calls.push({ name, args });
            if (!replies[name]) return Promise.resolve({});
            try { return Promise.resolve(replies[name](args)); } catch (error) { return Promise.reject(error); }
        },
        listen(name, fn) { (listeners[name] = listeners[name] || []).push(fn); return Promise.resolve(() => {}); },
        diag() {},
        copyText: () => Promise.resolve(true),
        openExternalUrl: url => { seen.opened.push(url); return Promise.resolve(true); }
    };
    const context = {
        window: { RS, matchMedia: () => ({ matches: false }), innerWidth: 390, innerHeight: 844, addEventListener() {} },
        document: doc,
        MutationObserver: function() { this.observe = () => {}; },
        setTimeout: time.setTimeout, clearTimeout: time.clearTimeout,
        Intl, Math, console, Promise, JSON, Object, Number, String, Array,
        // The start screen times its rows by the clock.
        Date: class extends Date {
            constructor(...args) { if (args.length) super(...args); else super(time.now); }
            static now() { return time.now; }
        },
        sessionStorage: {
            getItem: key => (Object.hasOwn(session, key) ? session[key] : null),
            setItem: (key, value) => { session[key] = String(value); },
            removeItem: key => { delete session[key]; }
        },
        localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
        isMobile: () => true,
        isTauriMobile: () => opts.ios !== false || opts.android === true,
        isIOS: () => opts.ios !== false,
        isAndroid: () => opts.android === true,
        rsConfirm: options => { seen.confirms.push(options); return Promise.resolve(seen.confirm); },
        escapeHtml: text => String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;'),
        showToast: text => toasts.push(text),
        reloadToAppLanding: () => { seen.reloads++; },
        applyAppRoute: route => { seen.routes.push(route); },
        loadIdentities() {},
        activeIdentityHash: opts.active === undefined ? RIVER : opts.active,
        activeIdentity: () => (opts.activeIdentity ? opts.activeIdentity() : { hash: RIVER, display_name: 'River' }),
        viewActiveRecoveryPhrase: () => { seen.phrase++; },
        supportsHardwareIdentities: () => true,
        // Documents open in a sheet; closing it counts the document as viewed.
        _rsBuildSheet(options, onClose) {
            const overlay = doc.createElement('div');
            const sheet = {
                options, overlay, body: doc.createElement('div'), footer: doc.createElement('div'), title: doc.createElement('h2'),
                present() {}, dismiss() { if (onClose) onClose(true); }
            };
            sheets.push(sheet);
            return sheet;
        }
    };
    context.window.window = context.window;
    context.RS = RS;
    vm.createContext(context);
    doc.readyState = 'loading';
    for (const [filename, source] of sources) {
        vm.runInContext(source, context, { filename });
        await time.flush();
    }
    doc.readyState = 'interactive';
    doc.listeners.filter(l => l.type === 'DOMContentLoaded').forEach(l => l.fn());
    await time.advance(600);
    const $ = sel => doc.querySelector(sel);
    const p = {
        time, doc, calls, session, toasts, seen, context, $,
        names: () => calls.map(c => c.name),
        count: name => calls.filter(c => c.name === name).length,
        visible: () => doc.querySelectorAll('#view-setup .setup-step').filter(s => s.style.display !== 'none').map(s => s.id),
        emit(name, payload) { (listeners[name] || []).forEach(fn => fn(payload)); },
        async foreground() {
            doc.hidden = false;
            doc.listeners.filter(l => l.type === 'visibilitychange').forEach(l => l.fn());
            await time.advance(60);
        },
        async click(el) { assert.ok(el, 'nothing to click'); el.click(); await time.advance(600); },
        async viewDocuments() {
            for (const id of ['data', 'terms', 'privacy', 'guidelines']) {
                $('#setup-step-agreement [data-agreement-doc="' + id + '"]').click();
                await time.flush();
                sheets[sheets.length - 1].dismiss();
                await time.advance(60);
            }
        },
        sheet: () => $('.ui-modal.open .ui-dialog'),
        title: () => $('.ui-modal.open .ui-dialog-title').textContent,
        foot: () => $('.ui-modal.open .ui-dialog-foot').querySelectorAll('button').map(b => b.textContent),
        replies
    };
    return p;
}

// ---- Setup: n2-ready ----

test('first run with Ratspeak’s profile staged: the welcome says its identities are ready, Continue leads to the agreement', async () => {
    const p = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' },
        handover: { staged: true, received: null, ratspeak_installed: true } });
    same(p.visible(), ['setup-step-ready'], 'in place of Create, Restore, and a hardware key');
    assert.equal(p.$('#setup-step-ready h1').textContent, 'Welcome to Ratspeak Core');
    assert.equal(p.$('#setup-step-ready .solo-lead').textContent,
        'Ratspeak’s identities are ready to move in. Turn on Ratspeak Core to keep them reachable.');
    assert.equal(p.$('#setup-step-ready').querySelectorAll('button').length, 1, 'no alternatives');
    assert.equal(p.doc.activeElement, p.$('#setup-step-ready h1'), 'its title is focused on a phone too');
    await p.click(p.$('#setup-ready-btn'));
    same(p.visible(), ['setup-step-agreement']);
    assert.equal(p.$('#setup-step-agreement h1').textContent, 'Before you start');
    // Back goes to the welcome it came from.
    await p.click(p.$('#setup-step-agreement [data-agreement-back]'));
    same(p.visible(), ['setup-step-ready']);
    await p.click(p.$('#setup-ready-btn'));
    assert.equal(p.names().includes('host_start'), false, 'no VPN prompt before Agree');
});

test('without a staged profile the welcome keeps its three choices', async () => {
    const p = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' } });
    same(p.visible(), ['setup-step-1']);
    assert.ok(p.names().includes('ratspeak_handover'));
});

// ---- Setup: i-core-first ----

const SUMMARY = { version: '2.0.0', has_profile: true, schema: 100, identities: [
    { name: 'Jo', address: JO, messages: 38, contacts: 4, in_use: false },
    { name: 'Sam', address: SAM, messages: 412, contacts: 23, in_use: true }
] };

test('Ratspeak Core opened first finds Ratspeak’s identities and offers to bring them before a new one', async () => {
    const p = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' },
        handover: { staged: false, received: null, ratspeak_installed: true, ratspeak: SUMMARY },
        replies: { bring_ratspeak_data: () => ({ ok: true }) } });
    same(p.visible(), ['setup-step-bring'], 'in place of Create, Restore, and a hardware key');
    assert.equal(p.$('#setup-step-bring h1').textContent, 'Your Ratspeak data is on this iPhone');
    assert.equal(p.$('#setup-step-bring .solo-lead').textContent,
        'Ratspeak has Sam and Jo, with their messages and contacts. Bring them here instead of starting over.');
    same(p.doc.querySelectorAll('#setup-step-bring .lbl').map(row => row.textContent),
        ['Sam412 messages · 23 contacts', 'Jo38 messages · 4 contacts'], 'in use first, names and counts only');
    assert.equal(p.$('#setup-bring-open').textContent, 'Open Ratspeak to bring them');
    assert.equal(p.doc.activeElement, p.$('#setup-step-bring h1'));
    await p.click(p.$('#setup-bring-open'));
    assert.equal(p.count('bring_ratspeak_data'), 1);
    assert.equal(p.names().includes('api_setup_create'), false, 'no second identity');
    same(p.visible(), ['setup-step-bring'], 'stays while Ratspeak moves them');
    await p.click(p.$('#setup-bring-new'));
    same(p.visible(), ['setup-step-1'], 'a new identity is the second choice');
    await p.click(p.$('#setup-generate-btn'));
    await p.click(p.$('#setup-step-agreement [data-agreement-back]'));
    same(p.visible(), ['setup-step-1'], 'Back from the agreement returns to the choice made');
});

test('one Ratspeak identity is brought as one; none, none installed, or a staged profile shows no offer', async () => {
    const one = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' },
        handover: { staged: false, received: null, ratspeak_installed: true,
            ratspeak: { has_profile: true, identities: [{ name: 'Sam', address: SAM, messages: 1, contacts: 1, in_use: true }] } } });
    assert.equal(one.$('#setup-step-bring .solo-lead').textContent,
        'Ratspeak has Sam, with its messages and contacts. Bring it here instead of starting over.');
    assert.equal(one.$('#setup-bring-open').textContent, 'Open Ratspeak to bring it');
    assert.equal(one.$('#setup-step-bring .lbl').textContent, 'Sam1 message · 1 contact');
    for (const handover of [
        { staged: false, received: null, ratspeak_installed: true, ratspeak: null },
        { staged: false, received: null, ratspeak_installed: true, ratspeak: { has_profile: true, identities: [] } },
        { staged: true, received: null, ratspeak_installed: true, ratspeak: SUMMARY }
    ]) {
        const p = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' }, handover });
        assert.ok(!p.visible().includes('setup-step-bring'), JSON.stringify(handover));
    }
    // A host already serving with no identity offers it too, unless Ratspeak already staged it.
    const hosted = await page({ needsSetup: true, handover: { staged: false, received: null, ratspeak_installed: true, ratspeak: SUMMARY } });
    same(hosted.visible(), ['setup-step-bring']);
    const staged = await page({ needsSetup: true, handover: { staged: true, received: null, ratspeak_installed: true, ratspeak: SUMMARY } });
    assert.ok(!staged.visible().includes('setup-step-bring'), 'staged: the host takes it');
});

test('Agree on the waiting welcome turns the network on and keeps the hand-over across the reload', async () => {
    const p = await page({ accepted: null, hostState: { state: 'absent', blocked: 'not_added' },
        handover: { staged: true, received: null, ratspeak_installed: true } });
    await p.click(p.$('#setup-ready-btn'));
    await p.viewDocuments();
    assert.equal(p.$('#setup-step-agreement .ui-agreement-hint').textContent, 'Next, iOS asks to add Ratspeak Core’s VPN.');
    assert.equal(p.names().includes('host_start'), false);
    await p.click(p.$('#setup-step-agreement [data-agreement-agree]'));
    assert.ok(p.names().indexOf('accept_agreement') < p.names().indexOf('host_start'), 'recorded, then the VPN prompt');
    assert.equal(p.session.ratspeak_setup_path, 'handover', 'the reload after Allow starts on the hand-over');
    p.emit('host_state', { state: 'ready', identity: { locked: false, active: SAM } });
    await p.time.advance(600);
    assert.ok(p.seen.reloads >= 1, 'the page starts over on the host');
    assert.equal(p.names().includes('api_setup_complete'), false, 'nothing created: the host takes Ratspeak’s');
});

test('the page that reloads after that restart starts on the arrival, and only once the identities are here', async () => {
    const waiting = await page({ needsSetup: true, session: { ratspeak_handover_arrival: '1' } });
    assert.equal(waiting.session.ratspeak_handover_arrival, '1', 'kept while the host has no identity yet');
    const p = await page({ session: { ratspeak_handover_arrival: '1' }, identities: ARRIVED });
    await p.time.advance(5000);
    same(p.visible(), ['setup-step-arrived']);
    assert.equal(p.session.ratspeak_handover_arrival, undefined);
});

// ---- Setup: an older Ratspeak, or one that has not run since it arrived ----

const ABSENT = { state: 'absent', blocked: 'not_added' };
const IOS_OLDER = { staged: false, received: null, ratspeak_installed: true, ratspeak: null,
    ratspeak_waiting: { action: 'update', url: 'https://ratspeak.org/download.html' } };

test('iOS: Ratspeak 1.x installed leads to its update; Ratspeak 2.0 that never ran leads to opening it', async () => {
    const p = await page({ accepted: null, hostState: ABSENT, handover: IOS_OLDER });
    same(p.visible(), ['setup-step-older']);
    assert.equal(p.$('#setup-step-older .solo-lead').textContent,
        'Update Ratspeak to bring your identities and messages into Ratspeak Core.');
    await p.click(p.$('#setup-older-go'));
    same(p.seen.opened, ['https://ratspeak.org/download.html']);
    // Updated: 2.0 is installed but has written nothing yet. A return to this window says so.
    p.replies.ratspeak_handover = () => ({ staged: false, received: null, ratspeak_installed: true, ratspeak: null,
        ratspeak_waiting: { action: 'open' } });
    await p.foreground();
    same(p.visible(), ['setup-step-older']);
    assert.equal(p.$('#setup-step-older .solo-lead').textContent,
        'Open Ratspeak to bring your identities and messages into Ratspeak Core.');
    same(p.$('#setup-step-older').querySelectorAll('button').map(b => b.textContent), ['Open Ratspeak', 'Start fresh instead']);
    p.replies.bring_ratspeak_data = () => ({ ok: true });
    await p.click(p.$('#setup-older-go'));
    assert.equal(p.count('bring_ratspeak_data'), 1, 'its Move link, which starts the Move');
    // Ratspeak ran and said what it holds: the bring screen; then it moved them here: ready.
    p.replies.ratspeak_handover = () => ({ staged: false, received: null, ratspeak_installed: true, ratspeak: SUMMARY });
    await p.foreground();
    same(p.visible(), ['setup-step-bring']);
    p.replies.ratspeak_handover = () => ({ staged: true, received: null, ratspeak_installed: true });
    await p.foreground();
    same(p.visible(), ['setup-step-ready']);
    assert.equal(p.names().includes('api_setup_create'), false);
});

test('iOS: starting fresh over Ratspeak, or over its identities, is not offered again on return', async () => {
    const p = await page({ accepted: null, hostState: ABSENT, handover: IOS_OLDER });
    await p.click(p.$('#setup-older-fresh'));
    assert.equal(p.seen.confirms[0].message,
        'Your identities and messages stay in Ratspeak until you update it. Then Ratspeak Core offers to add them beside your new one.');
    same(p.visible(), ['setup-step-1']);
    await p.foreground();
    same(p.visible(), ['setup-step-1']);
    // Once updated it may still bring them: the choice was over the update screen only.
    p.replies.ratspeak_handover = () => ({ staged: false, received: null, ratspeak_installed: true, ratspeak: SUMMARY });
    await p.foreground();
    same(p.visible(), ['setup-step-bring']);
    await p.click(p.$('#setup-bring-new'));
    await p.foreground();
    same(p.visible(), ['setup-step-1'], 'a new identity chosen over them stays chosen');
});

test('Android: a host serving with no identity while Ratspeak holds its profile: ready, and Continue restarts to take it', async () => {
    const p = await page({ ios: false, android: true, needsSetup: true,
        handover: { staged: true, received: null, ratspeak_installed: false } });
    same(p.visible(), ['setup-step-ready']);
    await p.click(p.$('#setup-ready-btn'));
    same(p.visible(), ['setup-step-moving']);
    assert.equal(p.count('host_restart'), 1, 'the start takes it whole');
    assert.equal(p.session.ratspeak_handover_arrival, '1', 'the reload says they arrived');
    assert.equal(p.names().includes('api_setup_create'), false);
});

test('a host that served with no identity after all shows the usual welcome', async () => {
    const p = await page({ needsSetup: true, session: { ratspeak_setup_path: 'handover' } });
    same(p.visible(), ['setup-step-1']);
    assert.equal(p.names().includes('api_setup_complete'), false);
});

// ---- Setup: the start after a whole move, then n2-arrived ----

const ARRIVED = [
    { hash: JO, display_name: 'Jo', is_active: false, has_mnemonic: true },
    { hash: SAM, display_name: 'Sam', is_active: true, has_mnemonic: true }
];

test('after the host took the profile whole: the start screen loads it, then "Sam and Jo are here"', async () => {
    const p = await page({ session: { ratspeak_setup_path: 'handover' }, identities: ARRIVED });
    assert.equal(p.$('#setup-start-identity .progress-step-label').textContent, 'Loading your identity');
    assert.ok(p.names().includes('api_startup_progress'));
    await p.time.advance(5000);
    same(p.visible(), ['setup-step-arrived']);
    assert.equal(p.$('#setup-step-arrived h1').textContent, 'Sam and Jo are here', 'the identity in use first');
    assert.equal(p.$('#setup-step-arrived .solo-lead').textContent,
        'Ratspeak now sends and receives through Ratspeak Core. Save Sam’s recovery phrase so you never lose it.');
    same(p.$('#setup-step-arrived .solo-actions').querySelectorAll('button').map(b => b.textContent),
        ['Save recovery phrase', 'Open Ratspeak', 'Not now']);
    assert.ok(p.$('#setup-arrived-open .ui-ico'), 'Open Ratspeak leaves the app: the external glyph');
    assert.equal(p.doc.activeElement, p.$('#setup-step-arrived h1'));
    assert.equal(p.session.ratspeak_setup_path, undefined, 'once');
    // Save goes to Identities and the phrase, behind its PIN, after the page starts over on the app.
    await p.click(p.$('#setup-arrived-save'));
    same(JSON.parse(p.session.ratspeak_agreement_route), { view: 'identity', action: 'backup' });
    assert.equal(p.seen.reloads, 1);
});

test('one identity is here; one with no phrase on this device is backed up as a file', async () => {
    const one = await page({ session: { ratspeak_setup_path: 'handover' },
        identities: [{ hash: SAM, display_name: 'Sam', is_active: true, has_mnemonic: false }] });
    await one.time.advance(5000);
    assert.equal(one.$('#setup-step-arrived h1').textContent, 'Sam is here');
    assert.equal(one.$('#setup-step-arrived .solo-lead').textContent,
        'Ratspeak now sends and receives through Ratspeak Core. Export a backup of Sam so you never lose it.');
    assert.equal(one.$('#setup-arrived-save').textContent, 'Export a backup');
    await one.click(one.$('#setup-arrived-save'));
    same(JSON.parse(one.session.ratspeak_agreement_route), { view: 'identity', action: 'export' });

    const saved = await page({ session: { ratspeak_setup_path: 'handover' },
        identities: [{ hash: SAM, display_name: 'Sam', is_active: true, has_mnemonic: true, backup: 'saved' }] });
    await saved.time.advance(5000);
    assert.equal(saved.$('#setup-step-arrived .solo-lead').textContent, 'Ratspeak now sends and receives through Ratspeak Core.');
    same(saved.$('#setup-step-arrived .solo-actions').querySelectorAll('button').map(b => b.textContent), ['Open Ratspeak', 'Not now']);

    const many = await page({ session: { ratspeak_setup_path: 'handover' }, identities: [
        { hash: SAM, display_name: 'Sam', is_active: true, has_mnemonic: true },
        { hash: JO, display_name: 'Jo' }, { hash: CLUB, display_name: 'Club radio' }, { hash: RIVER, display_name: 'Kai' }] });
    await many.time.advance(5000);
    assert.equal(many.$('#setup-step-arrived h1').textContent, 'Sam, Jo, and 2 more are here');
});

test('Open Ratspeak and Not now leave the arrival for the app', async () => {
    const p = await page({ session: { ratspeak_setup_path: 'handover' }, identities: ARRIVED });
    await p.time.advance(5000);
    await p.click(p.$('#setup-arrived-open'));
    assert.equal(p.count('open_ratspeak'), 1);
    assert.equal(p.seen.reloads, 1);
    const later = await page({ session: { ratspeak_setup_path: 'handover' }, identities: ARRIVED });
    await later.time.advance(5000);
    await later.click(later.$('#setup-arrived-later'));
    assert.equal(later.count('open_ratspeak'), 0);
    assert.equal(later.seen.reloads, 1);
});

// ---- Setup: n2-new ----

async function firstStart(opts) {
    const p = await page(Object.assign({ needsSetup: true }, opts));
    p.context.completeSetupAfterIdentityImport();
    await p.time.advance(5000);
    return p;
}

test('after a first start, Ratspeak installed and never attached: "Ratspeak Core is on"', async () => {
    const p = await firstStart({ handover: { staged: false, received: null, ratspeak_installed: true },
        clients: [{ kind: 'network_app', attached: true }] });
    same(p.visible(), ['setup-step-on']);
    assert.equal(p.$('#setup-step-on h1').textContent, 'Ratspeak Core is on');
    assert.equal(p.$('#setup-step-on .solo-lead').textContent,
        'Open Ratspeak to start messaging. Ratspeak Core keeps it connected in the background.');
    same(p.$('#setup-step-on').querySelectorAll('button').map(b => b.textContent), ['Open Ratspeak', 'Not now']);
    assert.ok(p.$('#setup-on-open').classList.contains('ui-btn--primary'));
    assert.equal(p.seen.reloads, 0);
    await p.click(p.$('#setup-on-open'));
    assert.equal(p.count('open_ratspeak'), 1);
    assert.equal(p.seen.reloads, 1);
});

test('no "Ratspeak Core is on" when Ratspeak is missing, has attached before, or on Android', async () => {
    for (const [why, opts] of [
        ['not installed', { handover: { staged: false, received: null, ratspeak_installed: false } }],
        ['seen before', { handover: { ratspeak_installed: true }, clients: [{ kind: 'messenger', attached: false }] }],
        ['desktop, seen before', { ios: false, clients: [{ kind: 'messenger', attached: true }] }],
        ['Android', { ios: false, android: true, handover: { ratspeak_installed: true } }]
    ]) {
        const p = await firstStart(opts);
        assert.equal(p.seen.reloads, 1, why + ': straight to the app');
        same(p.visible().includes('setup-step-on'), false, why);
    }
});

test('desktop, no Ratspeak attached: "Ratspeak Core is on" offers the download', async () => {
    const p = await firstStart({ ios: false, clients: [{ kind: 'network_app', attached: true }] });
    same(p.visible(), ['setup-step-on']);
    assert.equal(p.$('#setup-step-on .solo-lead').textContent,
        'To message, get Ratspeak. If you already have it, open it: it connects by itself.');
    same(p.$('#setup-step-on').querySelectorAll('button').map(b => b.textContent), ['Get Ratspeak', 'Not now']);
    assert.equal(p.seen.reloads, 0);
    await p.click(p.$('#setup-on-get'));
    same(p.seen.opened, ['https://ratspeak.org/download.html#desktop']);
    assert.equal(p.seen.reloads, 1);
});

// ---- Alert permission ----

test('iOS asks to show alerts once Ratspeak registers them, at landing and when they change', async () => {
    const p = await page({ clientAlerts: { apps: [{ app: 'messenger' }] } });
    assert.equal(p.count('api_client_alerts'), 1);
    assert.equal(p.count('request_alert_permission'), 1, 'a registration found at landing');
    p.emit('client_alerts_changed', { apps: [] });
    p.emit('client_alerts_changed', { apps: [{ app: 'messenger' }] });
    await p.time.flush();
    assert.equal(p.count('request_alert_permission'), 2, 'only a change with a registration asks');
    const none = await page();
    assert.equal(none.count('request_alert_permission'), 0, 'nothing registered: nothing asked');
    const desktop = await page({ ios: false, clientAlerts: { apps: [{ app: 'messenger' }] } });
    desktop.emit('client_alerts_changed', { apps: [{ app: 'messenger' }] });
    await desktop.time.flush();
    assert.equal(desktop.count('request_alert_permission'), 0);
});

// ---- The confirmation ----

const offer = identities => ({ staged: true, takes_whole: false, identities });

test('a staged offer opens one confirmation over Identities: every identity, the switch, Add only', async () => {
    const p = await page({ offer: offer(TWO) });
    same(p.seen.routes, [{ view: 'identity' }]);
    assert.ok(p.sheet(), 'the sheet opens at the foreground');
    assert.equal(p.title(), 'Add Sam and Jo from Ratspeak');
    assert.equal(p.doc.activeElement, p.sheet(), 'focus on the sheet, never on its button');
    assert.equal(p.$('.ui-modal.open .ui-dialog-body p').textContent, 'Each keeps its messages, contacts, and delivery settings.');
    const rows = p.doc.querySelectorAll('.ui-modal.open .ui-import [role="listitem"]');
    same(rows.map(row => row.querySelector('.lbl > span').textContent), ['SamIn use in Ratspeak', 'Jo'], 'in use first');
    assert.equal(p.$('.ui-import').getAttribute('aria-label'), 'Identities from Ratspeak');
    assert.equal(rows[0].querySelector('.ui-tag--accent').textContent, 'In use in Ratspeak');
    assert.equal(rows[0].querySelector('small').textContent, 'b7e4c2a9…8f36 · 1,284' + NBSP + 'messages · 36' + NBSP + 'contacts');
    assert.equal(rows[0].getAttribute('aria-label'), 'Sam, in use in Ratspeak, 1,284 messages, 36 contacts, address ending 8f36');
    assert.equal(rows[1].getAttribute('aria-label'), 'Jo, 214 messages, 9 contacts, address ending 4f28');
    assert.ok(rows[0].querySelector('.ui-avatar'));
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-import input').length, 0, 'no check boxes: everything is added');
    const choice = p.$('.ui-modal.open [data-import-switch]');
    assert.ok(choice.hasAttribute('checked'), 'on by default');
    assert.equal(choice.closest('label').textContent, 'Switch to Sam now');
    assert.equal(p.$('#import-switch-help').textContent, 'Sam is the identity Ratspeak was using.');
    same(p.foot(), ['Add'], 'no Not now');
});

test('a duplicate says what it adds; three and four identities name the title; the switch only when it helps', async () => {
    const dup = await page({ offer: offer([
        offered(SAM, 'Sam', { in_use: true, messages: 1, contacts: 1 }),
        offered(JO, 'Jo'),
        offered(CLUB, 'Club radio', { here: true, adds_messages: 212, adds_contacts: 3 })
    ]) });
    assert.equal(dup.title(), 'Add Sam, Jo, and Club radio from Ratspeak');
    const club = dup.$('[data-import-identity="' + CLUB + '"]');
    assert.equal(club.querySelector('small').textContent, 'Already here · adds 212' + NBSP + 'messages and 3' + NBSP + 'contacts');
    assert.equal(club.getAttribute('aria-label'), 'Club radio, already here, adds 212 messages and 3 contacts');
    assert.equal(dup.$('[data-import-identity="' + SAM + '"] small').textContent.endsWith('1' + NBSP + 'message · 1' + NBSP + 'contact'), true, 'singulars');

    const nothing = await page({ offer: offer([offered(CLUB, 'Club radio', { here: true })]) });
    assert.equal(nothing.title(), 'Add Club radio from Ratspeak');
    assert.equal(nothing.$('[data-import-identity="' + CLUB + '"] small').textContent, 'Already here · nothing new');
    assert.equal(nothing.$('[data-import-switch]'), null, 'none was in use in Ratspeak');

    const four = await page({ offer: offer([offered(SAM, 'Sam'), offered(JO, 'Jo'), offered(CLUB, 'Club radio'), offered(RIVER, 'Kai')]) });
    assert.equal(four.title(), 'Add 4 identities from Ratspeak');

    const inUseHere = await page({ active: SAM, offer: offer(TWO) });
    assert.equal(inUseHere.$('[data-import-switch]'), null, 'Sam is in use here already');
});

test('Add takes every identity with the switch; progress, then done, in the same sheet', async () => {
    let finish;
    const p = await page({ offer: offer(TWO), replies: { import_handover: () => new Promise(resolve => { finish = resolve; }) } });
    await p.click(p.$('[data-import-add]'));
    same(p.calls.filter(c => c.name === 'import_handover').map(c => c.args), [{ switchTo: true }]);
    assert.equal(p.title(), 'Adding identities');
    assert.equal(p.doc.activeElement, p.$('.ui-modal.open .ui-dialog-title'), 'focus moves to the title');
    assert.equal(p.$('.ui-modal.open .ui-dialog-body p').textContent, 'This takes a moment. It keeps going if you close this.');
    assert.ok(p.$('.ui-modal.open .ui-dialog-foot').hidden, 'no foot while adding; Close stays');
    assert.ok(p.$('.ui-modal.open [data-ui-close]'));
    p.emit('handover_progress', { identity_hash: SAM, done: 1240, total: 3410 });
    await p.time.flush();
    const steps = () => p.doc.querySelectorAll('.ui-modal.open .progress-step').map(row =>
        [row.querySelector('.progress-step-label').textContent, row.className.replace('progress-step', '').trim(), row.querySelector('.progress-step-meta').textContent]);
    same(steps(), [['Sam', 'is-active', '1,240 of 3,410'], ['Jo', '', '']]);
    const bar = p.$('.ui-modal.open [role="progressbar"]');
    assert.equal(bar.getAttribute('aria-valuenow'), '18');
    assert.equal(bar.getAttribute('aria-label'), 'Import progress');
    p.emit('handover_progress', { identity_hash: SAM, done: 3410, total: 3410, result: 'added' });
    await p.time.flush();
    assert.equal(p.$('.ui-modal.open [data-import-live]').textContent, 'Sam added. 1 of 2.');
    p.emit('handover_progress', { identity_hash: JO, done: 0, total: 10 });
    p.emit('handover_progress', { identity_hash: SAM, done: 0, total: 3410 });
    await p.time.flush();
    assert.equal(p.$('.ui-modal.open [role="progressbar"]').getAttribute('aria-valuenow'), '50', 'the bar never moves back');
    finish({ results: [{ identity_hash: SAM, result: 'added' }, { identity_hash: JO, result: 'merged' }], switched: SAM, received: true });
    await p.time.advance(60);
    assert.equal(p.title(), 'Identities added');
    same(steps(), [['Sam', 'is-done', 'Done'], ['Jo', 'is-done', 'Done']]);
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'Sam and Jo are in Identities. Ratspeak is using Sam now.');
    assert.equal(p.$('.ui-modal.open .ui-notice-body').textContent, 'Back them up. Save a recovery phrase for each one here in Identities.');
    same(p.foot(), ['Done', 'Save Sam’s recovery phrase']);
    // The phrase is the switched identity's, once the switch has landed (phrases show only for the one in use).
    let active = { hash: RIVER };
    p.context.activeIdentity = () => active;
    await p.click(p.$('[data-import-phrase]'));
    assert.equal(p.sheet(), null);
    same(p.seen.routes[p.seen.routes.length - 1], { view: 'identity' });
    assert.equal(p.seen.phrase, 0, 'never River’s');
    active = { hash: SAM };
    await p.time.advance(200);
    assert.equal(p.seen.phrase, 1);
});

test('without the switch Ratspeak keeps its identity, and Done is the only button', async () => {
    const p = await page({ offer: offer(TWO), replies: { import_handover: () => ({
        results: [{ identity_hash: SAM, result: 'added' }, { identity_hash: JO, result: 'added' }], received: true }) } });
    p.$('[data-import-switch]').removeAttribute('checked');
    p.$('[data-import-switch]').checked = false;
    await p.click(p.$('[data-import-add]'));
    same(p.calls.filter(c => c.name === 'import_handover').map(c => c.args), [{ switchTo: false }]);
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'Sam and Jo are in Identities. Ratspeak is still using River.');
    same(p.foot(), ['Done']);
    assert.ok(p.$('.ui-modal.open .ui-dialog-foot button').classList.contains('ui-btn--primary'));
    const one = await page({ offer: offer([offered(JO, 'Jo')]), replies: { import_handover: () => ({ results: [{ identity_hash: JO, result: 'added' }] }) } });
    await one.click(one.$('[data-import-add]'));
    assert.equal(one.title(), 'Jo added');
});

test('on Android the same sheet says this phone', async () => {
    const reply = { results: [{ identity_hash: JO, result: 'no_space', detail: 'ENOSPC' }] };
    const p = await page({ ios: false, offer: offer([offered(JO, 'Jo')]), replies: { import_handover: () => reply } });
    await p.click(p.$('[data-import-add]'));
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'There isn’t enough free space on this phone. Jo is safe and still waiting to be added.');
});

test('a profile a newer Ratspeak saved asks for the latest Ratspeak Core', async () => {
    const p = await page({ offer: offer([offered(JO, 'Jo')]), replies: { import_handover: () => ({ results: [{ identity_hash: JO, result: 'newer' }] }) } });
    await p.click(p.$('[data-import-add]'));
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'A newer Ratspeak saved it. Get the latest Ratspeak Core to add it. Jo is safe and still waiting to be added.');
});

test('a failure leaves the rest waiting: names, the reason, Copy details, Close, and Try again for those only', async () => {
    let reply = { results: [{ identity_hash: SAM, result: 'added' }, { identity_hash: JO, result: 'no_space', detail: 'ENOSPC' }] };
    const p = await page({ offer: offer(TWO), replies: { import_handover: () => reply } });
    await p.click(p.$('[data-import-add]'));
    assert.equal(p.title(), 'Jo wasn’t added');
    const steps = p.doc.querySelectorAll('.ui-modal.open .progress-step').map(row => [row.querySelector('.progress-step-label').textContent, row.querySelector('.progress-step-meta').textContent]);
    same(steps, [['Sam', 'Done'], ['Jo', 'Stopped']]);
    assert.equal(p.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'There isn’t enough free space on this iPhone. Jo is safe and still waiting to be added.');
    assert.equal(p.$('.ui-modal.open [role="alert"]').textContent, 'Jo wasn’t added');
    same(p.foot(), ['Close', 'Try again']);
    await p.click(p.$('[data-import-details]'));
    assert.equal(p.$('[data-import-details]').textContent, 'Copied');
    reply = { results: [{ identity_hash: JO, result: 'added' }], received: true };
    await p.click(p.$('[data-import-retry]'));
    assert.equal(p.count('import_handover'), 2);
    assert.equal(p.title(), 'Jo added', 'the retry is about Jo alone');

    const all = await page({ offer: offer(TWO), replies: { import_handover: () => ({ results: [
        { identity_hash: SAM, result: 'unreadable' }, { identity_hash: JO, result: 'failed' }] }) } });
    await all.click(all.$('[data-import-add]'));
    assert.equal(all.title(), 'Identities weren’t added');
    assert.equal(all.doc.querySelectorAll('.ui-modal.open .ui-dialog-body > p')[0].textContent,
        'Some of Sam and Jo’s data couldn’t be read. Sam and Jo are safe and still waiting to be added.');
    const refused = await page({ offer: offer(TWO), replies: { import_handover: () => { throw new Error('host gone'); } } });
    await refused.click(refused.$('[data-import-add]'));
    assert.equal(refused.title(), 'Identities weren’t added');
});

test('closed while adding, the host carries on and a toast says how it went; the sheet returns at the next foreground', async () => {
    let finish;
    const p = await page({ offer: offer(TWO), replies: { import_handover: () => new Promise(resolve => { finish = resolve; }) } });
    await p.click(p.$('[data-import-add]'));
    await p.click(p.$('.ui-modal.open [data-ui-close]'));
    assert.equal(p.sheet(), null);
    finish({ results: [{ identity_hash: SAM, result: 'added' }, { identity_hash: JO, result: 'added' }], received: true });
    await p.time.advance(60);
    same(p.toasts, ['Sam and Jo added']);

    const closed = await page({ offer: offer(TWO) });
    await closed.click(closed.$('.ui-modal.open [data-ui-close]'));
    assert.equal(closed.sheet(), null);
    assert.equal(closed.count('import_handover'), 0, 'closing adds nothing');
    await closed.foreground();
    await closed.time.advance(300);
    assert.ok(closed.sheet(), 'back at the next foreground');
    await closed.foreground();
    assert.equal(closed.count('api_handover'), 2, 'never a second sheet over the first');
});

test('an offer half taken says Try again and lists what is left; one fully taken finishes quietly', async () => {
    const half = await page({ offer: offer([offered(SAM, 'Sam', { imported: true }), offered(JO, 'Jo')]) });
    assert.equal(half.title(), 'Add Jo from Ratspeak');
    same(half.foot(), ['Try again']);
    const done = await page({ offer: offer([offered(SAM, 'Sam', { imported: true })]) });
    assert.equal(done.sheet(), null);
    same(done.calls.filter(c => c.name === 'import_handover').map(c => c.args), [{ switchTo: false }]);
});

test('a host serving with no identity is restarted once to take the stage whole; nothing while the agreement or setup waits', async () => {
    const whole = { staged: true, takes_whole: true, identities: TWO };
    const p = await page({ needsSetup: true, offer: whole });
    assert.equal(p.count('host_restart'), 1);
    assert.equal(p.session.ratspeak_handover_arrival, '1', 'the page that reloads on the new host says they arrived');
    assert.equal(p.sheet(), null);
    await p.foreground();
    assert.equal(p.count('host_restart'), 1, 'once: a stage the host keeps refusing never loops');

    const setup = await page({ needsSetup: true, offer: offer(TWO) });
    assert.equal(setup.sheet(), null, 'no confirmation before this app has its own identity');
    const holding = await page({ accepted: { documents: { terms: '2026-01-01' }, at: 1 }, offer: offer(TWO) });
    assert.equal(holding.count('api_handover'), 0, 'the agreement comes first');
    const nothing = await page();
    assert.equal(nothing.sheet(), null);
    assert.equal(nothing.count('host_restart'), 0);
});

process.exitCode = 1;
(async () => {
    for (const { name, fn } of tests) {
        try {
            await fn();
        } catch (error) {
            console.error('FAIL ' + name);
            throw error;
        }
    }
    console.log('Ratspeak hand-over tests passed (' + tests.length + ')');
    process.exitCode = 0;
})().catch(error => {
    console.error(error);
    process.exit(1);
});
