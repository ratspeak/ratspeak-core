function isCompactLayout() {
    var breakpoint = window.RS && window.RS.config ? window.RS.config.MOBILE_BREAKPOINT : 768;
    return window.innerWidth <= breakpoint;
}

// Custom properties keep env() unresolved, so read the insets back as padding.
var _safeAreaProbe = null;
function safeAreaInsets() {
    if (!_safeAreaProbe) {
        _safeAreaProbe = document.createElement('div');
        _safeAreaProbe.setAttribute('aria-hidden', 'true');
        _safeAreaProbe.style.cssText = 'position:fixed;top:0;left:0;visibility:hidden;pointer-events:none;' +
            'padding:var(--sat) var(--sar) var(--sab) var(--sal)';
        document.documentElement.appendChild(_safeAreaProbe);
    }
    var s = window.getComputedStyle(_safeAreaProbe);
    return {
        top: parseFloat(s.paddingTop) || 0,
        right: parseFloat(s.paddingRight) || 0,
        bottom: parseFloat(s.paddingBottom) || 0,
        left: parseFloat(s.paddingLeft) || 0,
    };
}

function isTouchDevice() {
    return window.__RATSPEAK_MOBILE__ === true || navigator.maxTouchPoints > 0;
}

// Legacy interaction predicate. Layout decisions should use
// isCompactLayout(); gesture and soft-keyboard decisions use isMobile().
function isMobile() {
    var breakpoint = window.RS && window.RS.config ? window.RS.config.MOBILE_TOUCH_BREAKPOINT : 1024;
    return isTouchDevice() && window.innerWidth <= breakpoint;
}

// Tauri injects __RATSPEAK_MOBILE__ / __RATSPEAK_DESKTOP__ globals.
// userAgent regex covers plain-browser access (ratspeak.org dev).
function isIOS() {
    if (window.__RATSPEAK_DESKTOP__) return false;
    if (/iPhone|iPad|iPod/.test(navigator.userAgent)) return true;
    // iPadOS 13+ reports as desktop Safari — detect via touch + Mac platform.
    return navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1;
}

function isAndroid() {
    if (window.__RATSPEAK_DESKTOP__) return false;
    return /Android/.test(navigator.userAgent);
}

function isTauriMobile() { return window.__RATSPEAK_MOBILE__ === true; }
function isTauriDesktop() { return window.__RATSPEAK_DESKTOP__ === true; }
function supportsHardwareIdentities() {
    if (isTauriMobile()) return false;
    if (isTauriDesktop()) return true;
    return !isIOS() && !isAndroid();
}
function hasAndroidBridge() {
    return isTauriMobile() && typeof window.RatspeakAndroid !== 'undefined';
}

// Global gesture handlers early-return on this so swipes can't translate
// non-setup views into view during first-run setup or the network data move.
function _isSetupActive() {
    var b = document.body;
    return b && (b.classList.contains('checking-setup') || b.classList.contains('setup-active') ||
        b.classList.contains('migrating-active'));
}

window.RS = window.RS || {};

window.RS.diag = function(level) {
    if (window.__RATSPEAK_DIAGNOSTICS__ !== true) return;
    var c = window.console;
    if (!c) return;
    var fn = c[level] || c.log;
    if (typeof fn !== 'function') return;
    var args = Array.prototype.slice.call(arguments, 1);
    try { fn.apply(c, args); } catch (_) {}
};

// Shared relative-time formatter. Seconds in; falsy/NaN timestamps
// render '' (missing data, e.g. BLE connected_at).
window.RS.relativeTimeFrom = function(nowSec, thenSec) {
    if (!thenSec) return '';
    var diff = Math.floor(nowSec - thenSec);
    if (diff < 5) return 'just now';
    if (diff < 60) return diff + 's ago';
    if (diff < 3600) return Math.floor(diff / 60) + 'm ago';
    if (diff < 86400) return Math.floor(diff / 3600) + 'h ago';
    return Math.floor(diff / 86400) + 'd ago';
};

window.RS.relativeTime = function(epochSeconds) {
    return window.RS.relativeTimeFrom(Date.now() / 1000, epochSeconds);
};

// Tauri IPC bridge. Resolves with the command return value; rejects with
// an Error whose `.code` is the AppError code (snake_case).
function _rsInvokeAvailable() {
    return typeof window.__TAURI_INTERNALS__ !== 'undefined'
        && typeof window.__TAURI_INTERNALS__.invoke === 'function';
}

function _rsWaitForInvoke() {
    if (_rsInvokeAvailable()) return Promise.resolve();
    return new Promise(function(resolve, reject) {
        var attempts = 0;
        var iv = setInterval(function() {
            attempts++;
            if (_rsInvokeAvailable()) {
                clearInterval(iv);
                resolve();
            } else if (attempts >= 40) {
                clearInterval(iv);
                var err = new Error('Tauri IPC not available in this context');
                err.code = 'ipc_unavailable';
                reject(err);
            }
        }, 50);
    });
}

// Commands this app's shell answers itself; every other command runs in the
// Ratspeak Core host, whose registry decides what may run.
var _RS_SHELL_COMMANDS = {
    agreement_state: true,
    accept_agreement: true,
    forget_agreement: true,
    app_info: true,
    host_state: true,
    quit_old_app: true,
    host_start: true,
    host_stop: true,
    host_restart: true,
    host_recover: true,
    host_unlock: true,
    biometry: true,
    biometry_enroll: true,
    biometry_sign: true,
    biometry_forget: true,
    cover_in_switcher: true,
    host_start_over: true,
    ratspeak_handover: true,
    profile_has_identity: true,
    open_ratspeak: true,
    bring_ratspeak_data: true,
    ratspeak_start_fresh: true,
    request_alert_permission: true,
    alert_permission_state: true,
    login_item_state: true,
    set_login_item: true,
    open_login_items: true,
    take_app_route: true,
    quit_app: true,
    hide_window: true,
    close_behavior: true,
    set_close_behavior: true,
    set_native_theme: true,
    set_window_decorations: true,
    open_external_url: true,
    open_support_email: true,
    copy_secret: true,
    save_file: true,
    haptic: true,
};

window.RS.invoke = function(name, args) {
    return _rsWaitForInvoke().then(function() {
        var ipc = window.__TAURI_INTERNALS__;
        if (_RS_SHELL_COMMANDS[name] === true) return ipc.invoke(name, args || {});
        return ipc.invoke('host_call', { name: name, args: args || {} });
    }).catch(function(raw) {
        // Preserve `.code` for downstream `err.code === 'not_found'` checks.
        var code = (raw && raw.code) || 'error';
        var message = (raw && raw.message) || (typeof raw === 'string' ? raw : 'Request failed');
        var err = new Error(message);
        err.code = code;
        // Which app an update fixes, when one would.
        if (raw && raw.update) err.update = raw.update;
        throw err;
    });
};

// Copy text to the clipboard, resolving true on success. The synchronous
// execCommand path runs first because navigator.clipboard.writeText silently
// fails in macOS WKWebView; execCommand works in every webview as long as it
// runs inside the user gesture.
window.RS.copyText = function(value) {
    var text = String(value == null ? '' : value);
    var ok = false;
    var ta = null;
    var previousFocus = document.activeElement;
    var sel = document.getSelection();
    var prevRange = sel && sel.rangeCount > 0 ? sel.getRangeAt(0).cloneRange() : null;
    var inputSelection = previousFocus && typeof previousFocus.selectionStart === 'number'
        ? [previousFocus.selectionStart, previousFocus.selectionEnd, previousFocus.selectionDirection]
        : null;
    try {
        ta = document.createElement('textarea');
        ta.value = text;
        ta.setAttribute('readonly', '');
        ta.style.position = 'fixed';
        ta.style.top = '-1000px';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        ta.setSelectionRange(0, text.length);
        ok = document.execCommand('copy');
    } catch (_) { ok = false; }
    finally {
        var restoreFocus = ta && document.activeElement === ta;
        if (ta && ta.parentNode) ta.parentNode.removeChild(ta);
        // Preserve the composer/keyboard and selection even when execCommand
        // throws. Never leave copied text in a hidden, still-attached textarea.
        try {
            if (restoreFocus && previousFocus && previousFocus.isConnected) {
                previousFocus.focus({ preventScroll: true });
                if (inputSelection) previousFocus.setSelectionRange.apply(previousFocus, inputSelection);
            }
            if (prevRange && sel) { sel.removeAllRanges(); sel.addRange(prevRange); }
        } catch (_) {}
    }
    if (ok) return Promise.resolve(true);
    if (navigator.clipboard && navigator.clipboard.writeText) {
        return navigator.clipboard.writeText(text).then(
            function() { return true; },
            function() { return false; }
        );
    }
    return Promise.resolve(false);
};

// Keys and phrases. The desktop shell and Android's window keep them out of
// clipboard history and clear them after a minute unless something else was
// copied since; iOS copies through the WebView inside the user's gesture.
window.RS.copySecret = function(value) {
    var text = String(value == null ? '' : value);
    var android = window.RatspeakAndroid;
    if (android && typeof android.copySecret === 'function') {
        try { return Promise.resolve(android.copySecret(text) === true); } catch (_) { return Promise.resolve(false); }
    }
    if (window.__RATSPEAK_MOBILE__) return RS.copyText(text);
    return RS.invoke('copy_secret', { text: text }).then(
        function() { return true; },
        function() { return false; }
    );
};

// Whether a copied secret leaves the clipboard after a minute (RS.copySecret).
window.RS.secretCopyClears = function() {
    var android = window.RatspeakAndroid;
    return !window.__RATSPEAK_MOBILE__ || !!(android && typeof android.copySecret === 'function');
};

// Tauri event bridge. Returns Promise<unlisten-fn>; await before assuming
// the handler is live. Required subscriptions reject with a static error so
// callers such as Activity can retry a late iOS bridge instead of mistaking a
// no-op unlisten function for a successfully installed listener.
window.RS.listen = function(eventName, handler, options) {
    options = options || {};
    function attach() {
        return window.__TAURI__.event.listen(eventName, function(ev) {
            try { handler(ev && ev.payload); } catch (e) { window.RS.diag('error', '[RS.listen]', eventName, e); }
        });
    }
    if (window.__TAURI__ && window.__TAURI__.event && typeof window.__TAURI__.event.listen === 'function') {
        return attach();
    }
    return new Promise(function(resolve, reject) {
        var attempts = 0;
        var iv = setInterval(function() {
            attempts++;
            if (window.__TAURI__ && window.__TAURI__.event && typeof window.__TAURI__.event.listen === 'function') {
                clearInterval(iv);
                resolve(attach());
            } else if (attempts >= 20) {
                clearInterval(iv);
                if (options.required === true) {
                    var err = new Error('Required Tauri event bridge is unavailable');
                    err.code = 'event_bridge_unavailable';
                    reject(err);
                } else {
                    window.RS.diag('warn', '[RS.listen] Tauri event bridge never appeared, dropping subscription:', eventName);
                    resolve(function() {});
                }
            }
        }, 50);
    });
};

// The shared QR scanner's paste (Your devices, iOS) reads the clipboard through WebKit; this app
// has no native clipboard-image command, which only Linux's WebKitGTK paste needs.
function _rsPastesImagesAsNothing() { return false; }
function _rsReadNativeClipboardImage() { return Promise.resolve(null); }

window.RS.openExternalUrl = function(url) {
    if (!url) return Promise.resolve(false);
    var clean = String(url).trim();
    if (!/^https?:\/\//i.test(clean)) clean = 'https://' + clean;
    if (hasAndroidBridge() && typeof window.RatspeakAndroid.openExternalUrl === 'function') {
        try {
            return Promise.resolve(!!window.RatspeakAndroid.openExternalUrl(clean));
        } catch (error) {
            return Promise.reject(error);
        }
    }
    if (_rsInvokeAvailable() || isTauriMobile() || isTauriDesktop()) {
        return window.RS.invoke('open_external_url', { url: clean }).then(function() { return true; });
    }
    try {
        var opened = window.open(clean, '_blank');
        if (opened) opened.opener = null;
        return Promise.resolve(!!opened);
    } catch (error) {
        return Promise.reject(error);
    }
};

window.RS.openSupportEmail = function(subject, body) {
    var cleanSubject = String(subject || '').trim();
    var cleanBody = String(body || '');
    if (!cleanSubject || cleanSubject.length > 180 || cleanBody.length > 8000) {
        return Promise.reject(new Error('Invalid support email'));
    }
    if (hasAndroidBridge() && typeof window.RatspeakAndroid.openSupportEmail === 'function') {
        try {
            return Promise.resolve(!!window.RatspeakAndroid.openSupportEmail(cleanSubject, cleanBody));
        } catch (_) {}
    }
    if (typeof window.RS.invoke === 'function') {
        return window.RS.invoke('open_support_email', {
            subject: cleanSubject,
            body: cleanBody
        }).then(function() { return true; }).catch(function() { return false; });
    }
    return Promise.resolve(false);
};

// Native notifications share one app preference. Android permission recovery
// uses its Activity bridge; iOS and desktop use Tauri's notification plugin.
var _desktopNotifEnabled = true;
var _mobileNotificationPermissionKey = 'ratspeak_notification_permission_requested';

function _mobileNotificationPermissionWasRequested() {
    try { return localStorage.getItem(_mobileNotificationPermissionKey) === '1'; }
    catch (_) { return false; }
}

function _markMobileNotificationPermissionRequested() {
    try { localStorage.setItem(_mobileNotificationPermissionKey, '1'); }
    catch (_) {}
}

function _rsNotifyInvoke(cmd, payload) {
    return window.__TAURI_INTERNALS__.invoke('plugin:notification|' + cmd, payload || {});
}

// Mobile-only (desktop falls back to navigator.vibrate): this app has no
// haptics plugin, so Android's window and iOS's shell play the feedback.
function _rsHapticsInvoke(method, payload) {
    payload = payload || {};
    var kind = method === 'impact_feedback' ? payload.style
             : method === 'notification_feedback' ? payload.type
             : method === 'vibrate' ? 'medium'
             : 'selection';
    var android = window.RatspeakAndroid;
    if (android && typeof android.haptic === 'function') {
        android.haptic(String(kind || 'selection'));
        return Promise.resolve();
    }
    return RS.invoke('haptic', { kind: String(kind || 'selection') });
}

window.rsNotify = {
    setEnabled: function(enabled) { _desktopNotifEnabled = !!enabled; },
    isEnabled: function() { return _desktopNotifEnabled; },
    available: function() {
        if (hasAndroidBridge()) return true;
        if (window.__TAURI_INTERNALS__) return true;
        return 'Notification' in window;
    },
    permissionState: function() {
        if (hasAndroidBridge() && typeof window.RatspeakAndroid.notificationAuthorizationStatus === 'function') {
            try { return Promise.resolve(window.RatspeakAndroid.notificationAuthorizationStatus()); }
            catch (_) { return Promise.resolve('unavailable'); }
        }
        if (window.__TAURI_INTERNALS__) {
            return _rsNotifyInvoke('is_permission_granted').then(function(granted) {
                if (granted === true) return 'granted';
                if (granted === false && isTauriMobile()) {
                    return _mobileNotificationPermissionWasRequested() ? 'denied' : 'prompt';
                }
                return granted === false ? 'denied' : 'prompt';
            }).catch(function() { return 'unavailable'; });
        }
        if ('Notification' in window) return Promise.resolve(Notification.permission);
        return Promise.resolve('unavailable');
    },
    requestPermission: function() {
        if (hasAndroidBridge() && typeof window.RatspeakAndroid.requestNotificationPermission === 'function') {
            try {
                _markMobileNotificationPermissionRequested();
                window.RatspeakAndroid.requestNotificationPermission();
            }
            catch (_) { return Promise.resolve('unavailable'); }
            return Promise.resolve('prompt');
        }
        if (window.__TAURI_INTERNALS__) {
            return _rsNotifyInvoke('is_permission_granted').then(function(granted) {
                if (granted === true) return 'granted';
                if (granted === false && (!isTauriMobile() || _mobileNotificationPermissionWasRequested())) {
                    return 'denied';
                }
                if (isTauriMobile()) _markMobileNotificationPermissionRequested();
                return _rsNotifyInvoke('request_permission');
            }).catch(function(err) {
                window.RS.diag('warn', '[rsNotify] permission probe failed:', err);
                return 'default';
            });
        }
        if ('Notification' in window) {
            if (Notification.permission !== 'default') return Promise.resolve(Notification.permission);
            return Notification.requestPermission();
        }
        return Promise.resolve('default');
    },
    send: function(opts) {
        if (!opts || !opts.title) return;
        if (isTauriMobile()) return;
        if (!_desktopNotifEnabled) return;
        if (window.__TAURI_INTERNALS__) {
            var payload = { options: { title: String(opts.title), body: String(opts.body || '') } };
            _rsNotifyInvoke('notify', payload).catch(function(err) {
                window.RS.diag('warn', '[rsNotify] notify failed:', err);
            });
            return;
        }
        if ('Notification' in window && Notification.permission === 'granted') {
            var notif = new Notification(opts.title, {
                body: opts.body || '',
                tag: opts.tag || undefined,
                silent: false,
            });
            if (typeof opts.onClick === 'function') {
                notif.onclick = function() {
                    window.focus();
                    try { opts.onClick(); } catch (_) {}
                    notif.close();
                };
            }
        }
    }
};

function disableAutoCorrect(el) {
    el.setAttribute('autocorrect', 'off');
    el.setAttribute('autocapitalize', 'none');
    el.setAttribute('spellcheck', 'false');
}

var _cachedIdentityHash = localStorage.getItem('ratspeak_identity_hash') || '';

var lastStats = null;
// null = no stats received yet (allow backend gate); false = confirmed zero online.
var _anyInterfaceOnline = null;


// Set when data changes while a view is inactive; consumed on view entry.
var _viewDirty = {};
function markViewDirty(viewId) { _viewDirty[viewId] = true; }
function clearViewDirty(viewId) { delete _viewDirty[viewId]; }
function isViewActive(viewId) {
    var el = document.getElementById('view-' + viewId);
    return el && el.classList.contains('active');
}

// Row metrics follow width and text scale, not height; hidden views mark dirty. Returns the gated relayout.
function watchViewLayout(viewId, onLayout, onHeight) {
    var width = window.innerWidth;
    function relayout() {
        if (isViewActive(viewId)) onLayout();
        else markViewDirty(viewId);
    }
    window.addEventListener('resize', function() {
        var next = window.innerWidth;
        if (next !== width) {
            width = next;
            relayout();
        } else if (onHeight && isViewActive(viewId)) {
            onHeight();
        }
    }, { passive: true });
    return relayout;
}

var nodeNames = {};

function prettySize(num) {
    if (num === null || num === undefined) return '\u2014';
    if (num < 1000) return num + ' B';
    if (num < 1000000) return Math.round(num / 1000) + ' KB';
    if (num < 1000000000) return (num / 1000000).toFixed(1) + ' MB';
    return (num / 1000000000).toFixed(2) + ' GB';
}

var _use12Hour = (function() {
    try {
        var hc = new Intl.DateTimeFormat(undefined, { hour: 'numeric' }).resolvedOptions().hourCycle;
        return hc === 'h12' || hc === 'h11';
    } catch (e) { return false; }
})();

function friendlyNode(nodeName) {
    if (!nodeName) return 'Unknown';
    if (nodeNames[nodeName]) return nodeNames[nodeName];
    return nodeName.replace('node_', 'Node ');
}

function escapeHtml(str) {
    if (!str) return '';
    return str.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function shortHash(fullHash, front, back) {
    if (!fullHash) return '';
    front = front || 8;
    back = back || 4;
    if (fullHash.length <= front + back + 1) return fullHash;
    return fullHash.substring(0, front) + '\u2026' + fullHash.slice(-back);
}

var _lifecycleWasHidden = false;

function _postLifecycleForeground(foreground, detail) {
    if (!window.__RATSPEAK_DESKTOP__) {
        if (foreground) {
            var mobileDetail = detail || {};
            mobileDetail.foreground = true;
            try {
                document.dispatchEvent(new CustomEvent('rs-lifecycle-foreground-handled', { detail: mobileDetail }));
            } catch (_) {}
        }
        return Promise.resolve(true);
    }
    // A blur is not a background edge: the network follows visibility, attention follows focus.
    return RS.invoke('api_set_foreground', {
        args: { foreground: !document.hidden, attention: foreground },
    }).then(function() {
        if (foreground) {
            var eventDetail = detail || {};
            eventDetail.foreground = true;
            try {
                document.dispatchEvent(new CustomEvent('rs-lifecycle-foreground-handled', { detail: eventDetail }));
            } catch (_) {}
        }
        return true;
    }, function() { return false; });
}

function _currentLifecycleForeground() {
    if (window.__RATSPEAK_DESKTOP__) {
        return !document.hidden && document.hasFocus();
    }
    if (!window.__TAURI_INTERNALS__ && typeof document.hasFocus === 'function') {
        return !document.hidden && document.hasFocus();
    }
    return !document.hidden;
}

window.RS.isAttentionForeground = function() {
    return _currentLifecycleForeground();
};

// On Android the service keeps the process alive, so a resume doesn't
// trigger backend deltas — explicitly re-fetch on hidden→visible.
function _refreshAfterResume() {
    if (typeof loadIdentities === 'function') loadIdentities();
    RS.invoke('api_announces').then(function(data) {
        if (Array.isArray(data) && typeof window !== 'undefined') {
            if (typeof announceCache !== 'undefined') announceCache = data;
        }
    }).catch(function() {});
}

// visibilitychange doesn't fire on initial visible state.
_postLifecycleForeground(_currentLifecycleForeground(), { source: 'initial', persisted: false });
_lifecycleWasHidden = document.hidden;

function _handleLifecycleChange() {
    var foreground = _currentLifecycleForeground();
    var nowVisible = !document.hidden;
    var lifecycleHandled = _postLifecycleForeground(foreground, { source: 'lifecycle', persisted: false });
    if (!window.__RATSPEAK_DESKTOP__ && nowVisible && _lifecycleWasHidden) {
        lifecycleHandled.then(function(handled) { if (handled) _refreshAfterResume(); });
    }
    _lifecycleWasHidden = !nowVisible;
}

document.addEventListener('visibilitychange', _handleLifecycleChange);
window.addEventListener('focus', _handleLifecycleChange);
window.addEventListener('blur', _handleLifecycleChange);

if (!window.__RATSPEAK_DESKTOP__) {

    // pageshow covers mobile Safari bfcache where visibilitychange may not fire.
    window.addEventListener('pageshow', function(e) {
        if (e.persisted) {
            _postLifecycleForeground(true, { source: 'pageshow', persisted: true }).then(function(handled) {
                if (handled) _refreshAfterResume();
            });
            _lifecycleWasHidden = false;
        }
    });
}

// This app's window shown or hidden (the shell's word; a hidden desktop window can still read
// document.hidden as false): hidden, animations pause (CSS) and periodic refreshes skip.
window.RS.windowShown = function() {
    return !document.documentElement.hasAttribute('data-window-hidden') && !document.hidden;
};
(function() {
    if (!window.__RATSPEAK_DESKTOP__) return;
    function apply(shown) {
        if (typeof shown !== 'boolean') return;
        var was = window.RS.windowShown();
        document.documentElement.toggleAttribute('data-window-hidden', !shown);
        if (shown && !was) window.dispatchEvent(new Event('rs-window-shown'));
    }
    Promise.resolve(window.RS.listen('window_shown', function(payload) { apply(payload && payload.shown); })).catch(function() {});
    // A focused window is on screen, whatever an earlier read said.
    window.addEventListener('focus', function() { apply(true); });
    Promise.resolve(window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke('host_state'))
        .then(function(state) {
            // A window that already has focus is on screen, even if a reload left the link unseen.
            var shown = state && state.window_shown;
            if (shown === false && typeof document.hasFocus === 'function' && document.hasFocus()) shown = true;
            apply(shown);
        }, function() {});
})();
