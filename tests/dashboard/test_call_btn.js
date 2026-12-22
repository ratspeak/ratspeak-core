#!/usr/bin/env node
// RS.kit.callBtn and its stylesheet: one round control for every call
// state, the call face's avatar size, and the call glyphs. The messenger's call screen draws with it.
'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.join(__dirname, '..', '..', 'dashboard', 'static');
const source = fs.readFileSync(path.join(root, 'js', 'ui_kit.js'), 'utf8');
const css = fs.readFileSync(path.join(root, 'css', '07-ui-components.css'), 'utf8');
const context = {
    window: { matchMedia: () => ({ matches: false }) },
    document: { readyState: 'loading', addEventListener() {}, body: null, querySelectorAll: () => [] },
    Intl, Date, Math, console
};
context.window.window = context.window;
vm.createContext(context);
vm.runInContext(source + '\nthis.RS = window.RS;', context);
const kit = context.RS.kit;

for (const name of ['mic-off', 'volume', 'headphones', 'smartphone', 'phone', 'message', 'mic', 'x']) {
    assert.match(kit.icon(name), /^<svg class="ui-ico"/, name + ' is a kit glyph');
}

// Each kind is a button with a disc (hidden from assistive tech) and its visible label.
let html = kit.callBtn('answer', 'phone', 'Answer');
assert.equal(html, '<button type="button" class="ui-call-btn ui-call-btn--answer"><span class="disc" aria-hidden="true">' +
    kit.icon('phone') + '</span><span class="lbl">Answer</span></button>');
assert.doesNotMatch(html, /aria-pressed|aria-haspopup|disabled|aria-label/, 'a plain action states nothing it is not');

// A toggle says its state in aria-pressed, true or false, never left out once given.
assert.match(kit.callBtn('toggle', 'mic-off', 'Muted', { pressed: true }), /aria-pressed="true"[^>]*><span class="disc"[^]*>Muted<\/span>/);
assert.match(kit.callBtn('toggle', 'volume', 'Speaker', { pressed: false }), /aria-pressed="false"/);
assert.match(kit.callBtn('toggle', 'volume', 'Speaker', { pressed: 0 }), /aria-pressed="false"/);

// The route opens a menu and is named for what it does; the label stays the device's name.
html = kit.callBtn('toggle', 'headphones', 'AirPods <Pro>', { menu: true, aria: 'Audio: AirPods <Pro>' });
assert.match(html, / aria-haspopup="menu" aria-label="Audio: AirPods &lt;Pro&gt;">/);
assert.match(html, /<span class="lbl">AirPods &lt;Pro&gt;<\/span>/, 'labels are escaped');

// Hold to talk: a second line, an id and data for its owner, and disabled.
html = kit.callBtn('hold', 'mic', 'Hold to talk', { pressed: false, sub: 'Up to 10 seconds', id: 'talk', cls: 'x"y', data: { 'call-act': 'talk' }, disabled: true });
assert.match(html, /^<button type="button" class="ui-call-btn ui-call-btn--hold x&quot;y" id="talk" data-call-act="talk" aria-pressed="false" disabled>/);
assert.match(html, /<span class="lbl">Hold to talk<small>Up to 10 seconds<\/small><\/span>/);

// The call face.
assert.match(kit.avatar('ab'.repeat(16), 112), /^<span class="ui-avatar ui-avatar--112"><svg[^>]* width="112"/);

// The stylesheet: sizes, inks, the pressed toggle, the turned handset, the target, focus, motion.
const rule = sel => {
    const at = css.indexOf('\n' + sel + ' {');
    assert(at >= 0, 'missing rule ' + sel);
    return css.slice(at, css.indexOf('}', at));
};
assert.match(rule('.ui-call-btn'), /--d: 72px;[^]*width: 96px;[^]*border: 0;/);
assert.match(rule('.ui-call-btn--toggle'), /--d: 64px;/);
assert.match(rule('.ui-call-btn--hold'), /--d: 88px; --cb-bg: var\(--tint-bg\); --cb-fg: var\(--accent-ink\);/);
// Answer and End: the phone's green and red with white glyphs in every theme, never a theme's status ink.
const luminance = hex => {
    const c = [1, 3, 5].map(i => parseInt(hex.slice(i, i + 2), 16) / 255)
        .map(v => v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4));
    return 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
};
const onWhite = hex => 1.05 / (luminance(hex) + 0.05);
const darker = (hex, keep) => '#' + [1, 3, 5].map(i => Math.round(parseInt(hex.slice(i, i + 2), 16) * keep)
    .toString(16).padStart(2, '0')).join('');
const ink = sel => {
    const match = rule(sel).match(/--cb-bg: (#[0-9a-f]{6}); --cb-fg: #fff;/);
    assert(match, sel + ' is a fixed colour under a white glyph');
    return match[1];
};
const contrastAt = css.indexOf('@media (prefers-contrast: more) {');
const contrast = css.slice(contrastAt, css.indexOf('@media (hover: hover)', contrastAt));
for (const [sel, floor] of [['.ui-call-btn--answer', 3], ['.ui-call-btn--end', 3]]) {
    const base = ink(sel);
    assert(onWhite(base) >= floor, sel + ' white glyph ' + onWhite(base).toFixed(2) + ':1');
    assert(onWhite(darker(base, 0.88)) > onWhite(base) && onWhite(darker(base, 0.76)) > onWhite(darker(base, 0.88)), sel + ' darkens on hover, more on press');
    const more = contrast.match(new RegExp(sel.replace(/[.-]/g, '\\$&') + ' \\{ --cb-bg: (#[0-9a-f]{6}); \\}'));
    assert(more && onWhite(more[1]) >= 4.5, sel + ' with Increase Contrast');
}
assert.match(css, /@media \(hover: hover\) \{ \.ui-call-btn:is\(\.ui-call-btn--answer, \.ui-call-btn--end\):not\(:disabled\):hover > \.disc \{ background: color-mix\(in srgb, var\(--cb-bg\) 88%, #000\); \} \}/);
assert.match(rule('.ui-call-btn:is(.ui-call-btn--answer, .ui-call-btn--end).is-hover > .disc'), /color-mix\(in srgb, var\(--cb-bg\) 88%, #000\)/);
assert.match(rule('.ui-call-btn:is(.ui-call-btn--answer, .ui-call-btn--end):is(:active, .is-press) > .disc'), /color-mix\(in srgb, var\(--cb-bg\) 76%, #000\)/);
assert.match(rule('.ui-call-btn--end > .disc .ui-ico'), /rotate\(135deg\)/);
assert.match(rule('.ui-call-btn--toggle[aria-pressed="true"]'), /--cb-bg: var\(--accent\); --cb-fg: var\(--on-accent\);/);
assert.match(rule('.ui-call-btn--hold[aria-pressed="true"]'), /--cb-bg: var\(--accent\);/);
assert.match(rule('.ui-call-btn > .disc'), /width: var\(--d\); height: var\(--d\); border-radius: 50%; background: var\(--cb-bg\); color: var\(--cb-fg\);/);
assert.match(rule('.ui-call-btn:is(:focus-visible, .is-focus) > .disc'), /outline: 2px solid var\(--focus-ring\); outline-offset: 3px;/);
assert.match(rule('.ui-call-btn:disabled > *'), /opacity: var\(--opacity-disabled\);/);
assert.match(rule('.ui-call-btn:disabled'), /opacity: 1;/, 'dimmed once: an app’s button:disabled never dims the box as well');
assert.match(css, /@media \(prefers-reduced-motion: reduce\) \{ \.ui-call-btn > \.disc \{ transition: none; \} \}/);
assert.match(css, /\.ui-avatar--112 \{ --s: 112px; \}/);
const block = css.slice(css.indexOf('\n.ui-call-btn {'), css.indexOf('/* Send button'));
assert.doesNotMatch(block, /box-shadow|gradient|border: 1px/, 'no borders, shadows, or gradients');

console.log('Call button checks passed');
