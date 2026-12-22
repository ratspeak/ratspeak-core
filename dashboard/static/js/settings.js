function openSettings() {
    switchView('settings');
    initSettingsSectionNav();
    showSettingsMobileSectionIndex({ restoreFocus: false });
    initHapticsToggle();
    initActivityIdentityProtectionToggle();
    initDeveloperModeToggle();
    initWindowDecorationsToggle();
    initDiagnosticLogToggle();
    initLoginItemToggle();
    initCloseBehaviorToggle();
    renderSettingsVersion();
}

var _settingsVersionLabel = '';
var _settingsVersionLine = '';
var _settingsVersionValue = '';
var _settingsUpdateCheckInFlight = false;
var _settingsDeveloperModeBound = false;
var _settingsDeveloperModeStorageKey = 'ratspeak-developer-mode-enabled';
var _settingsDeveloperModeEnabled = readDeveloperModePreference();
var _settingsActivityIdentityProtectionBound = false;
var _settingsActivityIdentityProtectionBusy = false;
var _settingsActivityIdentityProtectionEnabled = true;
// Ratspeak Core reads its own repo's latest release, tagged v<version>.
// People download from the website, with the GitHub release one tap away.
var RATSPEAK_RELEASE_LATEST_URL = 'https://api.github.com/repos/ratspeak/ratspeak-core/releases/latest';
var RATSPEAK_DOWNLOAD_URL = 'https://ratspeak.org/download.html#desktop';
var RATSPEAK_RELEASES_URL = 'https://github.com/ratspeak/ratspeak-core/releases';
var RATSPEAK_CORE_TAG_RE = /^v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?)$/;
var RATSPEAK_RELEASE_TAG_RE = /^v?\d+(\.\d+){1,3}[0-9A-Za-z.-]*$/;

// A kit switch: the input carries the state, its label spins while a change is saving.
function _settingsSyncSwitch(input, checked, busy, disabled) {
    if (!input) return;
    input.checked = !!checked;
    input.disabled = !!busy || !!disabled;
    var track = input.closest && input.closest('.ui-switch');
    if (track && track.classList) track.classList.toggle('is-busy', !!busy);
    input.setAttribute('aria-busy', busy ? 'true' : 'false');
}

// A kit segmented control: aria-checked on the chosen button.
function _settingsSyncSeg(group, value, disabled) {
    if (!group) return;
    Array.prototype.forEach.call(group.querySelectorAll('[role="radio"]'), function(btn) {
        btn.setAttribute('aria-checked', btn.getAttribute('data-value') === value ? 'true' : 'false');
        btn.disabled = !!disabled;
    });
}

function _settingsBindSeg(group, onPick) {
    if (!group || group._ratspeakSegBound) return;
    group._ratspeakSegBound = true;
    group.addEventListener('click', function(event) {
        var btn = event.target.closest && event.target.closest('[role="radio"]');
        if (!btn || btn.disabled || btn.getAttribute('aria-checked') === 'true') return;
        onPick(btn.getAttribute('data-value'));
    });
    group.addEventListener('keydown', function(event) {
        if (['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown'].indexOf(event.key) === -1) return;
        var buttons = Array.prototype.slice.call(group.querySelectorAll('[role="radio"]:not(:disabled)'));
        var at = buttons.indexOf(document.activeElement);
        if (at === -1) return;
        event.preventDefault();
        var step = event.key === 'ArrowLeft' || event.key === 'ArrowUp' ? -1 : 1;
        var next = buttons[(at + step + buttons.length) % buttons.length];
        next.focus();
        onPick(next.getAttribute('data-value'));
    });
}

function syncActivityIdentityProtectionToggleState() {
    _settingsSyncSwitch(document.getElementById('settings-activity-identity-protection-toggle'),
        _settingsActivityIdentityProtectionEnabled, _settingsActivityIdentityProtectionBusy);
}

function adoptActivityIdentityProtectionFromBackend(enabled) {
    _settingsActivityIdentityProtectionEnabled = enabled !== false;
    syncActivityIdentityProtectionToggleState();
    if (RS.activityIdentityProtection && typeof RS.activityIdentityProtection.set === 'function') {
        RS.activityIdentityProtection.set(_settingsActivityIdentityProtectionEnabled);
    }
}

function saveActivityIdentityProtectionEnabled(enabled) {
    if (_settingsActivityIdentityProtectionBusy) return;
    var previous = _settingsActivityIdentityProtectionEnabled;
    _settingsActivityIdentityProtectionEnabled = !!enabled;
    _settingsActivityIdentityProtectionBusy = true;
    syncActivityIdentityProtectionToggleState();
    if (RS.activityIdentityProtection && typeof RS.activityIdentityProtection.set === 'function') {
        RS.activityIdentityProtection.set(_settingsActivityIdentityProtectionEnabled);
    }
    RS.invoke('set_activity_identity_protection', { enabled: _settingsActivityIdentityProtectionEnabled })
        .then(function(result) {
            adoptActivityIdentityProtectionFromBackend(
                result && result.enabled !== undefined ? result.enabled : enabled
            );
        })
        .catch(function(error) {
            adoptActivityIdentityProtectionFromBackend(previous);
            if (typeof showToast === 'function') {
                showToast((error && error.message) || 'Could not update Activity privacy', 'toast-error', 4000);
            }
        })
        .then(function() {
            _settingsActivityIdentityProtectionBusy = false;
            syncActivityIdentityProtectionToggleState();
        });
}

function initActivityIdentityProtectionToggle() {
    var toggle = document.getElementById('settings-activity-identity-protection-toggle');
    if (!toggle) return;
    syncActivityIdentityProtectionToggleState();
    if (_settingsActivityIdentityProtectionBound) return;
    _settingsActivityIdentityProtectionBound = true;
    toggle.addEventListener('change', function() {
        saveActivityIdentityProtectionEnabled(!!toggle.checked);
    });
}

// iPhone and iPad: whether the key that opens this device's data has a copy in iCloud Keychain.
var _settingsKeySync = null;
var _settingsKeySyncBusy = false;

function paintKeySync() {
    ['settings-key-sync-heading', 'settings-key-sync'].forEach(function(id) {
        document.getElementById(id).hidden = _settingsKeySync === null;
    });
    _settingsSyncSwitch(document.getElementById('settings-key-sync-toggle'), _settingsKeySync === true, _settingsKeySyncBusy);
}

function adoptKeySync(reply) {
    _settingsKeySync = reply && typeof reply.enabled === 'boolean' ? reply.enabled : null;
    paintKeySync();
}

function setKeySync(enabled) {
    if (_settingsKeySyncBusy) return Promise.resolve();
    _settingsKeySyncBusy = true;
    var before = _settingsKeySync;
    _settingsKeySync = enabled;
    paintKeySync();
    return RS.invoke('set_key_sync', { enabled: enabled }).then(adoptKeySync, function(error) {
        _settingsKeySync = before;
        showToast((error && error.message) || 'Could not change iCloud Keychain', 'toast-error', 5000);
    }).then(function() {
        _settingsKeySyncBusy = false;
        paintKeySync();
    });
}

// Without the copy a new iPhone needs the phrase or a backup, so an unsaved one is offered first.
function confirmKeySyncOff() {
    var active = typeof activeIdentity === 'function' ? activeIdentity() : null;
    var unsaved = RS.recoveryPhrase.unsaved(active);
    var phrase = unsaved && active.has_mnemonic === true;
    var built = RS.kit.dialog({
        title: 'Keep the key off iCloud?',
        body: '<p>If you replace this iPhone, only your recovery phrase or a backup file will open your data.' +
            (unsaved ? ' You haven’t saved either yet.' : '') + '</p>',
        foot: unsaved
            ? '<button type="button" class="ui-btn ui-btn--primary" data-key-sync="save">' + (phrase ? 'Save recovery phrase' : 'Save a backup') + '</button>' +
                '<button type="button" class="ui-btn ui-btn--quiet" data-key-sync="off">Turn off anyway</button>'
            : '<button type="button" class="ui-btn ui-btn--primary" data-key-sync="off">Turn off</button>',
        onClose: paintKeySync
    });
    built.dialog.addEventListener('click', function(event) {
        var button = event.target.closest('[data-key-sync]');
        if (!button) return;
        built.close(null);
        if (button.getAttribute('data-key-sync') === 'off') setKeySync(false);
        else if (phrase) RS.recoveryPhrase.view(active);
        else exportIdentityBackup(active.hash);
    });
}

function initKeySync() {
    var toggle = document.getElementById('settings-key-sync-toggle');
    if (!toggle || !isIOS()) return;
    toggle.addEventListener('change', function() {
        if (toggle.checked) setKeySync(true);
        else {
            toggle.checked = true;
            confirmKeySyncOff();
        }
    });
    RS.invoke('api_key_sync').then(adoptKeySync, function() {});
}

// Turn off: the network stops for every app, and on the desktop this app closes
// with it (nav.js's confirmTurnOff). Android stops its network service. With
// the network already off, the desktop row closes the app, as the tray's does.
function turnOffStopped() {
    return typeof hostState !== 'undefined' && hostState.state === 'absent';
}

function syncTurnOffAction() {
    var desktop = !!window.__RATSPEAK_DESKTOP__;
    var stopped = turnOffStopped();
    var available = desktop || (isAndroid() && !stopped);
    document.querySelectorAll('[data-settings-action="turn-off"]').forEach(function(button) {
        var row = button.closest('.settings-turn-off-group') || button;
        row.hidden = !available;
        var label = button.querySelector('[data-turn-off-label]');
        var desc = button.querySelector('[data-turn-off-desc]');
        if (label) label.textContent = stopped ? 'Close Ratspeak Core' : 'Turn off Ratspeak Core';
        if (desc) desc.textContent = stopped ? 'The network is already off' : 'Stops the network for every app';
    });
    return available;
}

function initTurnOffAction() {
    syncTurnOffAction();
    var platform = !!window.__RATSPEAK_DESKTOP__ || isAndroid();
    document.querySelectorAll('[data-settings-action="turn-off"]').forEach(function(button) {
        if (!platform || button._turnOffBound) return;
        button._turnOffBound = true;
        button.addEventListener('click', function() {
            if (typeof confirmTurnOff === 'function') confirmTurnOff();
        });
    });
}

function readDeveloperModePreference() {
    try {
        return window.localStorage.getItem(_settingsDeveloperModeStorageKey) === 'true';
    } catch (e) {
        return false;
    }
}

function persistDeveloperModePreference(enabled) {
    try {
        window.localStorage.setItem(_settingsDeveloperModeStorageKey, enabled ? 'true' : 'false');
    } catch (e) {}
}

function notifyDeveloperModeChanged() {
    window.dispatchEvent(new CustomEvent('ratspeak-developer-mode-changed', {
        detail: { enabled: _settingsDeveloperModeEnabled }
    }));
}

function setDeveloperModeEnabled(enabled) {
    _settingsDeveloperModeEnabled = !!enabled;
    persistDeveloperModePreference(_settingsDeveloperModeEnabled);
    syncDeveloperModeToggleState();
    notifyDeveloperModeChanged();
    // SQLite is the durable store; localStorage is only a boot-time cache
    // (WKWebView drops custom-scheme localStorage on macOS/iOS).
    RS.invoke('set_developer_mode', { enabled: _settingsDeveloperModeEnabled }).catch(function() {});
}

// Backend value wins over the localStorage cache at boot; no write-back.
function adoptDeveloperModeFromBackend(enabled) {
    enabled = !!enabled;
    if (enabled === _settingsDeveloperModeEnabled) return;
    _settingsDeveloperModeEnabled = enabled;
    persistDeveloperModePreference(enabled);
    syncDeveloperModeToggleState();
    notifyDeveloperModeChanged();
}

window.ratspeakDeveloperModeEnabled = function() {
    return !!_settingsDeveloperModeEnabled;
};

function syncDeveloperModeToggleState() {
    var toggle = document.getElementById('settings-developer-mode-toggle');
    if (toggle) toggle.checked = _settingsDeveloperModeEnabled;
}

function initDeveloperModeToggle() {
    var toggle = document.getElementById('settings-developer-mode-toggle');
    if (!toggle) return;
    syncDeveloperModeToggleState();
    if (_settingsDeveloperModeBound) return;
    _settingsDeveloperModeBound = true;
    toggle.addEventListener('change', function() {
        setDeveloperModeEnabled(!!toggle.checked);
    });
}

var _settingsWindowDecorationsBound = false;
var _settingsWindowDecorationsMode = 'auto';

// Linux desktop only: GTK is the only backend that draws its own title bar
// (tao WlHeader on Wayland); macOS/Windows decorations are native.
function windowDecorationsRowApplies() {
    return !!window.__RATSPEAK_DESKTOP__ && /linux/i.test(navigator.userAgent);
}

// The Window group shows where its row applies.
function syncSettingsWindowBlock() {
    var block = document.getElementById('settings-window-block');
    if (!block) return;
    var decorations = windowDecorationsRowApplies();
    var notice = document.getElementById('settings-window-decorations-notice');
    if (notice) notice.hidden = !decorations;
    block.hidden = !decorations;
}

function syncWindowDecorationsToggleState() {
    _settingsSyncSeg(document.getElementById('settings-window-decorations-seg'), _settingsWindowDecorationsMode);
}

function setWindowDecorationsMode(mode) {
    if (['auto', 'on', 'off'].indexOf(mode) === -1) return;
    _settingsWindowDecorationsMode = mode;
    syncWindowDecorationsToggleState();
    RS.invoke('set_window_decorations', { mode: mode }).then(function(result) {
        if (result && result.restart_required) {
            showToast('Restart Ratspeak Core to apply the title bar change', 'toast-info', 4000);
        }
    }).catch(function() {
        showToast('Could not update window decorations', 'toast-error', 4000);
    });
}

function adoptWindowDecorationsFromBackend(mode) {
    if (['auto', 'on', 'off'].indexOf(mode) === -1) mode = 'auto';
    if (mode === _settingsWindowDecorationsMode) return;
    _settingsWindowDecorationsMode = mode;
    syncWindowDecorationsToggleState();
}

function initWindowDecorationsToggle() {
    var row = document.getElementById('settings-window-decorations-row');
    syncSettingsWindowBlock();
    if (!row || !windowDecorationsRowApplies()) return;
    row.hidden = false;
    syncWindowDecorationsToggleState();
    if (_settingsWindowDecorationsBound) return;
    _settingsWindowDecorationsBound = true;
    _settingsBindSeg(document.getElementById('settings-window-decorations-seg'), setWindowDecorationsMode);
}

// Startup shows only where one of its rows applies.
function syncSettingsStartupBlock() {
    var block = document.getElementById('settings-startup-block');
    if (!block) return;
    block.hidden = !block.querySelector('.ui-group > .ui-prop:not([hidden])');
}

// Developer › Diagnostic log: the host's own file log, switched at run time.
var _settingsDiagnosticLogBound = false;
var _settingsDiagnosticLogBusy = false;
var _settingsDiagnosticLogEnabled = false;

function syncDiagnosticLogToggleState() {
    _settingsSyncSwitch(document.getElementById('settings-diagnostic-log-toggle'),
        _settingsDiagnosticLogEnabled, _settingsDiagnosticLogBusy);
}

// The host reports whether it keeps a log at all; the row shows only if so.
function adoptDiagnosticLog(state) {
    var row = document.getElementById('settings-diagnostic-log-row');
    var available = !!(state && state.available);
    if (row) row.hidden = !available;
    _settingsDiagnosticLogEnabled = available && state.enabled === true;
    syncDiagnosticLogToggleState();
}

function saveDiagnosticLogEnabled(enabled) {
    if (_settingsDiagnosticLogBusy) return;
    var previous = _settingsDiagnosticLogEnabled;
    _settingsDiagnosticLogEnabled = !!enabled;
    _settingsDiagnosticLogBusy = true;
    syncDiagnosticLogToggleState();
    RS.invoke('set_diagnostic_log', { enabled: !!enabled })
        .then(adoptDiagnosticLog)
        .catch(function(error) {
            _settingsDiagnosticLogEnabled = previous;
            showToast((error && error.message) || 'Could not change the diagnostic log', 'toast-error', 4000);
        })
        .then(function() {
            _settingsDiagnosticLogBusy = false;
            syncDiagnosticLogToggleState();
        });
}

function diagnosticLogFileName(now) {
    function pad(value) { return (value < 10 ? '0' : '') + value; }
    return 'ratspeak-logs-' + now.getFullYear() + '-' + pad(now.getMonth() + 1) + '-' +
        pad(now.getDate()) + '-' + pad(now.getHours()) + pad(now.getMinutes()) + '.txt';
}

// Each process's log folder, as a bug report names it.
var DIAGNOSTIC_LOG_PROCESSES = {
    host: 'Ratspeak Core Host',
    network: 'Ratspeak Core',
    messenger: 'Ratspeak',
    tui: 'Ratspeak in the terminal',
    'core-tui': 'Ratspeak Core in the terminal'
};

// One bug report: every Ratspeak process's log on this device, the host's first.
function diagnosticBundleText(bundle) {
    var parts = bundle && Array.isArray(bundle.parts) ? bundle.parts : [];
    return parts.filter(function(part) {
        return part && typeof part.text === 'string' && part.text;
    }).map(function(part) {
        var name = DIAGNOSTIC_LOG_PROCESSES[part.process] || String(part.process || 'Other');
        return '== ' + name + ' ==\n' + part.text.replace(/\n?$/, '\n');
    }).join('\n');
}

function saveDiagnosticBundle() {
    return RS.invoke('api_diagnostic_bundle').then(function(bundle) {
        var text = diagnosticBundleText(bundle);
        if (!text) {
            showToast('No logs to save yet', 'toast-info', 3000);
            return;
        }
        return saveBytesToUserFile(new TextEncoder().encode(text), diagnosticLogFileName(new Date()), 'text/plain');
    }).catch(function(error) {
        showToast((error && error.message) || 'Could not save the logs', 'toast-error', 4000);
    });
}

function showDiagnosticLog() {
    return RS.invoke('api_diagnostic_log_tail').then(function(tail) {
        var text = tail && typeof tail.text === 'string' ? tail.text : '';
        var built = _rsBuildSheet({ title: 'Diagnostic log', size: 'lg', sheetClass: 'diagnostic-log-sheet' });

        var content = document.createElement(text ? 'pre' : 'p');
        content.className = text ? 'diagnostic-log-text' : 'rs-dialog-message';
        content.textContent = text || (_settingsDiagnosticLogEnabled
            ? 'Nothing recorded yet. Reproduce the problem, then look again.'
            : 'The log is empty. Turn it on, reproduce the problem, then look again.');
        built.body.appendChild(content);

        function action(label, run, primary) {
            var button = document.createElement('button');
            button.type = 'button';
            button.className = 'ui-btn' + (primary ? ' ui-btn--primary' : '');
            button.textContent = label;
            button.addEventListener('click', run);
            built.footer.appendChild(button);
            return button;
        }
        if (text) {
            action('Copy', function() {
                RS.copyText(text).then(function(copied) {
                    showToast(copied ? 'Log copied' : 'Could not copy the log',
                        copied ? 'toast-success' : 'toast-error', 3000);
                });
            });
        }
        // Saves Ratspeak's and the terminal apps' logs beside this one, for one bug report.
        action('Save…', saveDiagnosticBundle);
        var close = action('Close', function() { built.dismiss(null); }, true);
        built.present();
        // The newest lines are at the end.
        built.body.scrollTop = built.body.scrollHeight;
        close.focus();
    }).catch(function(error) {
        showToast((error && error.message) || 'Could not read the diagnostic log', 'toast-error', 4000);
    });
}

function initDiagnosticLogToggle() {
    var toggle = document.getElementById('settings-diagnostic-log-toggle');
    var view = document.getElementById('settings-diagnostic-log-view');
    if (!toggle || !view) return;
    RS.invoke('api_diagnostic_log').then(adoptDiagnosticLog).catch(function() {});
    if (_settingsDiagnosticLogBound) return;
    _settingsDiagnosticLogBound = true;
    toggle.addEventListener('change', function() {
        saveDiagnosticLogEnabled(!!toggle.checked);
    });
    view.addEventListener('click', showDiagnosticLog);
}

var LOGIN_ITEM_STATES = ['on', 'off', 'approval', 'move', 'unsupported'];
var _settingsLoginItem = 'unsupported';
var _settingsLoginItemStart = 'login';
var _settingsLoginItemBusy = false;
var _settingsLoginItemBound = false;

// The app's own shell answers from launchd, the Run key, an autostart entry
// or, on Android (`start: boot`), the network service's start at boot;
// `approval` and `move` are the cases the switch cannot change here.
function loginItemModel(state, start) {
    var known = LOGIN_ITEM_STATES.indexOf(state) !== -1 ? state : 'unsupported';
    var boot = start === 'boot';
    var description = boot
        ? 'Starts the network when your phone starts and is unlocked, so messages arrive without opening an app. If you stop it, it stays stopped.'
        : 'Starts the network when you sign in, so messages arrive without opening an app.';
    if (known === 'approval') {
        description = 'Turned off in System Settings. Allow Ratspeak Core in Login Items to start it at login.';
    } else if (known === 'move') {
        description = 'Move Ratspeak Core to your Applications folder to start it at login.';
    }
    return {
        hidden: known === 'unsupported',
        checked: known === 'on',
        locked: known === 'approval' || known === 'move',
        openSettings: known === 'approval',
        label: boot ? 'Start when the phone starts' : 'Start at login',
        description: description
    };
}

function renderLoginItem() {
    var model = loginItemModel(_settingsLoginItem, _settingsLoginItemStart);
    var row = document.getElementById('settings-row-login-item');
    var label = document.getElementById('settings-login-item-label');
    var toggle = document.getElementById('settings-login-item-toggle');
    var desc = document.getElementById('settings-login-item-desc');
    var open = document.getElementById('settings-login-item-open');
    if (row) row.hidden = model.hidden;
    if (label) label.textContent = model.label;
    _settingsSyncSwitch(toggle, model.checked, _settingsLoginItemBusy, model.locked);
    if (desc) desc.textContent = model.description;
    if (open) open.hidden = !model.openSettings;
    syncSettingsStartupBlock();
}

function adoptLoginItem(reply) {
    _settingsLoginItem = reply && typeof reply.state === 'string' ? reply.state : 'unsupported';
    _settingsLoginItemStart = reply && reply.start === 'boot' ? 'boot' : 'login';
    renderLoginItem();
}

function refreshLoginItem() {
    if (_settingsLoginItemBusy) return Promise.resolve();
    return RS.invoke('login_item_state').then(adoptLoginItem).catch(function() {});
}

// Switching hands the running service to launchd or back, so the page
// reloads once it returns, as after a restart.
function saveLoginItem(enabled) {
    if (_settingsLoginItemBusy) return Promise.resolve();
    var previous = _settingsLoginItem;
    _settingsLoginItem = enabled ? 'on' : 'off';
    _settingsLoginItemBusy = true;
    renderLoginItem();
    return RS.invoke('set_login_item', { enabled: !!enabled }).then(adoptLoginItem, function(error) {
        _settingsLoginItem = previous;
        showToast((error && error.message) || 'Could not change ' + loginItemModel(previous, _settingsLoginItemStart).label, 'toast-error', 4000);
        return RS.invoke('login_item_state').then(adoptLoginItem).catch(function() {});
    }).then(function() {
        _settingsLoginItemBusy = false;
        renderLoginItem();
    });
}

function initLoginItemToggle() {
    var toggle = document.getElementById('settings-login-item-toggle');
    var open = document.getElementById('settings-login-item-open');
    if (!toggle || !open) return;
    refreshLoginItem();
    if (_settingsLoginItemBound) return;
    _settingsLoginItemBound = true;
    toggle.addEventListener('change', function() {
        saveLoginItem(toggle.checked);
    });
    open.addEventListener('click', function() {
        RS.invoke('open_login_items').catch(function(error) {
            showToast((error && error.message) || 'Could not open Login Items', 'toast-error', 4000);
        });
    });
    // System Settings may have changed it while this window was in the background.
    window.addEventListener('focus', refreshLoginItem);
}

var _settingsCloseStopsNetwork = false;
var _settingsCloseBehaviorBusy = false;
var _settingsCloseBehaviorBound = false;

function syncCloseBehaviorToggle() {
    _settingsSyncSwitch(document.getElementById('settings-close-behavior-toggle'),
        _settingsCloseStopsNetwork, _settingsCloseBehaviorBusy);
}

// Only the desktop shell answers; elsewhere the row stays hidden.
function adoptCloseBehavior(reply) {
    var row = document.getElementById('settings-row-close-behavior');
    if (row) row.hidden = false;
    _settingsCloseStopsNetwork = !!(reply && reply.stops_network === true);
    syncCloseBehaviorToggle();
    syncSettingsStartupBlock();
}

function saveCloseBehavior(stopsNetwork) {
    if (_settingsCloseBehaviorBusy) return Promise.resolve();
    var previous = _settingsCloseStopsNetwork;
    _settingsCloseStopsNetwork = !!stopsNetwork;
    _settingsCloseBehaviorBusy = true;
    syncCloseBehaviorToggle();
    return RS.invoke('set_close_behavior', { stopsNetwork: !!stopsNetwork }).then(adoptCloseBehavior, function(error) {
        _settingsCloseStopsNetwork = previous;
        showToast((error && error.message) || 'Could not change Stop on close', 'toast-error', 4000);
    }).then(function() {
        _settingsCloseBehaviorBusy = false;
        syncCloseBehaviorToggle();
    });
}

// Each system's one place for a window-less Ratspeak Core; Linux may have no tray.
function closeBehaviorDescription(userAgent) {
    var ua = userAgent || '';
    var lead = 'Closing this window stops the network for every app. ';
    if (/Mac OS X|Macintosh/.test(ua)) return lead + 'When off, it stays in the menu bar.';
    if (/Windows/.test(ua)) return lead + 'When off, it stays in the notification area.';
    return lead + 'When off, it keeps running after you close the window.';
}

function initCloseBehaviorToggle() {
    var toggle = document.getElementById('settings-close-behavior-toggle');
    if (!toggle) return;
    var desc = document.getElementById('settings-close-behavior-desc');
    if (desc) desc.textContent = closeBehaviorDescription(navigator.userAgent);
    RS.invoke('close_behavior').then(adoptCloseBehavior).catch(function() {});
    if (_settingsCloseBehaviorBound) return;
    _settingsCloseBehaviorBound = true;
    toggle.addEventListener('change', function() {
        saveCloseBehavior(toggle.checked);
    });
}

// About: the version, and one update row. By default the row says when Ratspeak
// last checked; after a check it shows only the result until About is left.
var _settingsUpdateState = 'idle';
var _settingsUpdateRelease = null;
var _settingsUpdateReason = '';
var _settingsLastChecked = 0;

function renderSettingsVersion() {
    var versionEl = document.getElementById('settings-about-version');
    if (_settingsVersionLabel) {
        if (versionEl) versionEl.textContent = _settingsVersionLine;
        renderSettingsUpdateRow();
        return;
    }
    renderSettingsUpdateRow();
    // Each app reports its own version; the host adds the releases its stack follows.
    Promise.all([
        RS.invoke('app_info'),
        RS.invoke('api_version').catch(function() { return null; })
    ]).then(function(replies) {
        var data = replies[0] || {};
        var host = replies[1] || {};
        var name = data.name || 'Ratspeak Core';
        var version = data.version || '';
        if (!version) return;
        _settingsVersionValue = version;
        _settingsVersionLabel = name + ' ' + version;
        _settingsVersionLine = ['Version ' + version, host.reticulum ? 'Reticulum ' + host.reticulum : '', host.lxmf ? 'LXMF ' + host.lxmf : '']
            .filter(Boolean).join(' · ');
        if (versionEl) versionEl.textContent = _settingsVersionLine;
        renderSettingsUpdateRow();
    }).catch(function() {});
}

function _settingsLastCheckedText() {
    if (!_settingsLastChecked) return 'Last checked: never';
    var full = RS.kit && RS.kit.time ? RS.kit.time.full(_settingsLastChecked) : new Date(_settingsLastChecked * 1000).toLocaleString();
    return 'Last checked: ' + full;
}

// Only computers check: phones and tablets update from their store, or by hand from a download.
function _settingsUpdatesOffered() {
    return !((typeof isIOS === 'function' && isIOS()) || (typeof isAndroid === 'function' && isAndroid()));
}

function renderSettingsUpdateRow() {
    var label = document.getElementById('settings-update-label');
    var btn = document.getElementById('settings-update-btn');
    if (!label || !btn) return;
    var row = document.getElementById('settings-update-row');
    var group = row && row.closest ? row.closest('.ui-group') : null;
    if (group) group.hidden = !_settingsUpdatesOffered();
    if (!_settingsUpdatesOffered()) return;
    var state = _settingsUpdateState;
    btn.hidden = state === 'current';
    btn.disabled = state === 'checking';
    btn.removeAttribute('aria-busy');
    btn.className = 'ui-btn ui-btn--sm' + (state === 'update' ? ' ui-btn--primary' : '');
    label.title = state === 'failed' ? _settingsUpdateReason : '';
    var desc = document.getElementById('settings-update-desc');
    if (desc) {
        desc.textContent = state === 'failed' ? _settingsUpdateReason : '';
        desc.hidden = state !== 'failed';
    }
    if (state === 'current') {
        label.textContent = 'You’re up to date.';
    } else if (state === 'update' && _settingsUpdateRelease) {
        label.textContent = 'Version ' + _settingsUpdateRelease.version + ' is available';
        btn.textContent = 'Update';
    } else if (state === 'failed') {
        label.textContent = 'Couldn’t check for updates';
        btn.textContent = 'Try again';
    } else {
        label.textContent = _settingsLastCheckedText();
        if (state === 'checking') {
            btn.setAttribute('aria-busy', 'true');
            btn.innerHTML = '<span class="ui-spin" aria-hidden="true"></span>Checking…';
        } else {
            btn.textContent = 'Check for updates';
        }
    }
}

function _settingsSetUpdateState(state) {
    _settingsUpdateState = state;
    _settingsUpdateCheckInFlight = state === 'checking';
    renderSettingsUpdateRow();
}

// Leaving About forgets the last result; coming back shows when it last checked.
function _settingsResetUpdateRow() {
    if (_settingsUpdateState === 'checking') return;
    _settingsUpdateRelease = null;
    _settingsSetUpdateState('idle');
}

var SETTINGS_UPDATE_CHECKED_KEY = 'ratspeak_core_update_last_checked';

function _settingsReadLastChecked() {
    try { return Number(localStorage.getItem(SETTINGS_UPDATE_CHECKED_KEY)) || 0; } catch (_) { return 0; }
}

function _settingsRecordUpdateCheck() {
    _settingsLastChecked = Math.floor(Date.now() / 1000);
    try { localStorage.setItem(SETTINGS_UPDATE_CHECKED_KEY, String(_settingsLastChecked)); } catch (_) {}
}

_settingsLastChecked = _settingsReadLastChecked();

(function() {
    var btn = document.getElementById('settings-update-btn');
    if (!btn) return;
    btn.addEventListener('click', function() {
        if (_settingsUpdateState === 'update' && _settingsUpdateRelease) {
            _settingsShowUpdateAvailable(_settingsUpdateRelease, _settingsNormalizeVersion(_settingsVersionValue));
            return;
        }
        promptRatspeakUpdateCheck(_settingsVersionValue);
    });
})();

function _settingsNormalizeVersion(version) {
    return String(version || '')
        .trim()
        .replace(/^ratspeak\s+/i, '')
        .replace(/^v/i, '')
        .split(/[+\s]/)[0];
}

// A trailing letter is the legacy patch suffix (1.0.34a > 1.0.34); a hyphen starts a pre-release.
function _settingsVersionParts(version) {
    var normalized = _settingsNormalizeVersion(version);
    var dash = normalized.indexOf('-');
    var core = dash < 0 ? normalized : normalized.slice(0, dash);
    return {
        core: core.split('.').map(function(part) {
            var match = String(part || '').match(/^(\d+)([a-z]*)/i);
            return {
                number: match ? parseInt(match[1], 10) : 0,
                suffix: match ? _settingsVersionSuffixRank(match[2]) : 0
            };
        }),
        pre: dash < 0 ? [] : normalized.slice(dash + 1).split('.')
    };
}

function _settingsVersionSuffixRank(suffix) {
    suffix = String(suffix || '').toLowerCase();
    var rank = 0;
    for (var i = 0; i < suffix.length; i++) {
        var code = suffix.charCodeAt(i);
        if (code < 97 || code > 122) continue;
        rank = (rank * 27) + (code - 96);
    }
    return rank;
}

// SemVer 2.0.0 precedence, except digit runs inside an identifier also compare numerically (rc2 < rc10).
function _settingsComparePrerelease(a, b) {
    if (!a.length || !b.length) return a.length === b.length ? 0 : (a.length ? -1 : 1);
    for (var i = 0; i < Math.max(a.length, b.length); i++) {
        if (i >= a.length) return -1;
        if (i >= b.length) return 1;
        var x = a[i].match(/\d+|\D+/g) || [];
        var y = b[i].match(/\d+|\D+/g) || [];
        for (var j = 0; j < Math.max(x.length, y.length); j++) {
            if (j >= x.length) return -1;
            if (j >= y.length) return 1;
            var xn = /^\d/.test(x[j]);
            var yn = /^\d/.test(y[j]);
            if (xn !== yn) return xn ? -1 : 1;
            var xv = xn ? parseInt(x[j], 10) : x[j];
            var yv = yn ? parseInt(y[j], 10) : y[j];
            if (xv > yv) return 1;
            if (xv < yv) return -1;
        }
    }
    return 0;
}

function _settingsCompareVersions(left, right) {
    var a = _settingsVersionParts(left);
    var b = _settingsVersionParts(right);
    var len = Math.max(a.core.length, b.core.length, 3);
    for (var i = 0; i < len; i++) {
        var av = a.core[i] || { number: 0, suffix: 0 };
        var bv = b.core[i] || { number: 0, suffix: 0 };
        if (av.number > bv.number) return 1;
        if (av.number < bv.number) return -1;
        if (av.suffix > bv.suffix) return 1;
        if (av.suffix < bv.suffix) return -1;
    }
    return _settingsComparePrerelease(a.pre, b.pre);
}

// The busy state disables (and so blurs) the button, so dialogs can't restore focus to it themselves.
function _settingsFocusUpdateButton() {
    if (RS.ui && typeof RS.ui.prefersKeyboardFocus === 'function' && !RS.ui.prefersKeyboardFocus()) return;
    var btn = document.getElementById('settings-update-btn');
    if (btn && !btn.disabled && !btn.hidden) btn.focus();
}

function _settingsUpdateError(kind, status) {
    var error = new Error(kind === 'http' ? 'GitHub returned ' + status : 'Unexpected release response');
    error.kind = kind;
    error.status = status;
    return error;
}

function _settingsLatestRelease(signal) {
    return fetch(RATSPEAK_RELEASE_LATEST_URL, {
        method: 'GET',
        cache: 'no-store',
        signal: signal,
        headers: {
            'Accept': 'application/vnd.github+json'
        }
    }).then(function(resp) {
        if (!resp.ok) throw _settingsUpdateError('http', resp.status);
        return resp.json().catch(function() { throw _settingsUpdateError('bad-response'); });
    }).then(function(data) {
        var tagged = data && typeof data === 'object' && typeof data.tag_name === 'string'
            ? RATSPEAK_CORE_TAG_RE.exec(data.tag_name) : null;
        if (!tagged) throw _settingsUpdateError('bad-response');
        return {
            version: _settingsNormalizeVersion(tagged[1]),
            tag: data.tag_name,
            publishedAt: data && typeof data.published_at === 'string' ? data.published_at : '',
            body: data && typeof data.body === 'string' ? data.body : '',
        };
    });
}

// Release notes arrive as Markdown; drop a leading heading that only repeats the version.
function _settingsReleaseNotesBody(body, latestVersion) {
    var text = String(body || '').replace(/\r\n?/g, '\n');
    var lines = text.split('\n');
    var i = 0;
    while (i < lines.length && !lines[i].trim()) i++;
    var heading = i < lines.length ? /^#{1,6}[ \t]+(.+?)[ \t#]*$/.exec(lines[i]) : null;
    if (heading && _settingsNormalizeVersion(heading[1]) === latestVersion) {
        i++;
        while (i < lines.length && !lines[i].trim()) i++;
        text = lines.slice(i).join('\n');
    }
    return text.trim();
}

function _settingsReleaseUrl(tag) {
    return RATSPEAK_RELEASE_TAG_RE.test(tag || '')
        ? RATSPEAK_RELEASES_URL + '/tag/' + encodeURIComponent(tag)
        : RATSPEAK_RELEASES_URL;
}

function _settingsElement(tag, className, text) {
    var el = document.createElement(tag);
    if (className) el.className = className;
    if (text != null) el.textContent = text;
    return el;
}

// The notes are untrusted remote text: they reach the page only through the
// escaping Markdown renderer, and their links get the leaving-app warning.
function _settingsRenderReleaseNotes(notes, body) {
    if (!body) {
        notes.appendChild(_settingsElement('p', 'rs-update-notes-empty', 'No release notes for this version.'));
        return;
    }
    if (!(window.RS && RS.markdown)) {
        notes.classList.add('rs-release-notes-plain');
        notes.textContent = body;
        return;
    }
    var html = RS.markdown.render(body, { links: typeof _messageLinkRanges === 'function' ? _messageLinkRanges : null });
    if (html == null) {
        notes.appendChild(_settingsElement('p', 'rs-update-notes-empty',
            'These notes are too long to show here. View on GitHub opens them.'));
        return;
    }
    notes.innerHTML = html;
    notes.querySelectorAll('.md-spoiler').forEach(function(spoiler) {
        if (typeof _revealMessageSpoiler === 'function') _revealMessageSpoiler(spoiler, true);
    });
    notes.addEventListener('click', function(e) {
        var link = e.target.closest('.rs-message-link[data-url]');
        if (link) {
            e.preventDefault();
            e.stopPropagation();
            if (typeof _confirmExternalLink === 'function') _confirmExternalLink(link.getAttribute('data-url'), link);
            return;
        }
        var copy = e.target.closest('.md-code-copy');
        if (!copy) return;
        e.preventDefault();
        var pre = copy.closest('.md-codeblock') && copy.closest('.md-codeblock').querySelector('.md-pre');
        Promise.resolve(RS.copyText(pre ? pre.textContent : '')).then(function() {
            showToast('Code copied', 'toast-success', 1800);
        }).catch(function() {
            showToast('Could not copy', 'toast-error', 1800);
        });
    });
    notes.addEventListener('mousedown', function(e) {
        if (e.button === 1 && e.target.closest('.rs-message-link')) e.preventDefault();
    });
    notes.addEventListener('auxclick', function(e) {
        var link = e.button === 1 && e.target.closest('.rs-message-link[data-url]');
        if (!link) return;
        e.preventDefault();
        if (typeof _confirmExternalLink === 'function') _confirmExternalLink(link.getAttribute('data-url'), link);
    });
}

function _settingsShowUpdateAvailable(release, currentVersion) {
    return new Promise(function(resolve) {
        var observer = null;
        var built = _rsBuildSheet({
            title: 'Update available',
            ariaLabel: 'Update available',
            size: 'md',
            sheetClass: 'rs-update-sheet',
            nativeBackValue: null,
        }, function() {
            if (observer) observer.disconnect();
            _settingsFocusUpdateButton();
            resolve();
        });
        built.sheet.tabIndex = -1;
        built.overlay.addEventListener('click', function(e) {
            if (e.target === built.overlay) built.dismiss(null);
        });
        built.sheet.setAttribute('aria-describedby', 'rs-update-summary');

        var summary = _settingsElement('div', 'rs-update-summary');
        summary.id = 'rs-update-summary';
        summary.tabIndex = -1;
        summary.appendChild(_settingsElement('div', 'rs-update-version', 'Ratspeak Core ' + release.version));
        var meta = _settingsElement('div', 'rs-update-meta');
        var published = release.publishedAt ? new Date(release.publishedAt) : null;
        if (published && !isNaN(published.getTime())) {
            var time = _settingsElement('time', null,
                'Released ' + published.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' }));
            time.setAttribute('datetime', release.publishedAt);
            meta.appendChild(time);
            meta.appendChild(document.createTextNode(' · '));
        }
        meta.appendChild(document.createTextNode("You're on " + currentVersion));
        summary.appendChild(meta);
        built.body.appendChild(summary);

        var section = _settingsElement('section', 'rs-update-notes');
        section.setAttribute('aria-labelledby', 'rs-update-notes-label');
        var label = _settingsElement('h2', 'rs-update-notes-label', "What's new");
        label.id = 'rs-update-notes-label';
        var notes = _settingsElement('div', 'rs-release-notes md');
        section.appendChild(label);
        section.appendChild(notes);
        built.body.appendChild(section);
        _settingsRenderReleaseNotes(notes, _settingsReleaseNotesBody(release.body, release.version));

        // Ratspeak Core doesn't update itself: the website first, its GitHub release second.
        built.footer.appendChild(_settingsElement('p', 'rs-update-footnote',
            "For privacy, Ratspeak Core doesn't update itself. Download opens ratspeak.org; the release is also on GitHub."));
        function openLink(url, failure) {
            RS.openExternalUrl(url).then(function(opened) {
                if (opened) built.dismiss(null);
                else showToast(failure, 'toast-error', 3500);
            }).catch(function() {
                showToast(failure, 'toast-error', 3500);
            });
        }
        var githubBtn = _settingsElement('button', 'rs-dialog-cancel', 'View on GitHub');
        githubBtn.type = 'button';
        githubBtn.addEventListener('click', function() { openLink(_settingsReleaseUrl(release.tag), 'Could not open GitHub'); });
        var getBtn = _settingsElement('button', 'rs-dialog-confirm', 'Download');
        getBtn.type = 'button';
        getBtn.addEventListener('click', function() { openLink(RATSPEAK_DOWNLOAD_URL, 'Could not open ratspeak.org'); });
        built.footer.appendChild(githubBtn);
        built.footer.appendChild(getBtn);

        // The body is the only scroller; it becomes a labelled tab stop only when it scrolls.
        function syncScroller() {
            var body = built.body;
            if (body.scrollHeight > body.clientHeight + 1) {
                body.setAttribute('tabindex', '0');
                body.setAttribute('role', 'region');
                body.setAttribute('aria-label', "What's new in " + release.version);
            } else {
                body.removeAttribute('tabindex');
                body.removeAttribute('role');
                body.removeAttribute('aria-label');
            }
            notes.querySelectorAll('.md-pre').forEach(function(pre) {
                if (typeof _syncCodeBlockFocus === 'function') _syncCodeBlockFocus(pre);
            });
        }

        built.sheet.addEventListener('keydown', function(e) {
            if (e.key === 'Escape') {
                e.stopPropagation();
                built.dismiss(null);
                return;
            }
            if (e.key !== 'Tab') return;
            var focusable = Array.prototype.filter.call(
                built.sheet.querySelectorAll('a[href], button:not(:disabled), [tabindex="0"]'),
                function(el) { return el.offsetParent !== null || el === built.body; }
            );
            if (!focusable.length) return;
            var first = focusable[0];
            var last = focusable[focusable.length - 1];
            if (e.shiftKey && (document.activeElement === first || document.activeElement === summary)) {
                e.preventDefault();
                last.focus();
            } else if (!e.shiftKey && document.activeElement === last) {
                e.preventDefault();
                first.focus();
            }
        });

        RS.gestures.attachDragDismiss(built.sheet, {
            axis: 'y',
            blockIfScrolled: true,
            skipIf: function(e) {
                return !!(e.target.closest('button') || e.target.closest('a') || e.target.closest('.md-pre'));
            },
            parallaxOverlay: built.overlay,
            onCommit: function() { built.dismiss(null); }
        });

        built.present();
        syncScroller();
        if (typeof ResizeObserver === 'function') {
            observer = new ResizeObserver(syncScroller);
            observer.observe(built.body);
            observer.observe(notes);
        }
        summary.focus({ preventScroll: true });
    });
}

function _settingsUpdateFailureReason(err) {
    var website = ' Or download it from ratspeak.org.';
    if (err && err.kind === 'bad-response') return 'GitHub sent an unexpected response. Try again later.' + website;
    if (err && err.kind === 'http' && (err.status === 403 || err.status === 429)) {
        return 'GitHub is limiting requests right now. Try again in a few minutes.' + website;
    }
    return 'Check your internet connection and try again.' + website;
}

function checkRatspeakUpdate(currentVersion) {
    currentVersion = _settingsNormalizeVersion(currentVersion || _settingsVersionValue);
    if (!currentVersion) {
        _settingsUpdateReason = "Ratspeak Core couldn't read its own version. Restart the app and try again.";
        _settingsSetUpdateState('failed');
        return Promise.resolve();
    }

    _settingsSetUpdateState('checking');
    var controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
    var timeoutId = setTimeout(function() {
        if (controller) controller.abort();
    }, 12000);

    return _settingsLatestRelease(controller ? controller.signal : undefined).then(function(release) {
        clearTimeout(timeoutId);
        _settingsRecordUpdateCheck();
        if (release.version && _settingsCompareVersions(release.version, currentVersion) > 0) {
            _settingsUpdateRelease = release;
            _settingsSetUpdateState('update');
        } else {
            // "You're up to date": the row says it in place of a dialog.
            _settingsSetUpdateState('current');
        }
        _settingsFocusUpdateButton();
    }, function(err) {
        clearTimeout(timeoutId);
        window.RS.diag('warn', '[settings] update check failed:', err);
        _settingsUpdateReason = _settingsUpdateFailureReason(err);
        _settingsSetUpdateState('failed');
        _settingsFocusUpdateButton();
    });
}

function promptRatspeakUpdateCheck(currentVersion) {
    if (_settingsUpdateCheckInFlight || !_settingsUpdatesOffered()) return;
    rsConfirm({
        title: 'Check for updates?',
        message: 'Checking for the latest version requires an internet connection and will compare your version with the current available version.',
        confirmText: 'Continue',
        cancelText: 'Cancel'
    }).then(function(ok) {
        if (!ok) return;
        return checkRatspeakUpdate(currentVersion);
    });
}

var SETTINGS_DEFAULT_PANEL_ID = 'panel-settings-service';
var _settingsSectionNavBound = false;
var _settingsSectionResizeBound = false;
var _settingsMobileBackBound = false;
var _settingsMobileDetailActive = false;
var _settingsShownPanelId = '';

function _settingsDetailModeActive() {
    return !!(window.matchMedia && window.matchMedia('(min-width: 769px)').matches);
}

function _settingsMobileModeActive() {
    return !!(window.matchMedia && window.matchMedia('(max-width: 768px)').matches);
}

function _settingsPanelAvailable(panel) {
    return !!(panel && !panel.hidden && panel.style.display !== 'none');
}

function _settingsNavItems() {
    return document.querySelectorAll('#view-settings .settings-nav-item[data-settings-panel]');
}

function _settingsFirstAvailablePanelId() {
    var items = document.querySelectorAll('#settings-section-nav [data-settings-panel]');
    for (var i = 0; i < items.length; i++) {
        var panelId = items[i].dataset.settingsPanel;
        if (_settingsPanelAvailable(document.getElementById(panelId))) return panelId;
    }
    return SETTINGS_DEFAULT_PANEL_ID;
}

function syncSettingsNavVisibility() {
    var activeHidden = false;
    _settingsNavItems().forEach(function(item) {
        var available = _settingsPanelAvailable(document.getElementById(item.dataset.settingsPanel));
        item.hidden = !available;
        if (!available && item.getAttribute('aria-current') === 'page') activeHidden = true;
    });
    if (activeHidden) {
        selectSettingsSection(_settingsFirstAvailablePanelId(), { skipStore: true });
    }
}

function selectSettingsSection(panelId, opts) {
    opts = opts || {};
    var panel = document.getElementById(panelId);
    if (!_settingsPanelAvailable(panel)) {
        panelId = _settingsFirstAvailablePanelId();
        panel = document.getElementById(panelId);
    }
    if (!panel) return;

    var changed = _settingsShownPanelId !== panelId;
    if (changed && panelId === 'panel-settings-about') _settingsResetUpdateRow();
    _settingsShownPanelId = panelId;

    document.querySelectorAll('#view-settings .settings-panel').forEach(function(el) {
        el.classList.toggle('settings-panel-selected', el.id === panelId);
    });

    var activeItem = null;
    document.querySelectorAll('#settings-section-nav [data-settings-panel]').forEach(function(item) {
        var selected = item.dataset.settingsPanel === panelId;
        if (selected) {
            item.setAttribute('aria-current', 'page');
            activeItem = item;
        } else {
            item.removeAttribute('aria-current');
        }
    });

    var head = document.getElementById('settings-head');
    var title = document.getElementById('settings-detail-title');
    var mobileTitle = document.getElementById('settings-mobile-detail-title');
    if (activeItem) {
        var settingsTitle = activeItem.dataset.settingsTitle || activeItem.textContent.trim();
        if (title) title.textContent = settingsTitle;
        if (mobileTitle) mobileTitle.textContent = settingsTitle;
        if (head) head.classList.add('is-bare');
    }

    if (changed) {
        var pane = document.querySelector('#view-settings .settings-detail-pane');
        if (pane) pane.scrollTop = 0;
    }

    if (!opts.skipStore) {
        try { localStorage.setItem('ratspeak_settings_section', panelId); } catch(e) {}
    }

    if (opts.showMobileDetail) _settingsMobileDetailActive = true;
    syncSettingsMobileLayout();
    // The stopped banner names the rows that still work only where they are.
    if (typeof syncSettingsStoppedNote === 'function') syncSettingsStoppedNote();
}

function initSettingsSectionNav() {
    var view = document.getElementById('view-settings');
    if (!view) return;

    if (!_settingsSectionNavBound) {
        _settingsNavItems().forEach(function(item) {
            item.addEventListener('click', function() {
                selectSettingsSection(item.dataset.settingsPanel, { showMobileDetail: _settingsMobileModeActive() });
            });
        });
        _settingsSectionNavBound = true;
    }

    if (!_settingsMobileBackBound) {
        var backBtn = document.getElementById('settings-mobile-back-btn');
        if (backBtn) {
            backBtn.addEventListener('click', showSettingsMobileSectionIndex);
            _settingsMobileBackBound = true;
        }
    }

    // Only width selects the section layout; entering Settings re-syncs it.
    if (!_settingsSectionResizeBound) {
        watchViewLayout('settings', function() {
            var active = document.querySelector('#settings-section-nav [aria-current="page"]');
            selectSettingsSection(active ? active.dataset.settingsPanel : _settingsFirstAvailablePanelId(), { skipStore: true });
        });
        _settingsSectionResizeBound = true;
    }

    syncSettingsNavVisibility();
    var selected = SETTINGS_DEFAULT_PANEL_ID;
    try {
        selected = localStorage.getItem('ratspeak_settings_section') || selected;
    } catch(e) {}
    // Sections that moved land on their new home.
    var moved = {
        'panel-settings-system': 'panel-settings-developer',
        'panel-settings-discovery': 'panel-settings-network',
        'panel-settings-identity': 'panel-settings-service'
    };
    if (moved[selected]) selected = moved[selected];
    selectSettingsSection(selected, { skipStore: true });
    if (_settingsMobileModeActive()) _settingsMobileDetailActive = false;
    syncSettingsMobileLayout();
}

function syncSettingsMobileLayout() {
    var page = document.getElementById('settings-page');
    if (!page) return;
    var mobile = _settingsMobileModeActive();
    var open = mobile && _settingsMobileDetailActive;
    page.classList.toggle('settings-mobile-detail-active', open);
    var detail = page.querySelector('.settings-detail-pane');
    var pane = page.querySelector('.settings-nav-pane');
    if (detail) detail.classList.toggle('is-open', open);
    if (pane) pane.classList.toggle('is-covered', open);
}

function isSettingsMobileDetailActive() {
    return _settingsMobileModeActive() && _settingsMobileDetailActive;
}

function showSettingsMobileSectionIndex(opts) {
    opts = opts || {};
    _settingsMobileDetailActive = false;
    syncSettingsMobileLayout();
    if (_settingsMobileModeActive()) {
        var scroller = document.querySelector('#view-settings .settings-nav-pane .ui-pane-scroll');
        if (scroller) scroller.scrollTop = 0;
        if (opts.restoreFocus !== false) {
            var activeItem = document.querySelector('#view-settings .settings-index [data-settings-panel="' + _settingsShownPanelId + '"]');
            if (activeItem) requestAnimationFrame(function() { activeItem.focus({ preventScroll: true }); });
        }
    }
}

function loadSettingsInterfaces() {
    loadSettingsInterfacesWithRetry(1);
}

// Settings › Network › Relay for other devices reads the transport payload.
function loadSettingsInterfacesWithRetry(retries) {
    RS.invoke('api_hub_interfaces').then(function(ifaces) {
        if (ifaces && ifaces.transport) applyTransportModePayload(ifaces.transport);
    }).catch(function() {
        if (retries > 0) setTimeout(function() { loadSettingsInterfacesWithRetry(retries - 1); }, 2000);
    });
}

// Reusable so it can re-run after enabling (to surface a
// permission-needed / adapter-unavailable probe result instead of a stuck
// "Scanning…") and after a webview reload (to rehydrate the peer rows, which
// otherwise only exist from the per-peer event stream during the session).
window.refreshBlePeerStatus = function() {
    return RS.invoke('api_ble_peer_status').then(function(data) {
        window._blePeerAvailable = !!data.available;
        window._blePeerEnabled = !!data.enabled;
        window._blePeerPaused = !!data.paused;
        if (data.expires_at !== undefined) window._blePeerExpiresAt = data.expires_at;
        if (data.duration !== undefined) window._blePeerDuration = data.duration;
        if (data.state) window._blePeerState = data.state;
        if (typeof data.peer_count === 'number') window._blePeerCount = data.peer_count;
        // Rehydrate connected-peer rows from the snapshot.
        if (data.enabled && Array.isArray(data.peers)) {
            window._blePeers = window._blePeers || {};
            data.peers.forEach(function(p) {
                if (!p || !p.address) return;
                var prior = window._blePeers[p.address] || {};
                window._blePeers[p.address] = {
                    address: p.address,
                    identity_hash: p.identity_hash || prior.identity_hash || '',
                    provisional_identity_hash: '',
                    readiness: 'routable',
                    routable: true,
                    protocol: prior.protocol || 'Ratspeak',
                    rssi: prior.rssi,
                    connected: true,
                    connected_at: prior.connected_at || Date.now(),
                };
            });
            if (typeof _renderConnectionsFromCache === 'function') _renderConnectionsFromCache();
        }
        if (typeof updateBlePeerToggle === 'function') updateBlePeerToggle();
        if (typeof _refreshBlePeerSectionState === 'function') _refreshBlePeerSectionState();
    }).catch(function() {});
};
window.refreshBlePeerStatus();

var PROFILE_STATUS_MAX_BYTES = 50;
var _activeProfileStatus = '';

function profileStatusFromPayload(data) {
    if (!data || typeof data !== 'object') return null;
    if (Object.prototype.hasOwnProperty.call(data, 'status')) {
        return data.status == null ? '' : String(data.status);
    }
    if (Object.prototype.hasOwnProperty.call(data, 'profile_status')) {
        return data.profile_status == null ? '' : String(data.profile_status);
    }
    return null;
}

function profileStatusByteLength(value) {
    value = value || '';
    if (typeof RS !== 'undefined' && RS.text && typeof RS.text.utf8Length === 'function') {
        return RS.text.utf8Length(value);
    }
    if (window.TextEncoder) return new TextEncoder().encode(value).length;
    return new Blob([value]).size;
}

function trimProfileStatusToByteLimit(value, limit) {
    value = String(value || '');
    limit = limit || PROFILE_STATUS_MAX_BYTES;
    if (profileStatusByteLength(value) <= limit) return value;
    if (typeof RS !== 'undefined' && RS.text && typeof RS.text.truncateUtf8 === 'function') {
        return RS.text.truncateUtf8(value, limit);
    }

    var out = '';
    var bytes = 0;
    for (var i = 0; i < value.length;) {
        var code = value.charCodeAt(i);
        var ch = value.charAt(i);
        if (code >= 0xD800 && code <= 0xDBFF && i + 1 < value.length) {
            var next = value.charCodeAt(i + 1);
            if (next >= 0xDC00 && next <= 0xDFFF) {
                ch = value.substring(i, i + 2);
                i += 2;
            } else {
                i++;
            }
        } else {
            i++;
        }
        var chBytes = profileStatusByteLength(ch);
        if (bytes + chBytes > limit) break;
        out += ch;
        bytes += chBytes;
    }
    return out;
}

function resolveActiveProfileStatus(explicitStatus) {
    if (typeof explicitStatus === 'string') return trimProfileStatusToByteLimit(explicitStatus, PROFILE_STATUS_MAX_BYTES);
    if (typeof activeIdentity === 'function') {
        var active = activeIdentity();
        var activeStatus = profileStatusFromPayload(active);
        if (activeStatus !== null) return trimProfileStatusToByteLimit(activeStatus, PROFILE_STATUS_MAX_BYTES);
    }
    if (typeof lxmfIdentity !== 'undefined' && lxmfIdentity) {
        var lxmfStatus = profileStatusFromPayload(lxmfIdentity);
        if (lxmfStatus !== null) return trimProfileStatusToByteLimit(lxmfStatus, PROFILE_STATUS_MAX_BYTES);
    }
    return _activeProfileStatus || '';
}

function setActiveProfileStatus(status) {
    _activeProfileStatus = trimProfileStatusToByteLimit(status || '', PROFILE_STATUS_MAX_BYTES);
    if (typeof activeIdentity === 'function') {
        var active = activeIdentity();
        if (active) active.status = _activeProfileStatus;
    }
    if (typeof lxmfIdentity !== 'undefined' && lxmfIdentity) {
        lxmfIdentity.status = _activeProfileStatus;
    }
}

function syncActiveProfileStatusFromPayload(data) {
    var status = profileStatusFromPayload(data);
    if (status !== null) setActiveProfileStatus(status);
}

// The host sets the active identity's status; a switch since this opened is refused.
function saveIdentityStatus(nextStatus) {
    return RS.invoke('set_identity_status', { status: nextStatus });
}

function openIdentityStatusEditor() {
    if (typeof _rsBuildSheet !== 'function') return;

    var initialStatus = trimProfileStatusToByteLimit(
        String(resolveActiveProfileStatus() || '').trim(),
        PROFILE_STATUS_MAX_BYTES
    );
    var built = _rsBuildSheet({
        title: initialStatus ? 'Edit status' : 'Set status',
        showTitle: false
    }, function() {});

    built.overlay.addEventListener('click', function(e) {
        if (e.target === built.overlay) built.dismiss(null);
    });

    var label = document.createElement('label');
    label.className = 'rs-dialog-field-label';
    label.htmlFor = 'profile-status-input';
    label.textContent = 'Status';

    var textarea = document.createElement('textarea');
    textarea.id = 'profile-status-input';
    textarea.className = 'rs-dialog-input profile-status-input';
    textarea.placeholder = 'Set a status';
    textarea.rows = 3;
    textarea.value = initialStatus;
    disableAutoCorrect(textarea);

    var meta = document.createElement('div');
    meta.className = 'profile-status-editor-meta';
    var counter = document.createElement('span');
    counter.className = 'profile-status-counter';
    meta.appendChild(counter);
    var saveBtn = null;
    var clearStatusBtn = null;
    var isSubmitting = false;

    function updateCounter() {
        var trimmed = trimProfileStatusToByteLimit(textarea.value, PROFILE_STATUS_MAX_BYTES);
        if (trimmed !== textarea.value) textarea.value = trimmed;
        var bytes = profileStatusByteLength(textarea.value);
        counter.textContent = bytes + '/' + PROFILE_STATUS_MAX_BYTES;
        counter.classList.toggle('at-limit', bytes >= PROFILE_STATUS_MAX_BYTES);
        if (saveBtn && !isSubmitting) {
            saveBtn.disabled = textarea.value.trim() === initialStatus;
        }
    }

    textarea.addEventListener('input', updateCounter);
    updateCounter();

    built.body.classList.add('profile-status-editor-body');
    built.body.appendChild(label);
    built.body.appendChild(textarea);
    built.body.appendChild(meta);

    var cancelBtn = document.createElement('button');
    cancelBtn.className = 'rs-dialog-cancel';
    cancelBtn.textContent = 'Cancel';
    cancelBtn.addEventListener('click', function() { built.dismiss(null); });

    var saveLabel = initialStatus ? 'Save changes' : 'Set status';
    saveBtn = document.createElement('button');
    saveBtn.className = 'rs-dialog-confirm';
    saveBtn.textContent = saveLabel;
    saveBtn.addEventListener('click', function() {
        submitStatus(textarea.value);
    });

    function setSubmitting(submitting, isClearing) {
        isSubmitting = submitting;
        cancelBtn.disabled = submitting;
        saveBtn.disabled = submitting;
        saveBtn.textContent = submitting
            ? (isClearing ? 'Clearing...' : 'Saving...')
            : saveLabel;
        if (clearStatusBtn) clearStatusBtn.disabled = submitting;
        if (!submitting) updateCounter();
    }

    function submitStatus(value) {
        var nextStatus = trimProfileStatusToByteLimit(String(value || '').trim(), PROFILE_STATUS_MAX_BYTES);
        var isClearing = !!initialStatus && !nextStatus;
        textarea.value = nextStatus;
        updateCounter();
        setSubmitting(true, isClearing);
        saveIdentityStatus(nextStatus).then(function(result) {
            var savedStatus = profileStatusFromPayload(result);
            setActiveProfileStatus(savedStatus === null ? nextStatus : savedStatus);
            built.dismiss(nextStatus);
            if (typeof loadIdentities === 'function') loadIdentities();
        }).catch(function(err) {
            setSubmitting(false, false);
            if (typeof showToast === 'function') {
                showToast(
                    (err && err.message) ? err.message : (isClearing ? 'Could not clear status' : 'Could not save status'),
                    'toast-error',
                    3000
                );
            }
        });
    }

    if (initialStatus) {
        clearStatusBtn = document.createElement('button');
        clearStatusBtn.className = 'rs-dialog-cancel rs-dialog-clear-status';
        clearStatusBtn.textContent = 'Clear status';
        clearStatusBtn.addEventListener('click', function() { submitStatus(''); });
        built.footer.appendChild(clearStatusBtn);
    }
    built.footer.classList.add('profile-status-editor-footer');
    built.footer.appendChild(cancelBtn);
    built.footer.appendChild(saveBtn);
    updateCounter();

    built.sheet.addEventListener('keydown', function(e) {
        if (e.key === 'Escape') {
            e.stopPropagation();
            built.dismiss(null);
        }
        if ((e.key === 'Enter' && (e.metaKey || e.ctrlKey)) && !saveBtn.disabled) {
            e.preventDefault();
            saveBtn.click();
        }
        if (e.key === 'Tab') {
            var focusable = built.sheet.querySelectorAll('textarea, button');
            if (!focusable.length) return;
            var first = focusable[0];
            var last = focusable[focusable.length - 1];
            if (e.shiftKey && document.activeElement === first) {
                e.preventDefault();
                last.focus();
            } else if (!e.shiftKey && document.activeElement === last) {
                e.preventDefault();
                first.focus();
            }
        }
    });

    if (RS.gestures && typeof RS.gestures.attachDragDismiss === 'function') {
        RS.gestures.attachDragDismiss(built.sheet, {
            axis: 'y',
            blockIfScrolled: true,
            skipIf: function(e) {
                return !!(e.target.closest('button') || e.target.tagName === 'TEXTAREA');
            },
            parallaxOverlay: built.overlay,
            onCommit: function() { built.dismiss(null); }
        });
    }

    built.present();

    if (typeof isMobile !== 'function' || !isMobile()) {
        textarea.focus();
        textarea.select();
    }
}

function updateHeaderIdentity(hash, displayName, status) {
    setActiveProfileStatus(resolveActiveProfileStatus(status));
    if (hash && window.RS && RS.shell) {
        RS.shell.setIdentity(hash, displayName || localStorage.getItem('ratspeak_identity_name') || 'Unnamed');
    }
}

// Skip while setup is still being checked so factory reset doesn't paint stale identity.
if (_cachedIdentityHash && !document.body.classList.contains('checking-setup')) {
    updateHeaderIdentity(_cachedIdentityHash);
}

RS.invoke('api_identity').then(function(data) {
    if (data.exists === false) return;

    try {
        if (data.display_name) {
            localStorage.setItem('ratspeak_identity_name', data.display_name);
        }
        if (data.lxmf_destination) {
            updateHeaderIdentity(data.lxmf_destination, data.display_name, profileStatusFromPayload(data));
            localStorage.setItem('ratspeak_identity_hash', data.lxmf_destination);
        }
        if (data.hash) {
            lxmfIdentityHash = data.hash;
        }
    } catch(e) {
        window.RS.diag('error', '[Settings] Error processing identity data:', e);
    }
}).catch(function(err) {
    window.RS.diag('error', '[Settings] Failed to load identity:', err);
});

RS.listen('lxmf_identity', function(data) {
    var h = data.lxmf_hash || data.hash;
    if (h) {
        if (data.display_name) localStorage.setItem('ratspeak_identity_name', data.display_name);
        updateHeaderIdentity(h, data.display_name, profileStatusFromPayload(data));
        localStorage.setItem('ratspeak_identity_hash', h);
    } else {
        syncActiveProfileStatusFromPayload(data);
    }
});

function applyTransportModePayload(data) {
    if (RS.ui && typeof RS.ui.applyTransportModePayload === 'function') {
        RS.ui.applyTransportModePayload('transport-mode-seg', data, { toastSuppressed: true });
    }
}

(function() {
    var seg = document.getElementById('transport-mode-seg');
    if (!seg) return;
    _settingsBindSeg(seg, function(mode) {
        if (RS.ui && typeof RS.ui.setTransportMode === 'function') RS.ui.setTransportMode(seg, mode);
    });
})();

// Native NetworkCallback / NWPathMonitor publishes directly to Rust; the
// WebView only observes transport-policy updates.

RS.listen('transport_mode_updated', function(data) {
    applyTransportModePayload(data);
});

function applyAppSettingsPayload(data) {
    if (!data) return;
    if (data.haptics_enabled !== undefined && typeof adoptHapticsEnabled === 'function') {
        adoptHapticsEnabled(data.haptics_enabled);
        var hapticsToggle = document.getElementById('haptics-enabled-toggle');
        if (hapticsToggle) hapticsToggle.checked = getHapticsEnabled();
    }
    var androidRnodeAutoResumeToggle = document.getElementById('android-rnode-auto-resume-toggle');
    if (androidRnodeAutoResumeToggle && data.android_ble_rnode_auto_resume !== undefined) {
        androidRnodeAutoResumeToggle.checked = !!data.android_ble_rnode_auto_resume;
    }
    if (data.activity_identity_protection !== undefined) {
        adoptActivityIdentityProtectionFromBackend(data.activity_identity_protection);
    }
    if (data.text_scale_percent !== undefined && RS.textScale) {
        RS.textScale.commit(data.text_scale_percent);
    }
    if (RS.appearance && (data.theme_family !== undefined || data.theme_mode !== undefined)) {
        var appearance = RS.appearance.get();
        RS.appearance.commit(
            data.theme_family !== undefined ? data.theme_family : appearance.family,
            data.theme_mode !== undefined ? data.theme_mode : appearance.preference
        );
        syncAppearanceControls();
    }
    if (data.developer_mode !== undefined) {
        adoptDeveloperModeFromBackend(data.developer_mode);
    }
    if (data.window_decorations !== undefined) {
        adoptWindowDecorationsFromBackend(data.window_decorations);
    }
    // Channel hosting lives in Hosting.
    if (data.channel_hosting_enabled !== undefined && typeof adoptChannelHostingFromBackend === 'function') {
        adoptChannelHostingFromBackend(data.channel_hosting_enabled);
    }
    if (typeof RS.adoptUiState === 'function') RS.adoptUiState(data);
}


(function() {
    var androidRnodeAutoResumeRow = document.getElementById('settings-row-android-rnode-auto-resume');
    var androidRnodeAutoResumeToggle = document.getElementById('android-rnode-auto-resume-toggle');
    if (androidRnodeAutoResumeRow) androidRnodeAutoResumeRow.hidden = !isAndroid();
    initActivityIdentityProtectionToggle();
    initKeySync();
    initTurnOffAction();
    RS.invoke('api_app_settings').then(applyAppSettingsPayload).catch(function() {});
    if (androidRnodeAutoResumeToggle) {
        androidRnodeAutoResumeToggle.addEventListener('change', function() {
            var enabled = !!androidRnodeAutoResumeToggle.checked;
            RS.invoke('set_android_ble_rnode_auto_resume', { enabled: enabled })
                .then(applyAppSettingsPayload)
                .catch(function(error) {
                    androidRnodeAutoResumeToggle.checked = !enabled;
                    showToast((error && error.message) || 'Could not update RNode reconnect behavior', 'toast-error', 8000);
                });
        });
    }
})();

RS.listen('app_settings_updated', applyAppSettingsPayload);

function _settingsBatteryPresentation(state) {
    if (state === 'exempt') return {
        label: 'Review',
        description: 'Battery optimization is off. Android or the device maker can still stop Ratspeak Core.'
    };
    if (state === 'optimized' || state === 'not_exempt') return {
        label: 'Review',
        description: 'Android may delay messages to save battery. Turn off battery optimization for Ratspeak Core.'
    };
    return {
        label: 'Review',
        description: 'Battery access could not be checked. Review Android settings.'
    };
}

// Android: the network service runs in the background, so battery optimization matters to it.
(function() {
    var _keepRow = document.getElementById('settings-row-keep-connected');
    var _keepAction = document.getElementById('settings-keep-connected-action');
    var _keepDesc = document.getElementById('settings-keep-connected-desc');
    var _android = typeof hasAndroidBridge === 'function' && hasAndroidBridge();
    if (!_android || !_keepRow || !_keepAction || !_keepDesc) return;

    function _refreshKeepConnected() {
        _keepRow.hidden = false;
        var status = 'unavailable';
        try { status = window.RatspeakAndroid.batteryOptimizationStatus(); } catch (_) {}
        var presentation = _settingsBatteryPresentation(status);
        _keepAction.textContent = presentation.label;
        _keepDesc.textContent = presentation.description;
        syncSettingsStartupBlock();
    }

    _keepAction.addEventListener('click', function() {
        if (typeof window.RatspeakAndroid.requestBatteryOptimizationExemption !== 'function') return;
        try {
            if (!window.RatspeakAndroid.requestBatteryOptimizationExemption()) {
                showToast('Could not open battery settings', 'toast-error', 4000);
            }
        } catch (_) {
            showToast('Could not open battery settings', 'toast-error', 4000);
        }
    });

    // Refresh after returning from the system battery settings.
    document.addEventListener('visibilitychange', function() {
        if (!document.hidden) _refreshKeepConnected();
    });
    window.addEventListener('focus', _refreshKeepConnected);
    _refreshKeepConnected();
})();

function _showBulkDeleteFailure(err, failMsg) {
    if (err && err.code === 'files_not_removed') {
        showToast('Messages deleted. Some files could not be removed yet; Ratspeak will retry.',
            'toast-warning', 5000);
        return true;
    }
    showToast(failMsg, 'toast-error', 3000);
    return false;
}

function clearAtOnce(commandName, successMsg, failMsg) {
    RS.invoke(commandName).then(function() {
        showToast(successMsg, 'toast-success', 3000);
    }).catch(function(err) {
        _showBulkDeleteFailure(err, failMsg);
    });
}

var clearPathsBtn = document.getElementById('settings-clear-paths');
if (clearPathsBtn) {
    clearPathsBtn.addEventListener('click', function() {
        clearAtOnce('api_clear_paths', 'Routes cleared', 'Could not clear routes');
    });
}

var clearAnnouncesBtn = document.getElementById('settings-clear-announces');
if (clearAnnouncesBtn) {
    clearAnnouncesBtn.addEventListener('click', function() {
        clearAtOnce('api_clear_announces', 'Peers cleared', 'Could not clear peers');
    });
}

var factoryResetBtn = document.getElementById('settings-factory-reset');
if (factoryResetBtn) {
    factoryResetBtn.addEventListener('click', function() {
        if (factoryResetBtn.disabled) return;
        factoryResetBtn.disabled = true;
        // Defer past the tap — WKWebView focus()-in-touch-handler stalls main thread.
        setTimeout(function() {
            try {
                confirmDangerAction('factory-reset', function onClose() {
                    factoryResetBtn.disabled = false;
                });
            } catch (e) {
                factoryResetBtn.disabled = false;
                throw e;
            }
        }, 0);
    });
}

var _lastAnnounceTime = 0;
var ANNOUNCE_COOLDOWN = 5000;
var _announceCooldownTimer = null;
var _announcePending = false;

function setAnnounceLabel(btn, text) {
    if (!btn) return;
    var labelEl = btn.querySelector('span:not([aria-hidden])') || btn.querySelector('span');
    if (labelEl) labelEl.textContent = text;
    else btn.textContent = text;
}

// Returns true if IPC fired, false if rate-limited or no online interface.
function tryTriggerAnnounce() {
    if (_announcePending) {
        showToast('Announce already queued', 'toast-info', 2500);
        return false;
    }
    if (Date.now() - _lastAnnounceTime < ANNOUNCE_COOLDOWN) {
        showRateLimitedToast();
        return false;
    }
    if (_anyInterfaceOnline === false) {
        showToast('Connect to a network first', 'toast-warning', 3000);
        return false;
    }
    // Set the shared guard before IPC. Every manual entry point calls this
    // function, so two UI surfaces cannot cross the native boundary together.
    _announcePending = true;
    RS.invoke('trigger_announce').then(function(data) {
        handleManualAnnounceResult(data || { success: false, error: 'invalid_response' });
    }).catch(function(err) {
        handleManualAnnounceResult({
            success: false,
            error: 'ipc_error',
            message: (err && err.message) || 'Could not send the announce'
        });
    });
    return true;
}

var ANNOUNCE_STAMP_TOAST = 'Announce queued. It goes out once your stamp is ready.';
function announceStampWorking() {
    return !!(window._announceStamp && window._announceStamp.state === 'working');
}

// The originating IPC response is the single completion owner. A WebView can
// miss a broadcast while suspending; tying this guard to a second event left
// the visible button reset while `_announcePending` remained stuck forever.
function handleManualAnnounceResult(data) {
    data = data || { success: false, error: 'invalid_response' };
    _announcePending = false;
    var networkBtn = document.getElementById('network-announce-btn');
    if (networkBtn && networkBtn.dataset) delete networkBtn.dataset.announcePending;
    // Pop the long-press origin (nav.js _holdLoop); ignore if stale (>5s).
    var origin = (typeof _pendingAnnounceOrigin !== 'undefined') ? _pendingAnnounceOrigin : null;
    if (origin && Date.now() - origin.t > 5000) origin = null;
    if (typeof _pendingAnnounceOrigin !== 'undefined') _pendingAnnounceOrigin = null;

    if (data.success) {
        _lastAnnounceTime = Date.now();
        window.dispatchEvent(new CustomEvent('ratspeak-manual-announce-result', { detail: data }));
        var alreadyQueued = data.disposition === 'already_queued' || data.disposition === 'deferred';
        // A stamp still being made holds the announce: no success until it leaves.
        var held = announceStampWorking();
        if (typeof haptic === 'function') haptic(alreadyQueued || held ? 'light' : 'success');
        if (held) {
            showToast(ANNOUNCE_STAMP_TOAST, 'toast-info', 5000);
        } else {
            showToast(
                alreadyQueued ? 'Announce already queued' : 'Announce queued',
                alreadyQueued ? 'toast-info' : 'toast-success',
                4000
            );
        }
        // The request is admitted by the presence coordinator. Component
        // queueing and interface-specific transmission continue asynchronously.
        if (!alreadyQueued && !held && origin && typeof showAnnounceAnimation === 'function') {
            showAnnounceAnimation(origin.el, origin.cx, origin.cy);
        }
        if (networkBtn && !held) {
            setAnnounceLabel(networkBtn, alreadyQueued ? 'Already queued' : 'Queued');
            networkBtn.classList.add('is-success');
            setTimeout(function() {
                setAnnounceLabel(networkBtn, 'Announce');
                networkBtn.classList.remove('is-success');
                networkBtn.classList.add('is-cooldown');
                networkBtn.disabled = true;
            }, 2000);
            if (_announceCooldownTimer) clearTimeout(_announceCooldownTimer);
            _announceCooldownTimer = setTimeout(function() {
                networkBtn.classList.remove('is-cooldown');
                networkBtn.disabled = false;
                _announceCooldownTimer = null;
            }, ANNOUNCE_COOLDOWN);
        }
    } else if (data.error === 'no_interfaces') {
        if (typeof haptic === 'function') haptic('warning');
        showToast('Connect to a network first', 'toast-warning', 3000);
        // Frontend cache disagreed with backend; play dampened animation for closure.
        if (origin && typeof showAnnounceFailAnimation === 'function') {
            showAnnounceFailAnimation(origin.el, origin.cx, origin.cy);
        }
        if (networkBtn) {
            setAnnounceLabel(networkBtn, 'Announce');
            networkBtn.disabled = false;
        }
    } else if (data.error === 'not_ready') {
        if (typeof haptic === 'function') haptic('error');
        showToast('The network is still starting. Try Announce again.', 'toast-warning', 4000);
        if (origin && typeof showAnnounceFailAnimation === 'function') {
            showAnnounceFailAnimation(origin.el, origin.cx, origin.cy);
        }
        if (networkBtn) {
            setAnnounceLabel(networkBtn, 'Announce');
            networkBtn.disabled = false;
        }
    } else {
        if (typeof haptic === 'function') haptic('error');
        var failureMessage = data.error === 'busy'
            ? 'The network is busy. Try Announce again in a moment.'
            : (data.message || 'Could not send the announce');
        showToast(failureMessage, data.error === 'busy' ? 'toast-warning' : 'toast-error', 5000);
        if (origin && typeof showAnnounceFailAnimation === 'function') {
            showAnnounceFailAnimation(origin.el, origin.cx, origin.cy);
        }
        if (networkBtn) {
            setAnnounceLabel(networkBtn, 'Announce');
            networkBtn.disabled = false;
        }
    }
}

function confirmDangerAction(action, onClose) {
    function _close() { if (typeof onClose === 'function') try { onClose(); } catch (_) {} }
    if (action !== 'factory-reset') return;
    if (typeof closeDangerZone === 'function') closeDangerZone();
    rsConfirm({
        title: 'Reset everything?',
        message: 'This deletes every identity on this device, with all messages, contacts, settings, and history, and starts Ratspeak Core fresh. Ratspeak on this device loses them too. Identities on a hardware key aren’t erased. This can’t be undone.',
        danger: true,
        confirmText: 'Reset everything'
    }).then(function(ok) {
        if (!ok) { _close(); return; }
        return rsConfirm({
            title: 'Delete everything?',
            message: 'Every identity and all data on this device are deleted for good.',
            danger: true,
            confirmText: 'Delete everything'
        });
    }).then(function(ok) {
        if (ok === undefined) return;
        if (!ok) { _close(); return; }
        if (typeof haptic === 'function') haptic('warning');
        showToast('Resetting Ratspeak Core…', 'toast-progress', 5000);
        RS.invoke('api_factory_reset')
            .then(function() {
                // As a fresh install: the next run asks for the agreement, which also introduces iOS's VPN prompt.
                RS.invoke('forget_agreement').catch(function() {});
                if (typeof clearFirstRunAnnounceHintDone === 'function') clearFirstRunAnnounceHintDone();
                if (RS.appearance) {
                    RS.appearance.commit(
                        RS.appearance.DEFAULT_FAMILY,
                        RS.appearance.DEFAULT_MODE
                    );
                }
                // reload() re-requests tauri://localhost/. location.href='/'
                // breaks on dev-contaminated builds (TAURI_CONFIG leak → dev URL).
                setTimeout(function() { window.location.reload(); }, 1500);
            })
            .catch(function() {
                if (typeof haptic === 'function') haptic('error');
                showToast('Could not reset Ratspeak Core', 'toast-error', 5000);
                _close();
            });
    });
}

var _appearanceControlsInitialized = false;
var _appearanceSaving = false;
var _hapticsToggleInitialized = false;
var _textScaleInitialized = false;
var _textScaleSaving = false;

function _appearanceFamily(id) {
    var families = RS.appearance.families;
    return families.filter(function(family) { return family.id === id; })[0] || families[0];
}

// Appearance: Color mode, and the Theme row with the current family's swatch and name.
function syncAppearanceControls() {
    var toggle = document.getElementById('theme-toggle');
    var select = document.getElementById('theme-family-select');
    if (!toggle || !select || !RS.appearance) return;

    var current = RS.appearance.get();
    var family = _appearanceFamily(current.family);
    if (select.getAttribute('data-value') !== family.id && RS.kit) {
        select.innerHTML = RS.kit.swatch(family) + '<span class="v"></span>' + RS.kit.icon('chevron-down');
        select.querySelector('.v').textContent = family.name;
        select.setAttribute('data-value', family.id);
    }
    select.setAttribute('aria-label', 'Theme: ' + family.name);
    select.disabled = _appearanceSaving;
    _settingsSyncSeg(toggle, current.preference, _appearanceSaving);
    var group = select.closest('.ui-group');
    if (group) group.setAttribute('aria-busy', _appearanceSaving ? 'true' : 'false');
}

function saveAppearance(family, preference) {
    if (_appearanceSaving || !RS.appearance) return;
    var previous = RS.appearance.get();
    var next = RS.appearance.commit(family, preference);
    _appearanceSaving = true;
    syncAppearanceControls();

    RS.invoke('set_appearance', {
        family: next.family,
        mode: next.preference
    }).then(function(result) {
        RS.appearance.commit(
            result && result.theme_family !== undefined ? result.theme_family : next.family,
            result && result.theme_mode !== undefined ? result.theme_mode : next.preference
        );
    }).catch(function(error) {
        RS.appearance.commit(previous.family, previous.preference);
        if (typeof showToast === 'function') {
            showToast((error && error.message) || 'Could not save appearance', 'toast-error', 4000);
        }
    }).then(function() {
        _appearanceSaving = false;
        syncAppearanceControls();
    });
}

// The theme list: a menu under the row on desktop, a sheet on a phone. Picking applies at once.
function openThemeMenu(select) {
    if (_appearanceSaving || !RS.kit || !RS.appearance) return null;
    var current = RS.appearance.get().family;
    return RS.kit.menu(select, {
        title: 'Theme',
        hints: true,
        items: RS.appearance.families.map(function(family) {
            return {
                label: family.name,
                hint: family.id === RS.appearance.DEFAULT_FAMILY ? 'Default' : '',
                icon: RS.kit.swatch(family),
                checked: family.id === current,
                onSelect: function() {
                    if (family.id !== RS.appearance.get().family) saveAppearance(family.id, RS.appearance.get().preference);
                }
            };
        })
    });
}

function initThemeToggle() {
    var toggle = document.getElementById('theme-toggle');
    var select = document.getElementById('theme-family-select');
    if (!toggle || !select || !RS.appearance) return;

    syncAppearanceControls();

    if (_appearanceControlsInitialized) return;
    _appearanceControlsInitialized = true;

    select.addEventListener('click', function() { openThemeMenu(select); });
    _settingsBindSeg(toggle, function(mode) {
        saveAppearance(RS.appearance.get().family, mode);
    });
    window.addEventListener('ratspeak-theme-changed', syncAppearanceControls);
}

function initHapticsToggle() {
    var toggle = document.getElementById('haptics-enabled-toggle');
    if (!toggle) return;
    // Vibration means something only on a phone or tablet.
    var block = document.getElementById('settings-device-block');
    if (block) block.hidden = !((typeof isTauriMobile === 'function' && isTauriMobile()) || !!window.__RATSPEAK_MOBILE__);

    toggle.checked = typeof getHapticsEnabled === 'function' ? getHapticsEnabled() : false;

    if (!_hapticsToggleInitialized) {
        _hapticsToggleInitialized = true;
        toggle.addEventListener('change', function() {
            var enabled = !!this.checked;
            if (typeof setHapticsEnabled === 'function') setHapticsEnabled(enabled);
            if (enabled && typeof haptic === 'function') haptic('selection');
        });
    }
}

function initTextScaleControl() {
    var group = document.getElementById('settings-text-scale-tiles');
    if (!group || !RS.textScale) return;
    var tiles = group.querySelectorAll('.settings-choice[data-scale]');

    function sync(value) {
        var percent = RS.textScale.normalize(value);
        tiles.forEach(function(tile) {
            tile.setAttribute('aria-checked', Number(tile.getAttribute('data-scale')) === percent ? 'true' : 'false');
            tile.disabled = _textScaleSaving;
        });
        group.setAttribute('aria-busy', _textScaleSaving ? 'true' : 'false');
    }

    function save(value) {
        if (_textScaleSaving) return;
        var previous = RS.textScale.get();
        var percent = RS.textScale.commit(value);
        _textScaleSaving = true;
        sync(percent);
        RS.invoke('set_text_scale', { percent: percent }).then(function(result) {
            RS.textScale.commit(result && result.percent !== undefined ? result.percent : percent);
        }).catch(function(error) {
            RS.textScale.commit(previous);
            if (typeof showToast === 'function') {
                showToast((error && error.message) || 'Could not save text size', 'toast-error', 4000);
            }
        }).then(function() {
            _textScaleSaving = false;
            sync(RS.textScale.get());
        });
    }

    sync(RS.textScale.get());
    if (_textScaleInitialized) return;
    _textScaleInitialized = true;

    group.addEventListener('click', function(event) {
        var tile = event.target.closest('.settings-choice[data-scale]');
        if (!tile || tile.disabled || tile.getAttribute('aria-checked') === 'true') return;
        save(Number(tile.getAttribute('data-scale')));
    });
    window.addEventListener('ratspeak-text-scale-changed', function(event) {
        if (event.detail) sync(event.detail.percent);
    });
}

document.addEventListener('DOMContentLoaded', function() {
    initThemeToggle();
    initHapticsToggle();
    initTextScaleControl();
    initSettingsSectionNav();
    renderSettingsVersion();
});

// Under the policies: when this app's agreement was accepted.
function renderSettingsAgreement() {
    var foot = document.getElementById('settings-agreement-foot');
    if (!foot || !RS.kit || !RS.kit.agreement) return Promise.resolve();
    return Promise.resolve(RS.invoke('agreement_state')).then(function(reply) {
        var line = RS.kit.agreement.agreedLine(reply && reply.accepted);
        foot.textContent = line;
        foot.hidden = !line;
    }, function() {});
}

document.addEventListener('DOMContentLoaded', function() {
    renderSettingsAgreement();
    // About: policies open in the app; the web links open in the browser.
    document.querySelectorAll('#panel-settings-about [data-about-document]').forEach(function(btn) {
        btn.addEventListener('click', function() {
            if (RS.legal && typeof RS.legal.open === 'function') RS.legal.open(btn.getAttribute('data-about-document'));
        });
    });
    document.querySelectorAll('#panel-settings-about [data-external-url]').forEach(function(btn) {
        btn.addEventListener('click', function() {
            RS.openExternalUrl(btn.getAttribute('data-external-url')).catch(function() {
                showToast('Could not open the link', 'toast-error', 3000);
            });
        });
    });
});
