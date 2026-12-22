#!/usr/bin/env node
'use strict';

// Settings › Privacy › Encryption on iPhone and iPad: the key's copy in iCloud Keychain.

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const settings = fs.readFileSync(path.join(__dirname, '..', '..', 'dashboard', 'static', 'js', 'settings.js'), 'utf8');
const start = settings.indexOf('var _settingsKeySync = null;');
const source = settings.slice(start, settings.indexOf('// Turn off: the network stops for every app', start));
const flush = async () => { for (let i = 0; i < 20; i++) await Promise.resolve(); };

async function load({ enabled, ios = true, identity = { hash: 'a1', has_mnemonic: true, backup: 'saved' }, refuse = false }) {
    const calls = { invoke: [], toasts: [], viewed: [], exported: [] };
    const section = { hidden: true };
    const toggle = { checked: false, disabled: false, listeners: {}, addEventListener(type, fn) { this.listeners[type] = fn; } };
    const h = { calls, section, toggle, dialog: null };
    const context = {
        document: { getElementById: id => (id === 'settings-key-sync-toggle' ? toggle : section) },
        isIOS: () => ios,
        activeIdentity: () => identity,
        exportIdentityBackup: hash => calls.exported.push(hash),
        showToast: message => calls.toasts.push(message),
        _settingsSyncSwitch(input, checked, busy) { input.checked = checked; input.disabled = busy; },
        RS: {
            recoveryPhrase: { unsaved: i => i.backup === 'unsaved', view: i => calls.viewed.push(i.hash) },
            kit: {
                dialog(opts) {
                    h.dialog = {
                        opts, open: true, close() { this.open = false; opts.onClose(); },
                        dialog: { addEventListener(type, fn) { h.press = which => fn({ target: { closest: () => ({ getAttribute: () => which }) } }); } }
                    };
                    return h.dialog;
                }
            },
            invoke(name, args) {
                calls.invoke.push([name, args && args.enabled]);
                if (name === 'api_key_sync') return Promise.resolve({ enabled });
                return refuse ? Promise.reject(new Error('iCloud Keychain didn’t take the key. Try again.')) : Promise.resolve({ enabled: args.enabled });
            }
        }
    };
    vm.runInNewContext(source, context, { filename: 'settings.js' });
    context.initKeySync();
    await flush();
    h.flip = async checked => { toggle.checked = checked; toggle.listeners.change(); await flush(); };
    return h;
}

const tests = {
    'only where the key can sync, and off until turned on': async () => {
        const android = await load({ ios: false });
        assert.deepEqual([android.section.hidden, android.calls.invoke], [true, []]);
        assert.equal((await load({ enabled: undefined })).section.hidden, true);
        const h = await load({ enabled: false });
        assert.deepEqual([h.section.hidden, h.toggle.checked], [false, false]);
        await h.flip(true);
        assert.equal(h.dialog, null, 'turning on asks nothing');
        assert.deepEqual([h.calls.invoke[1], h.toggle.checked, h.toggle.disabled], [['set_key_sync', true], true, false]);
    },
    'a refusal says so and leaves the switch as it was': async () => {
        const h = await load({ enabled: false, refuse: true });
        await h.flip(true);
        assert.deepEqual([h.toggle.checked, h.calls.toasts.length], [false, 1]);
    },
    'turning off asks first': async () => {
        const h = await load({ enabled: true });
        await h.flip(false);
        assert.equal(h.toggle.checked, true, 'on until confirmed');
        assert.doesNotMatch(h.dialog.opts.body, /haven’t saved/);
        h.dialog.close();
        assert.deepEqual([h.toggle.checked, h.calls.invoke.length], [true, 1]);
        await h.flip(false);
        h.press('off');
        await flush();
        assert.deepEqual([h.calls.invoke[1], h.toggle.checked], [['set_key_sync', false], false]);
    },
    'with nothing saved it offers that first': async () => {
        const h = await load({ enabled: true, identity: { hash: 'a1', has_mnemonic: true, backup: 'unsaved' } });
        await h.flip(false);
        assert.match(h.dialog.opts.body, /You haven’t saved either yet\./);
        h.press('save');
        await flush();
        assert.deepEqual([h.calls.viewed, h.calls.invoke.length, h.toggle.checked], [['a1'], 1, true]);
        const file = await load({ enabled: true, identity: { hash: 'a1', has_mnemonic: false, backup: 'unsaved' } });
        await file.flip(false);
        file.press('save');
        assert.deepEqual(file.calls.exported, ['a1']);
    }
};

(async () => {
    let failed = 0;
    for (const [name, run] of Object.entries(tests)) {
        try {
            await run();
            console.log('ok    ' + name);
        } catch (error) {
            failed++;
            console.error('FAIL  ' + name + '\n' + error.stack);
        }
    }
    process.exit(failed ? 1 : 0);
})();
