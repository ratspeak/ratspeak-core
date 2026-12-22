#!/usr/bin/env node
'use strict';

// A YubiKey's own PIN: the sheet says how many tries the key has left. A
// key-only YubiKey's PUK is shown once, as a recovery phrase is.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const js = path.join(__dirname, '..', '..', 'dashboard', 'static', 'js');
const identity = fs.readFileSync(path.join(js, 'identity.js'), 'utf8');
const html = fs.readFileSync(path.join(__dirname, '..', '..', 'dashboard', 'index.html'), 'utf8');

function functionSource(source, name) {
    const start = source.indexOf('function ' + name + '(');
    assert.notEqual(start, -1, name + ' must exist');
    let depth = 0;
    for (let index = source.indexOf('{', start); index < source.length; index++) {
        if (source[index] === '{') depth++;
        if (source[index] === '}' && --depth === 0) return source.slice(start, index + 1);
    }
    throw new Error('unterminated ' + name);
}

const settle = () => new Promise(resolve => setImmediate(resolve));

function element(id) {
    return {
        id, value: '', textContent: '', hidden: false, disabled: false, checked: false,
        style: {}, attributes: {}, listeners: {}, replaced: null,
        classList: {
            names: new Set(),
            add(name) { this.names.add(name); },
            remove(name) { this.names.delete(name); },
            contains(name) { return this.names.has(name); }
        },
        setAttribute(name, value) { this.attributes[name] = value; },
        removeAttribute(name) { delete this.attributes[name]; },
        addEventListener(name, fn) { this.listeners[name] = fn; },
        cloneNode() { return element(id); },
        replaceWith(next) { this.replaced = next; },
        focus() {}
    };
}

function load(reply) {
    const elements = new Map();
    const get = id => {
        if (!elements.has(id)) elements.set(id, element(id));
        return elements.get(id);
    };
    const parts = { '.hw-unlock-title': get('title'), '.hw-unlock-sub': get('sub') };
    get('hw-unlock-overlay').querySelector = sel => parts[sel] || get(sel.replace('#', ''));
    const seen = { reloads: 0, steps: [], titles: [], finished: [], copied: [] };
    const context = {
        console,
        window: { location: { reload() { seen.reloads++; } } },
        document: { getElementById: get },
        RS: {
            invoke: () => reply(),
            copySecret(text) { seen.copied.push(text); return Promise.resolve(true); }
        },
        showSecretCopiedToast() {},
        showToast() {},
        _hwShowWorking() {},
        _hwSetTitle(title) { seen.titles.push(title); },
        _hwShowStep(step) { seen.steps.push(step); },
        _hwFinish(res) { seen.finished.push(res); },
        _hwProvisionPayload: () => ({}),
        _hwProvisionFailure(error) { throw error; }
    };
    vm.runInNewContext([
        'var _hwUnlockPending = false;',
        'var _hwCtx = {};',
        functionSource(identity, 'hwUnlockPending'),
        functionSource(identity, '_hwDoUnlock'),
        functionSource(identity, '_hwProvisionHardwareOnly'),
        functionSource(identity, '_hwShowPuk'),
        functionSource(identity, '_hwCopyPuk')
    ].join('\n'), context, { filename: 'identity.js' });
    return { context, get, seen };
}

function failure(error, remaining, locked = false) {
    return () => Promise.resolve({ ok: false, kind: 'hardware', error, locked, remaining });
}

(async () => {
    let h = load(failure('Wrong PIN', 2));
    h.get('hw-unlock-pin').value = '1234567';
    h.context._hwDoUnlock();
    assert.equal(h.context.hwUnlockPending(), true, 'the answer is awaited');
    await settle();
    assert.equal(h.context.hwUnlockPending(), false);
    assert.equal(h.get('hw-unlock-error').textContent, 'Incorrect PIN — 2 attempts left.');
    assert.equal(h.get('hw-unlock-btn').disabled, false, 'tries remain');

    h = load(failure('Wrong PIN', 0, true));
    h.get('hw-unlock-pin').value = '1234567';
    h.context._hwDoUnlock();
    await settle();
    assert.match(h.get('hw-unlock-error').textContent, /locked/);

    // Key-only provisioning shows the new PUK once, covered until asked.
    h = load(() => Promise.resolve({ hash: 'ab', lxmf_hash: 'cd', puk: '40912738' }));
    h.context._hwProvisionHardwareOnly();
    await settle();
    assert.deepEqual(h.seen.steps, ['hw-step-puk']);
    assert.deepEqual(h.seen.titles, ['Write down your PUK']);
    assert.equal(h.get('hw-puk-value').textContent, '40912738');
    assert.equal(h.get('hw-puk-shell').classList.contains('is-covered'), true);
    assert.equal(h.get('hw-puk-continue-btn').disabled, true, 'Continue waits for the check');
    assert.deepEqual(h.seen.finished, []);
    h.context._hwCopyPuk();
    assert.deepEqual(h.seen.copied, ['40912738']);

    // Without one (an older host), it finishes as before.
    h = load(() => Promise.resolve({ hash: 'ab', lxmf_hash: 'cd' }));
    h.context._hwProvisionHardwareOnly();
    await settle();
    assert.deepEqual(h.seen.steps, []);
    assert.equal(h.seen.finished.length, 1);

    for (const id of ['hw-step-puk', 'hw-puk-shell', 'hw-puk-value', 'hw-puk-cover', 'hw-puk-copy-btn', 'hw-puk-confirm', 'hw-puk-continue-btn']) {
        assert.match(html, new RegExp('id="' + id + '"'), id);
    }
    assert.match(html, /This is the only time it’s shown; Ratspeak doesn’t store it\./);

    console.log('PIN attempt tests passed');
})().catch(error => {
    console.error(error);
    process.exit(1);
});
