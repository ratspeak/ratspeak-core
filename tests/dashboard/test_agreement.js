#!/usr/bin/env node
// The first-run agreement: the shared kit step
// (RS.kit.agreement: viewed marks, Agree waiting until every required document has been opened,
// aria-disabled with its status line, focus and a visible focus to the first row left on an early press,
// saving and its failure), and Ratspeak Core's use of it: "Your data" first of four, between the
// welcome's choice and the chosen path, with Back and Escape to that choice; Before you continue and
// Updated policies over a profile in use; titles focused on phones too; the record in this app's own
// preferences; on iOS the step before the first Start, and Don't Allow's off step.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const { createDocument, makeEvent } = require('./fixtures/mini_dom');

const dashboard = path.join(__dirname, '..', '..', 'dashboard');
const read = file => fs.readFileSync(path.join(dashboard, file), 'utf8');
const kitSource = read('static/js/ui_kit.js');
const legalSource = read('static/js/legal_documents.js');
const setupSource = read('static/js/setup.js');
const indexBody = /<body[^>]*>([^]*)<\/body>/.exec(read('index.html'))[1].replace(/<script[^]*?<\/script>/g, '');

const tests = [];
const test = (name, fn) => tests.push({ name, fn });
const same = (actual, expected, message) => assert.equal(JSON.stringify(actual), JSON.stringify(expected), message);

// Timers run when the test advances the clock; promises settle between them.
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

function kitContext(doc, time) {
    const context = {
        window: { matchMedia: () => ({ matches: false }), innerWidth: 1280, innerHeight: 800, addEventListener() {} },
        document: doc,
        MutationObserver: function() { this.observe = () => {}; },
        setTimeout: time.setTimeout, clearTimeout: time.clearTimeout,
        Intl, Date, Math, console, Promise, JSON
    };
    context.window.window = context.window;
    vm.createContext(context);
    vm.runInContext(kitSource + '\nthis.RS = window.RS;', context, { filename: 'ui_kit.js' });
    return context;
}

const DOCS = [
    { id: 'terms', name: 'Terms of Use', summary: 'What you agree to.', version: '2026-08-15', change: '' },
    { id: 'privacy', name: 'Privacy Policy', summary: 'What leaves your device, and when.', version: '2027-03-01', change: 'It now covers Ratspeak Core.' },
    { id: 'guidelines', name: 'Community Guidelines', summary: 'How to treat people.', version: '2026-08-15', change: '' }
];

// One step on a page, with a controllable open() and agree().
function step(opts = {}) {
    const time = clock();
    const doc = createDocument('<div id="root"></div><button id="elsewhere">x</button>');
    const kit = kitContext(doc, time).RS.kit;
    const seen = { open: [], agree: 0, back: 0 };
    let closeSheet = null;
    const options = Object.assign({
        root: doc.getElementById('root'),
        variant: 'first',
        rows: DOCS,
        lead: 'Ratspeak has no account and no tracking. These explain the rest.',
        viewed: {},
        open(id) {
            seen.open.push(id);
            doc.getElementById('elsewhere').focus();
            return new Promise(resolve => { closeSheet = shown => resolve(shown || [id]); });
        },
        agree() { seen.agree++; return opts.agreeReply ? opts.agreeReply() : Promise.resolve(); },
        onBack() { seen.back++; }
    }, opts.options || {});
    const handle = kit.agreement(options);
    const $ = sel => doc.querySelector(sel);
    const row = id => $('[data-agreement-doc="' + id + '"]');
    return {
        time, doc, kit, seen, handle, options, $, row,
        button: () => $('[data-agreement-agree]'),
        hint: () => $('.ui-agreement-hint'),
        live: () => $('[data-agreement-live]').textContent,
        close: async shown => { closeSheet(shown); await time.advance(60); },
        press: async target => { target.click(); await time.advance(60); }
    };
}

test('the plan: no record asks for every document; a record asks only for newer ones', async () => {
    const { kit } = step();
    const plan = kit.agreement.plan;
    same(plan(DOCS, null), { variant: 'first', required: ['terms', 'privacy', 'guidelines'], updated: [] });
    same(plan(DOCS, { documents: {} }).required, ['terms', 'privacy', 'guidelines'], 'a record with no versions');
    same(plan(DOCS, { documents: { terms: '2026-08-15', privacy: '2027-03-01', guidelines: '2026-08-15' } }),
        { variant: null, required: [], updated: [] }, 'accepted equals bundled: nothing');
    same(plan(DOCS, { documents: { terms: '2026-08-15', privacy: '2026-11-21', guidelines: '2026-08-15' } }),
        { variant: 'update', required: ['privacy'], updated: ['privacy'] }, 'only the changed document');
    same(plan(DOCS, { documents: { terms: '2026-09-01', privacy: '2027-06-01', guidelines: '2026-08-15' } }).variant, null,
        'an app with older documents than the newest accepted never asks');
    same(plan(DOCS, { documents: { terms: '2026-08-15', privacy: '2027-03-01' } }),
        { variant: 'rest', required: ['guidelines'], updated: [] }, 'a document never accepted asks, and did not change');
    same(plan(DOCS, { documents: { privacy: '2026-11-21', terms: '2026-08-15' } }),
        { variant: 'update', required: ['privacy', 'guidelines'], updated: ['privacy'] });
    // What either app holds counts, the newest of each document.
    const held = kit.agreement.held;
    assert.equal(held(DOCS, null, null), null);
    same(held(DOCS, null, { documents: { data: '2026-11-22', terms: '2026-08-15' } }), { documents: { terms: '2026-08-15' } });
    same(held(DOCS, { documents: { terms: '2026-08-15', privacy: '2027-03-01' } }, { documents: { terms: '2026-09-01', privacy: '2026-11-21' } }),
        { documents: { terms: '2026-09-01', privacy: '2027-03-01' } });
    same(kit.agreement.record(DOCS), { terms: '2026-08-15', privacy: '2027-03-01', guidelines: '2026-08-15' });
    assert.equal(kit.longDate('2027-03-01'), 'March 1, 2027');
    assert.equal(kit.longDate('2026-11-21'), 'November 21, 2026');
    assert.equal(kit.longDate('soon'), 'soon');
    assert.equal(kit.agreement.updateLead(DOCS, ['privacy']),
        'The Privacy Policy changed on March 1, 2027. It now covers Ratspeak Core.');
    assert.equal(kit.agreement.updateLead(DOCS, ['terms', 'guidelines']),
        'The Terms of Use and the Community Guidelines changed on August 15, 2026.');
    assert.equal(kit.agreement.updateLead(DOCS, ['terms', 'privacy']), 'The Terms of Use and the Privacy Policy changed.');
    // A document named by its own phrase reads naturally alone and in a list.
    const withData = [{ id: 'data', name: 'Your data', phrase: '“Your data”', version: '2026-11-21', change: '' }].concat(DOCS);
    assert.equal(kit.agreement.updateLead(withData, ['data']), '“Your data” changed on November 21, 2026.');
    assert.equal(kit.agreement.updateLead(withData, ['data', 'terms']), '“Your data” and the Terms of Use changed.');
});

test('it starts waiting: open rings, Agree aria-disabled (never disabled), described by the status line', async () => {
    const s = step();
    assert.equal(s.$('h1').textContent, 'Before you start');
    assert.equal(s.$('h1').getAttribute('tabindex'), '-1');
    assert.equal(s.$('.solo-lead').textContent, 'Ratspeak has no account and no tracking. These explain the rest.');
    const list = s.$('.ui-agreement-docs');
    assert.equal(list.getAttribute('role'), 'list');
    assert.equal(list.getAttribute('aria-label'), 'Before you agree, view each one');
    same(list.querySelectorAll('[role="listitem"] > button').map(b => b.getAttribute('data-agreement-doc')), ['terms', 'privacy', 'guidelines'],
        'rows are buttons inside list items');
    assert.equal(s.row('privacy').getAttribute('aria-label'), 'Privacy Policy, not viewed yet');
    assert.equal(s.doc.getElementById(s.row('privacy').getAttribute('aria-describedby')).textContent, 'What leaves your device, and when.');
    assert.equal(s.row('privacy').querySelector('.ui-agreement-mark').getAttribute('aria-hidden'), 'true');
    assert.equal(s.row('privacy').querySelector('.ui-agreement-mark svg'), null, 'an open ring');
    assert.ok(s.row('privacy').querySelector('.chev'), 'a chevron: every document opens in the app');
    const button = s.button();
    assert.equal(button.textContent, 'Agree and continue');
    assert.equal(button.getAttribute('aria-disabled'), 'true');
    assert.equal(button.disabled, false, 'it stays focusable and pressable');
    const described = button.getAttribute('aria-describedby').split(' ').map(id => s.doc.getElementById(id).textContent);
    same(described, ['View each one to continue. 0 of 3 viewed.',
        'By continuing, you confirm you’re 18 or older and agree to the Terms of Use and Community Guidelines.']);
    assert.equal(s.hint().hidden, false);
    assert.equal(s.$('[data-agreement-back]'), null, 'no Back unless asked for');
});

test('a press while waiting moves focus to the first row left and says why; nothing is agreed', async () => {
    const s = step();
    await s.press(s.row('terms'));
    await s.close();
    await s.press(s.button());
    assert.equal(s.seen.agree, 0);
    assert.equal(s.doc.activeElement, s.row('privacy'), 'the first unviewed row, not the first row');
    assert.ok(s.row('privacy').classList.contains('is-focus'), 'a pointer or touch press sees where to go, not only a focus move');
    assert.equal(s.row('terms').classList.contains('is-focus'), false);
    assert.equal(s.live(), 'View each one to continue. 1 of 3 viewed.');
    await s.press(s.button());
    assert.equal(s.live(), 'View each one to continue. 1 of 3 viewed.', 'said again on another press');
    assert.ok(s.row('privacy').classList.contains('is-focus'));
    s.doc.getElementById('elsewhere').focus();
    assert.equal(s.row('privacy').classList.contains('is-focus'), false, 'until focus leaves the row');
    await s.press(s.button());
    await s.press(s.row('privacy'));
    assert.equal(s.row('privacy').classList.contains('is-focus'), false, 'opening the row ends it');
});

test('the waiting button keeps its colour on hover and press; a focused or hovered row’s summary stays AA', async () => {
    const css = read('static/css/07-ui-components.css');
    const rule = (selector) => {
        const at = css.indexOf(selector + ' {');
        assert.ok(at !== -1, 'missing: ' + selector);
        return css.slice(at, css.indexOf('}', at) + 1);
    };
    const waiting = rule('.ui-agreement .ui-btn[aria-disabled="true"]:is(:hover, .is-hover, :active, .is-press)');
    assert.match(waiting, /\{ background: var\(--b-bg\); \}/, 'the kit’s hover and press colours are for buttons that work');
    const summary = rule('.ui-agreement-docs .ui-menu-item:is(:hover, .is-hover, :focus-visible, .is-focus) .lbl small');
    assert.match(summary, /color: var\(--text-secondary\)/, 'muted falls under 4.5:1 on the hover fill in some light themes');
    assert.ok(css.indexOf(summary) > css.indexOf('.ui-agreement-docs .ui-menu-item .lbl small { font-weight: 400; }'));
});

test('Back waits out a save in flight', async () => {
    let release;
    const s = step({ options: { back: true }, agreeReply: () => new Promise(resolve => { release = resolve; }) });
    for (const id of ['terms', 'privacy', 'guidelines']) { await s.press(s.row(id)); await s.close(); }
    await s.press(s.button());
    await s.press(s.$('[data-agreement-back]'));
    assert.equal(s.seen.back, 0, 'the save carries on to its own next step');
    release();
    await s.time.flush();
    await s.press(s.$('[data-agreement-back]'));
    assert.equal(s.seen.back, 1);
});

test('opening a row marks it as its sheet closes, returns focus, and counts it', async () => {
    const s = step();
    await s.press(s.row('terms'));
    same(s.seen.open, ['terms']);
    assert.equal(s.row('terms').classList.contains('is-viewed'), false, 'the mark waits for the sheet to close');
    await s.close();
    assert.equal(s.row('terms').classList.contains('is-viewed'), true);
    assert.ok(s.row('terms').querySelector('.ui-agreement-mark svg'), 'a filled check');
    assert.equal(s.row('terms').getAttribute('aria-label'), 'Terms of Use, viewed');
    assert.equal(s.hint().textContent, 'View each one to continue. 1 of 3 viewed.');
    assert.equal(s.live(), 'Terms of Use viewed. 1 of 3.');
    assert.equal(s.button().getAttribute('aria-disabled'), 'true');
    // Focus had gone into the sheet; it comes back to the row only when nothing in the step holds it.
    s.doc.body.focus();
    await s.press(s.row('privacy'));
    s.doc.body.focus();
    await s.close();
    assert.equal(s.doc.activeElement, s.row('privacy'), 'focus returns to the row the person came back to');
    s.$('[data-agreement-live]').textContent = 'before';
    await s.press(s.row('privacy'));
    await s.close();
    assert.equal(s.live(), 'before', 'opening a viewed row again says nothing');
});

test('a document opened from inside another counts; documents that are not rows do not', async () => {
    const s = step();
    await s.press(s.row('terms'));
    await s.close(['terms', 'guidelines', 'support']);
    assert.equal(s.row('guidelines').classList.contains('is-viewed'), true, 'the Guidelines link in the Terms');
    assert.equal(s.hint().textContent, 'View each one to continue. 2 of 3 viewed.');
    assert.equal(s.live(), 'Terms of Use viewed. 2 of 3.');
    assert.equal(s.handle.viewed.support, undefined);
});

test('the last row turns the button primary in place and says so once; then Agree agrees', async () => {
    const s = step();
    for (const id of ['terms', 'privacy', 'guidelines']) {
        await s.press(s.row(id));
        await s.close();
    }
    assert.equal(s.live(), 'All viewed. You can agree now.');
    assert.equal(s.button().hasAttribute('aria-disabled'), false);
    assert.equal(s.hint().hidden, true, 'the status line goes away visually');
    same(s.button().getAttribute('aria-describedby').split(' ').map(id => s.doc.getElementById(id).className), ['ui-agreement-consent'],
        'ready, the button is described by the consent sentence alone');
    assert.equal(s.handle.ready(), true);
    await s.press(s.button());
    assert.equal(s.seen.agree, 1);
});

test('saving: over 300 ms the button says Saving…; a failure shows its message and keeps the marks', async () => {
    let fail = true;
    let release;
    const s = step({ agreeReply: () => new Promise((resolve, reject) => { release = () => (fail ? reject(new Error('The disk is full.')) : resolve()); }) });
    for (const id of ['terms', 'privacy', 'guidelines']) { await s.press(s.row(id)); await s.close(); }
    s.button().click();
    await s.time.advance(200);
    assert.equal(s.button().textContent, 'Agree and continue', 'a quick save shows nothing');
    s.button().click();
    await s.time.advance(150);
    assert.equal(s.seen.agree, 1, 'one save at a time');
    assert.equal(s.button().getAttribute('aria-busy'), 'true');
    assert.equal(s.button().textContent, 'Saving…');
    assert.ok(s.button().querySelector('.ui-spin'));
    release();
    await s.time.flush();
    assert.equal(s.button().textContent, 'Agree and continue');
    assert.equal(s.$('.ui-error').hidden, false);
    assert.equal(s.$('.ui-error').textContent, 'The disk is full.');
    const parts = s.$('.ui-agreement').children;
    assert.equal(parts.indexOf(s.$('.ui-error')), parts.indexOf(s.$('.ui-agreement-consent')) + 1, 'under the consent line');
    assert.equal(s.row('guidelines').classList.contains('is-viewed'), true, 'the step and its marks stay');
    fail = false;
    s.button().click();
    release();
    await s.time.flush();
    assert.equal(s.seen.agree, 2);
    assert.equal(s.$('.ui-error').hidden, true);
});

test('Updated policies: only the changed document is marked and must be opened again', async () => {
    const s = step({ options: { variant: 'update', required: ['privacy'], updated: ['privacy'], lead: 'x' } });
    assert.equal(s.$('h1').textContent, 'Updated policies');
    assert.equal(s.row('terms').classList.contains('is-viewed'), true, 'the rest start checked');
    assert.equal(s.row('terms').getAttribute('aria-label'), 'Terms of Use, viewed');
    assert.equal(s.row('privacy').getAttribute('aria-label'), 'Privacy Policy, updated, not viewed yet');
    assert.equal(s.row('privacy').querySelector('.ui-tag').textContent, 'Updated');
    assert.equal(s.row('terms').querySelector('.ui-tag'), null);
    assert.equal(s.hint().textContent, 'View the updated Privacy Policy to continue.');
    await s.press(s.row('terms'));
    await s.close();
    assert.equal(s.button().getAttribute('aria-disabled'), 'true', 'opening another document does not count');
    await s.press(s.row('privacy'));
    await s.close();
    assert.equal(s.button().hasAttribute('aria-disabled'), false);
    assert.equal(s.live(), 'All viewed. You can agree now.');
});

test('an updated document named by its own phrase: “Your data” reads naturally', async () => {
    const rows = [{ id: 'data', name: 'Your data', summary: 'A short summary for this app.', phrase: '“Your data”', version: '2026-11-21' }].concat(DOCS);
    const s = step({ options: { variant: 'update', rows, required: ['data'], updated: ['data'], lead: 'x' } });
    assert.equal(s.hint().textContent, 'View “Your data” again to continue.');
    assert.equal(s.row('data').getAttribute('aria-label'), 'Your data, updated, not viewed yet');
});

test('one required document that is not an update is named; the ready line takes the status line’s place', async () => {
    const s = step({ options: { required: ['guidelines'], next: 'Next, iOS asks to add Ratspeak Core’s VPN.' } });
    assert.equal(s.hint().textContent, 'View “Community Guidelines” to continue.');
    await s.press(s.row('guidelines'));
    await s.close();
    assert.equal(s.hint().textContent, 'Next, iOS asks to add Ratspeak Core’s VPN.');
    assert.equal(s.hint().hidden, false);
    same(s.button().getAttribute('aria-describedby').split(' ').map(id => s.doc.getElementById(id).textContent),
        ['By continuing, you confirm you’re 18 or older and agree to the Terms of Use and Community Guidelines.',
            'Next, iOS asks to add Ratspeak Core’s VPN.']);
});

test('marks last for the step: a new render with the same record of views keeps them', async () => {
    const viewed = {};
    const first = step({ options: { viewed } });
    await first.press(first.row('terms'));
    await first.close();
    const again = step({ options: { viewed, back: true, titleId: 'welcome-step-title', titleClass: 'welcome-title' } });
    assert.equal(again.row('terms').classList.contains('is-viewed'), true);
    assert.equal(again.hint().textContent, 'View each one to continue. 1 of 3 viewed.');
    assert.ok(again.$('h1#welcome-step-title.welcome-title'));
    await again.press(again.$('[data-agreement-back]'));
    assert.equal(again.seen.back, 1);
});

test('one sheet at a time', async () => {
    const s = step();
    s.row('terms').click();
    s.row('privacy').click();
    await s.time.flush();
    same(s.seen.open, ['terms']);
});

// Settings › Policies: when this app's agreement was accepted; "Your data" first in Ratspeak Core.
async function settingsFoot(dashboardIndex, settingsSource, reply) {
    const time = clock();
    const doc = createDocument(dashboardIndex);
    const context = kitContext(doc, time);
    context.RS.invoke = name => (name === 'agreement_state' ? Promise.resolve(reply) : Promise.reject(new Error(name)));
    const fn = /function renderSettingsAgreement\(\) \{[^]*?\n\}\n/.exec(settingsSource)[0];
    vm.runInContext(fn + '\nthis.renderSettingsAgreement = renderSettingsAgreement;', context);
    await context.renderSettingsAgreement();
    return doc;
}

test('Settings says when this app’s agreement was accepted, under the policies', async () => {
    const at = 1795023660;
    const expected = 'You agreed on ' + new Date(at * 1000).toLocaleDateString('en-US', { month: 'long', day: 'numeric', year: 'numeric' }) + '.';
    let doc = await settingsFoot(indexBody, read('static/js/settings.js'), { accepted: { documents: { terms: '2026-08-15' }, at } });
    const foot = doc.getElementById('settings-agreement-foot');
    assert.equal(foot.textContent, expected);
    assert.equal(foot.hidden, false);
    const group = foot.parentNode.children[foot.parentNode.children.indexOf(foot) - 1];
    assert.equal(group.className, 'ui-group');
    same(group.querySelectorAll('[data-about-document]').map(b => b.getAttribute('data-about-document')),
        ['data', 'terms', 'privacy', 'guidelines', 'support', 'licenses'], '"Your data" first, then the agreement’s order');
    const titles = { data: 'Your data', terms: 'Terms of Use', privacy: 'Privacy Policy', guidelines: 'Community Guidelines',
        support: 'Support and Safety', licenses: 'Licenses' };
    group.querySelectorAll('[data-about-document]').forEach(b => assert.equal(b.querySelector('.ui-prop-label').textContent,
        titles[b.getAttribute('data-about-document')], 'each row by its document’s name'));
    assert.ok(legalSource.includes("title: '" + titles.support + "'"), 'the names are the sheets’ titles');
    doc = await settingsFoot(indexBody, read('static/js/settings.js'), { accepted: null });
    assert.equal(doc.getElementById('settings-agreement-foot').hidden, true, 'nothing before an acceptance');
});

// ---- Ratspeak Core ----

function network(opts = {}) {
    const time = clock();
    const doc = createDocument(indexBody);
    const calls = [];
    const listeners = {};
    const sheets = [];
    const session = {};
    const toasts = [];
    const seen = { reloads: 0, imports: 0, hardware: 0 };
    let accepted = opts.accepted === undefined ? null : opts.accepted;
    const replies = Object.assign({
        agreement_state: () => ({ accepted, elsewhere: opts.elsewhere || null }),
        accept_agreement: args => { accepted = { documents: args.documents, at: 1 }; return { accepted }; },
        api_setup_status: () => ({ needs_setup: opts.needsSetup !== false }),
        host_state: () => opts.hostState || { state: 'ready', identity: { locked: false, active: '' } },
        api_setup_complete: () => new Promise(() => {}),
        host_start: () => ({ ok: true }),
        api_notification_settings: () => ({ enabled: false })
    }, opts.replies || {});
    const RS = {
        invoke(name, args) {
            calls.push({ name, args });
            if (!replies[name]) return Promise.resolve({});
            try { return Promise.resolve(replies[name](args)); } catch (error) { return Promise.reject(error); }
        },
        listen(name, fn) { listeners[name] = fn; return Promise.resolve(() => {}); },
        diag() {},
        openExternalUrl() { return Promise.resolve(true); }
    };
    const context = {
        window: { RS, matchMedia: () => ({ matches: false }), innerWidth: 1280, innerHeight: 800, addEventListener() {} },
        document: doc,
        MutationObserver: function() { this.observe = () => {}; },
        setTimeout: time.setTimeout, clearTimeout: time.clearTimeout,
        Intl, Date, Math, console, Promise, JSON,
        sessionStorage: {
            getItem: key => (Object.hasOwn(session, key) ? session[key] : null),
            setItem: (key, value) => { session[key] = String(value); },
            removeItem: key => { delete session[key]; }
        },
        localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
        isMobile: () => !!opts.phone,
        isTauriMobile: () => !!opts.ios,
        isIOS: () => !!opts.ios,
        escapeHtml: text => String(text).replace(/&/g, '&amp;').replace(/</g, '&lt;'),
        showToast: (text, kind) => toasts.push(text),
        reloadToAppLanding: () => { seen.reloads++; },
        importIdentity: () => { seen.imports++; },
        openHardwareWizard: () => { seen.hardware++; },
        supportsHardwareIdentities: () => true,
        _rsBuildSheet(options, onClose) {
            // Open in the page, as the kit dialog is, so the step can tell a document is up.
            const overlay = doc.createElement('div');
            overlay.className = 'ui-modal rs-sheet-shell open';
            doc.body.appendChild(overlay);
            const body = doc.createElement('div');
            const footer = doc.createElement('div');
            const title = doc.createElement('h2');
            const sheet = {
                options, overlay, body, footer, title, closed: false,
                present() {},
                dismiss() { if (!sheet.closed) { sheet.closed = true; overlay.remove(); if (onClose) onClose(true); } }
            };
            sheets.push(sheet);
            return sheet;
        }
    };
    context.window.window = context.window;
    context.RS = RS;
    vm.createContext(context);
    // Scripts run while the page loads, each with its own microtasks after it, as in a browser.
    doc.readyState = 'loading';
    return (async () => {
        for (const [source, filename] of [[kitSource, 'ui_kit.js'], [setupSource, 'setup.js'], [legalSource, 'legal_documents.js']]) {
            vm.runInContext(source, context, { filename });
            await time.flush();
        }
        doc.readyState = 'interactive';
        doc.listeners.filter(l => l.type === 'DOMContentLoaded').forEach(l => l.fn());
        return finish();
    })();
    function finish() {
    const visible = () => doc.querySelectorAll('#view-setup .setup-step').filter(s => s.style.display !== 'none').map(s => s.id);
    const $ = sel => doc.querySelector(sel);
    const n = {
        time, doc, calls, sheets, session, toasts, seen, context, $, visible,
        names: () => calls.map(c => c.name),
        emit: state => listeners.host_state(state),
        row: id => $('#setup-step-agreement [data-agreement-doc="' + id + '"]'),
        agreeButton: () => $('#setup-step-agreement [data-agreement-agree]'),
        back: () => $('#setup-step-agreement [data-agreement-back]'),
        async key(key) { doc.body.dispatchEvent(makeEvent('keydown', { key })); await time.advance(600); },
        accepted: () => accepted,
        async click(el) { el.click(); await time.advance(600); },
        async view(id) {
            n.row(id).click();
            await time.flush();
            sheets[sheets.length - 1].dismiss();
            await time.advance(60);
        },
        async viewAll() { for (const id of ['data', 'terms', 'privacy', 'guidelines']) await n.view(id); }
    };
    return n;
    }
}

const CURRENT = { data: '2026-11-22', terms: '2026-11-22', privacy: '2026-11-29', guidelines: '2026-11-22' };

test('Ratspeak Core: Create passes through the agreement, "Your data" first of four', async () => {
    const n = await network();
    await n.time.advance(600);
    same(n.visible(), ['setup-step-1']);
    await n.click(n.$('#setup-generate-btn'));
    same(n.visible(), ['setup-step-agreement'], 'the step after the welcome, before the chosen path');
    assert.equal(n.names().includes('api_setup_complete'), false);
    assert.equal(n.$('#setup-step-agreement h1').textContent, 'Before you start');
    assert.equal(n.$('#setup-step-agreement .solo-lead').textContent, 'No analytics, no ads, and no overreach. These explain the rest.');
    same(n.doc.querySelectorAll('#setup-step-agreement [data-agreement-doc]').map(b => b.getAttribute('data-agreement-doc')),
        ['data', 'terms', 'privacy', 'guidelines']);
    assert.equal(n.$('#setup-step-agreement .lbl small').textContent, 'A short summary for this app.');
    assert.equal(n.$('#setup-step-agreement .ui-agreement-hint').textContent, 'View each one to continue. 0 of 4 viewed.');
    assert.ok(n.back(), 'Back on the first run, to the welcome’s choice');
    // An early press goes to "Your data".
    await n.click(n.agreeButton());
    assert.equal(n.doc.activeElement, n.row('data'));
    assert.equal(n.names().includes('accept_agreement'), false);
    await n.view('data');
    assert.equal(n.sheets[0].title.textContent, 'Your data');
    await n.viewAll();
    assert.equal(n.agreeButton().hasAttribute('aria-disabled'), false);
    await n.click(n.agreeButton());
    const accept = n.calls.find(c => c.name === 'accept_agreement');
    same(accept.args, { documents: CURRENT }, 'each document’s effective date');
    assert.ok(n.names().indexOf('accept_agreement') < n.names().indexOf('api_setup_complete'), 'recorded, then the path');
    same(n.visible(), ['setup-step-generating']);
});

test('Ratspeak Core: Back and Escape return to the welcome’s choice, create nothing, and keep the marks', async () => {
    const n = await network();
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    await n.view('data');
    await n.click(n.back());
    same(n.visible(), ['setup-step-1'], 'a mistaken Create can go back');
    assert.equal(n.doc.activeElement, n.$('#setup-welcome-title'));
    await n.click(n.$('#setup-import-identity-btn'));
    same(n.visible(), ['setup-step-agreement']);
    assert.ok(n.row('data').classList.contains('is-viewed'), 'marks last for the step');
    // Escape belongs to an open document first.
    n.row('terms').click();
    await n.time.flush();
    await n.key('Escape');
    same(n.visible(), ['setup-step-agreement']);
    n.sheets[n.sheets.length - 1].dismiss();
    await n.time.advance(60);
    await n.key('Escape');
    same(n.visible(), ['setup-step-1'], 'Escape is Back');
    for (const name of ['api_setup_complete', 'accept_agreement', 'host_start']) assert.equal(n.names().includes(name), false, name);
    assert.equal(n.seen.imports + n.seen.hardware, 0);
    // The choice made after Back is the one that runs.
    await n.click(n.$('#setup-hardware-key-btn'));
    await n.viewAll();
    await n.click(n.agreeButton());
    assert.equal(n.seen.hardware, 1);
    assert.equal(n.seen.imports, 0);
});

test('Ratspeak Core: Restore and a hardware key open their dialogs over the welcome after Agree', async () => {
    for (const [button, count] of [['#setup-import-identity-btn', 'imports'], ['#setup-hardware-key-btn', 'hardware']]) {
        const n = await network();
        await n.time.advance(600);
        await n.click(n.$(button));
        same(n.visible(), ['setup-step-agreement']);
        assert.equal(n.seen[count], 0);
        await n.viewAll();
        await n.click(n.agreeButton());
        same(n.visible(), ['setup-step-1']);
        assert.equal(n.seen[count], 1);
    }
});

test('Ratspeak Core: once accepted, the welcome’s choices go straight to their paths', async () => {
    const n = await network({ accepted: { documents: CURRENT, at: 1 } });
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    same(n.visible(), ['setup-step-generating']);
    assert.ok(n.names().includes('api_setup_complete'));
});

test('Ratspeak Core: a save that fails keeps the step and says why', async () => {
    const n = await network({ replies: { accept_agreement: () => { throw new Error('Could not save the preference: read-only'); } } });
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    await n.viewAll();
    await n.click(n.agreeButton());
    same(n.visible(), ['setup-step-agreement']);
    assert.equal(n.$('#setup-step-agreement .ui-error').textContent, 'Could not save the preference: read-only');
    assert.equal(n.names().includes('api_setup_complete'), false);
    assert.equal(n.row('guidelines').classList.contains('is-viewed'), true);
});

test('Ratspeak Core: a profile in use without an acceptance waits on Before you continue', async () => {
    const n = await network({ needsSetup: false });
    await n.time.advance(600);
    assert.ok(n.doc.body.classList.contains('setup-active'), 'the window waits; the host is not asked to stop');
    assert.ok(n.$('#view-setup').classList.contains('active'));
    same(n.visible(), ['setup-step-agreement']);
    assert.equal(n.$('#setup-step-agreement h1').textContent, 'Before you continue');
    assert.equal(n.$('#setup-step-agreement .solo-lead').textContent,
        'No analytics, no ads, and no overreach. We care about privacy.');
    assert.equal(n.context.setupAgreementHolds(), true);
    assert.equal(n.back(), null, 'nothing to go back to');
    await n.key('Escape');
    same(n.visible(), ['setup-step-agreement']);
    n.context.holdSetupAgreementRoute({ view: 'activity' });
    // Someone who used the app before reads what changed in the Privacy Policy.
    await n.view('privacy');
    assert.ok(n.sheets[0].body.innerHTML.includes('What changed'));
    await n.view('terms');
    assert.ok(n.sheets[1].body.innerHTML.includes('What changed'), 'the Terms changed too');
    await n.view('guidelines');
    assert.ok(n.sheets[2].body.innerHTML.includes('What changed'), 'the Guidelines now name both apps');
    await n.view('data');
    assert.ok(n.sheets[3].body.innerHTML.includes('What changed'), '"Your data" now names the app and its VPN');
    await n.viewAll();
    await n.click(n.agreeButton());
    assert.equal(n.seen.reloads, 1);
    same(n.accepted().documents, CURRENT);
    same(n.context.takeHeldAgreementRoute(), { view: 'activity' }, 'a route that came while it waited opens after');
    assert.equal(n.context.takeHeldAgreementRoute(), null, 'once');
});

test('Ratspeak Core: Updated policies asks only for the changed document, with what changed', async () => {
    const n = await network({ needsSetup: false, accepted: { documents: Object.assign({}, CURRENT, { privacy: '2026-08-15' }), at: 1 } });
    await n.time.advance(600);
    assert.equal(n.$('#setup-step-agreement h1').textContent, 'Updated policies');
    assert.equal(n.$('#setup-step-agreement .solo-lead').textContent,
        'The Privacy Policy changed on November 29, 2026. It now covers the camera, the public map, and update checks.');
    assert.equal(n.$('#setup-step-agreement .ui-agreement-hint').textContent, 'View the updated Privacy Policy to continue.');
    assert.equal(n.back(), null);
    assert.equal(n.row('data').classList.contains('is-viewed'), true);
    await n.view('data');
    assert.equal(n.sheets[0].body.innerHTML.includes('What changed'), false);
    await n.view('privacy');
    assert.ok(n.sheets[1].body.innerHTML.includes('<strong>What changed:</strong>'));
    await n.click(n.agreeButton());
    same(n.accepted().documents, CURRENT, 'every document’s current version');
    assert.equal(n.seen.reloads, 1);
});

test('Ratspeak Core: what was agreed to in Ratspeak is not asked again; "Your data" is', async () => {
    const elsewhere = { documents: { terms: CURRENT.terms, privacy: CURRENT.privacy, guidelines: CURRENT.guidelines }, at: 1 };
    const n = await network({ elsewhere });
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    same(n.visible(), ['setup-step-agreement'], 'Ratspeak’s alone never sets Ratspeak Core up');
    assert.equal(n.$('#setup-step-agreement h1').textContent, 'Before you start');
    assert.equal(n.$('#setup-step-agreement .solo-lead').textContent, 'You’ve already agreed to the rest in Ratspeak.');
    same(n.doc.querySelectorAll('#setup-step-agreement [data-agreement-doc]').map(b => b.getAttribute('data-agreement-doc')), ['data']);
    assert.equal(n.$('#setup-step-agreement .ui-agreement-consent'), null);
    assert.equal(n.$('#setup-step-agreement .ui-tag'), null);
    assert.equal(n.$('#setup-step-agreement .ui-agreement-hint').textContent, 'View “Your data” to continue.');
    assert.equal(n.agreeButton().textContent, 'Continue');
    assert.ok(n.back());
    await n.view('data');
    await n.click(n.agreeButton());
    same(n.accepted().documents, CURRENT, 'all four, as this app’s own');
    same(n.visible(), ['setup-step-generating']);

    const gate = await network({ needsSetup: false, elsewhere });
    await gate.time.advance(600);
    assert.equal(gate.$('#setup-step-agreement .solo-lead').textContent, 'You’ve already agreed to the rest in Ratspeak.');
    assert.equal(gate.back(), null, 'nothing to go back to');
});

test('Ratspeak Core: accepted and current, nothing waits', async () => {
    const n = await network({ needsSetup: false, accepted: { documents: CURRENT, at: 1 } });
    await n.time.advance(600);
    assert.equal(n.doc.body.classList.contains('setup-active'), false);
    assert.equal(n.$('#view-setup').classList.contains('active'), false);
    assert.equal(n.$('#setup-step-agreement').innerHTML, '');
    assert.equal(n.context.setupAgreementHolds(), false);
});

test('Ratspeak Core on a phone: the agreement and the off step take focus to their titles', async () => {
    const title = n => n.$('#setup-step-agreement h1');
    const first = await network({ phone: true });
    await first.time.advance(600);
    await first.click(first.$('#setup-generate-btn'));
    assert.equal(first.doc.activeElement, title(first), 'Before you start');
    for (const [label, opts] of [['Before you continue', {}],
        ['Updated policies', { accepted: { documents: Object.assign({}, CURRENT, { privacy: '2026-08-15' }), at: 1 } }]]) {
        const n = await network(Object.assign({ phone: true, needsSetup: false }, opts));
        await n.time.advance(600);
        assert.equal(title(n).textContent, label);
        assert.equal(n.doc.activeElement, title(n), label);
    }
    const ios = await network({ phone: true, ios: true, hostState: { state: 'absent', blocked: 'not_added' } });
    await ios.time.advance(600);
    await ios.click(ios.$('#setup-generate-btn'));
    await ios.viewAll();
    await ios.click(ios.agreeButton());
    ios.emit({ state: 'absent' });
    ios.emit({ state: 'absent', blocked: 'not_added' });
    await ios.time.advance(600);
    same(ios.visible(), ['setup-step-vpn-off']);
    assert.equal(ios.doc.activeElement, ios.$('#setup-step-vpn-off h1'), 'VPN not allowed');
    // Other steps keep their phone behaviour.
    const created = await network({ phone: true, accepted: { documents: CURRENT, at: 1 } });
    await created.time.advance(600);
    await created.click(created.$('#setup-generate-btn'));
    same(created.visible(), ['setup-step-generating']);
    assert.notEqual(created.doc.activeElement, created.$('#setup-step-generating h1'));
});

test('Ratspeak Core on iOS: the welcome and the step draw without a host; Start only from Agree', async () => {
    const n = await network({ ios: true, hostState: { state: 'absent', blocked: 'not_added' } });
    await n.time.advance(600);
    assert.ok(n.doc.body.classList.contains('setup-hostless'));
    assert.equal(n.doc.body.classList.contains('checking-setup'), false);
    same(n.visible(), ['setup-step-1']);
    assert.equal(n.names().includes('api_setup_status'), false, 'no host to ask');
    await n.click(n.$('#setup-generate-btn'));
    same(n.visible(), ['setup-step-agreement']);
    await n.viewAll();
    assert.equal(n.$('#setup-step-agreement .ui-agreement-hint').textContent, 'Next, iOS asks to add Ratspeak Core’s VPN.');
    assert.equal(n.names().includes('host_start'), false, 'never a Start before the record');
    await n.click(n.agreeButton());
    assert.ok(n.names().indexOf('accept_agreement') < n.names().indexOf('host_start'), 'saved locally first, then the prompt');
    assert.equal(n.session.ratspeak_setup_path, 'create', 'the path survives the reload a starting host brings');
    await n.time.advance(400);
    assert.equal(n.agreeButton().textContent, 'Turning on…');
    await n.click(n.back());
    same(n.visible(), ['setup-step-agreement'], 'no Back while iOS asks');
    // iOS asks (no block while the configuration saves), then Don't Allow.
    n.emit({ state: 'absent' });
    n.emit({ state: 'absent', blocked: 'not_added' });
    await n.time.advance(600);
    same(n.visible(), ['setup-step-vpn-off']);
    assert.equal(n.$('#setup-step-vpn-off h1').textContent, 'VPN not allowed');
    assert.equal(n.$('#setup-step-vpn-off .solo-lead').textContent,
        'Ratspeak Core can’t connect without its VPN. Tap Try again, then choose Allow. Your browsing never goes through it.');
    assert.equal(n.$('#setup-vpn-on-btn').textContent, 'Try again');
    // Try again asks again; Allow starts the host, and the page starts over on it with the path kept.
    await n.click(n.$('#setup-vpn-on-btn'));
    assert.equal(n.calls.filter(c => c.name === 'host_start').length, 2);
    n.emit({ state: 'connecting' });
    n.emit({ state: 'ready', identity: { locked: false, active: '' } });
    await n.time.advance(600);
    assert.equal(n.seen.reloads, 1);
    assert.equal(n.session.ratspeak_setup_path, 'create');
    assert.equal(n.names().includes('api_setup_complete'), false, 'Create runs on the reloaded page, once');
});

test('Ratspeak Core on iOS: the reload after Allow resumes the chosen path without asking again', async () => {
    for (const [path, done] of [['restore', n => n.seen.imports === 1], ['create', n => n.names().includes('api_setup_complete')]]) {
        const n = await network({ ios: true, accepted: { documents: CURRENT, at: 1 } });
        n.session.ratspeak_setup_path = path;
        await n.time.advance(1200);
        assert.equal(n.doc.body.classList.contains('setup-hostless'), false, 'a record means the host is asked as usual');
        assert.ok(done(n), path + ' resumes');
        assert.equal(n.names().includes('host_start'), false);
        assert.equal(n.session.ratspeak_setup_path, undefined, 'once');
    }
    // A host that turns out to have an identity already drops the kept path.
    const set = await network({ ios: true, needsSetup: false, accepted: { documents: CURRENT, at: 1 } });
    set.session.ratspeak_setup_path = 'create';
    await set.time.advance(1200);
    assert.equal(set.session.ratspeak_setup_path, undefined);
    assert.equal(set.names().includes('api_setup_complete'), false);
});

test('Ratspeak Core: an identity set up elsewhere while the step waits ends onboarding here', async () => {
    const n = await network();
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    same(n.visible(), ['setup-step-agreement']);
    n.emit({ state: 'ready', identity: { locked: false, active: 'a1b2' } });
    assert.equal(n.seen.reloads, 1, 'the reloaded page asks with Before you continue');
});

test('Ratspeak Core on iOS: a prompt that never answers still lands on Turn on, and a later Allow continues', async () => {
    const n = await network({ ios: true, hostState: { state: 'absent', blocked: 'not_added' } });
    await n.time.advance(600);
    await n.click(n.$('#setup-generate-btn'));
    await n.viewAll();
    await n.click(n.agreeButton());
    n.emit({ state: 'absent', blocked: 'not_added' });
    await n.time.advance(5000);
    same(n.visible(), ['setup-step-agreement'], 'a block from before the prompt is not its answer');
    await n.time.advance(20000);
    same(n.visible(), ['setup-step-vpn-off']);
    n.emit({ state: 'ready', identity: { locked: false, active: '' } });
    await n.time.advance(600);
    assert.equal(n.seen.reloads, 1);
    assert.equal(n.session.ratspeak_setup_path, 'create');
});

test('Ratspeak Core on iOS: a host that already serves is asked as on other platforms', async () => {
    const n = await network({ ios: true, needsSetup: false });
    await n.time.advance(600);
    assert.equal(n.doc.body.classList.contains('setup-hostless'), false);
    assert.equal(n.$('#setup-step-agreement h1').textContent, 'Before you continue');
});

test('Ratspeak Core on iOS: agreed but empty with no tunnel coming starts at the welcome, not Turn on', async () => {
    for (const blocked of ['not_added', 'stopped']) {
        const n = await network({
            ios: true,
            accepted: { documents: CURRENT, at: 1 },
            hostState: { state: 'absent', blocked },
            replies: { profile_has_identity: () => false }
        });
        await n.time.advance(600);
        assert.ok(n.doc.body.classList.contains('setup-hostless'), blocked);
        same(n.visible(), ['setup-step-1']);
        assert.equal(n.names().includes('api_setup_status'), false, 'no host to ask');
        await n.click(n.$('#setup-generate-btn'));
        same(n.visible(), ['setup-step-vpn-off'], 'agreed already: the VPN step says why before iOS asks');
        assert.equal(n.names().includes('host_start'), false, 'no prompt until Try again');
        await n.click(n.$('#setup-vpn-on-btn'));
        assert.equal(n.calls.filter(c => c.name === 'host_start').length, 1);
        assert.equal(n.session.ratspeak_setup_path, 'create', 'the chosen path survives the reload');
    }
});

test('Ratspeak Core on iOS: agreed with an identity, or a tunnel coming, asks the host as before', async () => {
    const held = await network({
        ios: true,
        accepted: { documents: CURRENT, at: 1 },
        hostState: { state: 'absent', blocked: 'not_added' },
        replies: { profile_has_identity: () => true }
    });
    await held.time.advance(600);
    assert.equal(held.doc.body.classList.contains('setup-hostless'), false);
    const coming = await network({
        ios: true,
        accepted: { documents: CURRENT, at: 1 },
        hostState: { state: 'starting' },
        replies: { profile_has_identity: () => false }
    });
    await coming.time.advance(600);
    assert.equal(coming.doc.body.classList.contains('setup-hostless'), false);
    assert.equal(coming.names().includes('profile_has_identity'), false, 'a coming tunnel is waited for');
});

// A run that stops awaiting fails rather than exiting quietly.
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
    console.log('Agreement tests passed (' + tests.length + ')');
    process.exitCode = 0;
})().catch(error => {
    console.error(error);
    process.exit(1);
});
