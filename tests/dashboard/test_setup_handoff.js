#!/usr/bin/env node
// Onboarding ends when an identity is set up elsewhere (another network app,
// the command line), but never under an identity this window is creating.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const setupSource = fs.readFileSync(
    path.join(__dirname, '..', '..', 'dashboard', 'static', 'js', 'setup.js'),
    'utf8'
);
const flush = async () => { for (let i = 0; i < 10; i++) await Promise.resolve(); };

const READY = { state: 'ready', host_version: '1.0.0', identity: { locked: false, active: 'a1b2' } };

function load({ needsSetup = true, hostState = { state: 'ready', identity: { locked: false } } } = {}) {
    const elements = {};
    const element = id => elements[id] || (elements[id] = {
        id,
        style: { display: '' },
        dataset: {},
        textContent: '',
        innerHTML: '',
        disabled: false,
        classList: { add() {}, remove() {}, contains() { return false; }, toggle() {} },
        listeners: {},
        addEventListener(type, fn) { this.listeners[type] = fn; },
        setAttribute() {},
        removeAttribute() {},
        querySelector() { return null; },
        querySelectorAll() { return []; },
        focus() {},
        blur() {}
    });
    const harness = { reloads: 0, dialogOpen: false, handlers: {}, elements };
    // The agreement step and the welcomes Ratspeak's state calls for start hidden, as in index.html.
    element('setup-step-agreement').style.display = 'none';
    for (const id of ['setup-step-ready', 'setup-step-bring', 'setup-step-older', 'setup-step-moving']) {
        element(id).style.display = 'none';
    }
    const document = {
        body: element('body'),
        getElementById: element,
        querySelector(selector) {
            if (selector === '.ui-modal.open, #hw-modal-overlay:not([hidden])') {
                return harness.dialogOpen ? element('identity-modal') : null;
            }
            return null;
        },
        querySelectorAll() { return []; },
        addEventListener(type, fn) { if (type === 'DOMContentLoaded') harness.domReady = fn; }
    };
    const RS = {
        invoke(name) {
            if (name === 'api_setup_status') return Promise.resolve({ needs_setup: needsSetup });
            // This app's agreement is accepted; test_agreement.js covers the step.
            if (name === 'agreement_state') return Promise.resolve({ accepted: { documents: {} } });
            if (name === 'host_state') return Promise.resolve(hostState);
            // The create flow waits here; its steps are not under test.
            if (name === 'api_setup_complete') return new Promise(() => {});
            return Promise.resolve({});
        },
        listen(name, handler) {
            harness.handlers[name] = handler;
            return Promise.resolve(() => {});
        },
        diag() {},
        kit: { agreement: { plan: () => ({ variant: null, required: [], updated: [] }), held: () => null } }
    };
    const context = {
        RS,
        document,
        window: { RS },
        setTimeout,
        clearTimeout,
        setInterval,
        clearInterval,
        reloadToAppLanding() { harness.reloads++; },
        isMobile() { return false; }
    };
    vm.runInNewContext(setupSource, context, { filename: 'setup.js' });
    harness.element = element;
    harness.emit = state => (harness.handlers.host_state || (() => {}))(state);
    return harness;
}

(async () => {
    let h = load();
    await flush();
    assert.equal(h.reloads, 0, 'no identity yet');
    h.emit({ state: 'ready', identity: { locked: false } });
    h.emit({ state: 'connecting' });
    assert.equal(h.reloads, 0);
    h.emit(READY);
    assert.equal(h.reloads, 1, 'an identity set up elsewhere ends onboarding');

    h = load();
    await flush();
    h.element('setup-step-1').style.display = 'none';
    h.emit(READY);
    assert.equal(h.reloads, 0, 'the identity this window is creating keeps its steps');

    h = load();
    await flush();
    h.dialogOpen = true;
    h.emit(READY);
    assert.equal(h.reloads, 0, 'an import or a hardware key in progress keeps its dialog');

    // The click that creates an identity here holds onboarding before its step shows.
    h = load();
    await flush();
    h.domReady();
    h.element('setup-generate-btn').listeners.click();
    h.emit(READY);
    assert.equal(h.reloads, 0, 'a create started here is never cut off');

    h = load({ hostState: READY });
    await flush();
    assert.equal(h.reloads, 1, 'one that appeared before onboarding showed ends it too');

    h = load({ needsSetup: false });
    await flush();
    h.emit(READY);
    assert.equal(h.reloads, 0, 'a set-up app never reloads for its own identity');

    console.log('Setup hand-off tests passed');
})().catch(error => {
    console.error(error);
    process.exit(1);
});
