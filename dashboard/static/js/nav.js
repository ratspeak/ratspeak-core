var currentView = 'network';
// Every destination is a tab, in the tab bar's order.
var VIEWS = ['network', 'hosting', 'activity', 'identity', 'settings'];
var TAB_VIEWS = VIEWS;
var MORE_VIEWS = [];
var LANDING_VIEW = 'network';

function appLandingView() { return LANDING_VIEW; }

function reloadToAppLanding() {
    window.location.href = '/#' + LANDING_VIEW;
    window.location.reload();
}

function waitForServerAndReload(maxRetries, target) {
    var attempt = 0;
    function getDelay() {
        if (attempt <= 10) return 1000;
        if (attempt <= 20) return 1500;
        return 2000;
    }
    function tryReload() {
        attempt++;
        RS.invoke('api_version').then(function() {
            window.location.href = target;
            window.location.reload();
        }).catch(function() {
            if (attempt < maxRetries) {
                setTimeout(tryReload, getDelay());
            } else {
                window.location.href = target;
                window.location.reload();
            }
        });
    }
    // Cover the host restart and the runtime's start.
    setTimeout(tryReload, 6000);
}

// A view that is a list and a detail on a phone: Back closes the detail before leaving the view.
// Level: { pane, active(), close(), capture() -> token, restore(token), reset() }.
var VIEW_DETAIL_LEVELS = {
    settings: {
        pane: '#view-settings .settings-detail-pane',
        active: function() { return typeof isSettingsMobileDetailActive === 'function' && isSettingsMobileDetailActive(); },
        close: function() { if (typeof showSettingsMobileSectionIndex === 'function') showSettingsMobileSectionIndex(); },
        capture: function() { return typeof _settingsShownPanelId === 'string' && _settingsShownPanelId ? _settingsShownPanelId : null; },
        restore: function(panelId) {
            if (typeof selectSettingsSection === 'function') selectSettingsSection(panelId, { showMobileDetail: true, skipStore: true });
        },
        reset: function() { if (typeof showSettingsMobileSectionIndex === 'function') showSettingsMobileSectionIndex({ restoreFocus: false }); }
    },
    hosting: {
        pane: '#view-hosting .settings-detail-pane',
        active: function() { return !!(window.RS && RS.hosting && RS.hosting.detailActive()); },
        close: function() { if (window.RS && RS.hosting) RS.hosting.showIndex(); },
        capture: function() { return window.RS && RS.hosting ? RS.hosting.shown() : null; },
        restore: function(panelId) { if (window.RS && RS.hosting) RS.hosting.select(panelId, { showPhoneDetail: true, skipStore: true }); },
        reset: function() { if (window.RS && RS.hosting) RS.hosting.showIndex({ restoreFocus: false }); }
    }
};

function _activeViewDetail() {
    var level = VIEW_DETAIL_LEVELS[currentView];
    return level && level.active() ? level : null;
}

function _viewDetailSwipeActive() {
    return !!_activeViewDetail();
}

// Where each More destination was opened from, so Back returns there rather than to the last tab.
var _viewTrail = [];
var _viewTrailStarted = false;
var VIEW_TRAIL_MAX = 12;

function _recordViewTrail(fromView, toView, opts) {
    // The first switch is the landing, not a visit.
    if (!_viewTrailStarted) { _viewTrailStarted = true; return; }
    if (MORE_VIEWS.indexOf(toView) === -1) { _viewTrail = []; return; }
    for (var i = 0; i < _viewTrail.length; i++) {
        if (_viewTrail[i].view === toView) { _viewTrail.length = i; return; }
    }
    if (opts.back || fromView === toView) return;
    var level = VIEW_DETAIL_LEVELS[fromView];
    _viewTrail.push({ view: fromView, detail: level && level.active() ? level.capture() : null });
    if (_viewTrail.length > VIEW_TRAIL_MAX) _viewTrail.shift();
}

// A visit opens a view at its list; Back reopens the detail it was left on.
function _prepareViewDetail(viewId, opts) {
    var level = VIEW_DETAIL_LEVELS[viewId];
    _pendingDetailRestore = null;
    if (!level) return;
    if (opts.back && opts.detail != null) {
        level.restore(opts.detail);
        _pendingDetailRestore = { view: viewId, detail: opts.detail };
    } else {
        level.reset();
    }
}

// Hashes that predate the current view names.
var VIEW_ALIASES = {
    'propagation': 'hosting'
};

function _normalizeViewId(viewId) {
    var normalized = String(viewId || '').replace(/^#/, '');
    if (VIEW_ALIASES[normalized]) normalized = VIEW_ALIASES[normalized];
    if (VIEWS.indexOf(normalized) === -1) return null;
    return document.getElementById('view-' + normalized) ? normalized : null;
}

function _viewForNavigationSurface(viewId) {
    return _normalizeViewId(viewId);
}

function _resolveInitialView() {
    var hashView = _normalizeViewId(window.location.hash);
    if (hashView) return hashView;
    if (typeof isCompactLayout === 'function' && isCompactLayout()) return LANDING_VIEW;
    var saved = null;
    try { saved = localStorage.getItem('ratspeak_view'); } catch(e) {}
    return _normalizeViewId(saved) || LANDING_VIEW;
}

var _navTransitioning = false;
var _navInitialLoad = true;
var _mobileNavigationBlockedUntil = 0;

var TRANSITION_CLASSES = ['entering', 'exiting', 'slide-in-right', 'slide-out-left', 'slide-in-left', 'slide-out-right'];

var _prefersReducedMotion = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
if (window.matchMedia) {
    window.matchMedia('(prefers-reduced-motion: reduce)').addEventListener('change', function(e) {
        _prefersReducedMotion = e.matches;
    });
}

function _mobileBlockingOverlayOpen() {
    return !!document.querySelector(
        '.bottom-sheet.open, .bottom-sheet-overlay.active, .ui-modal:not([hidden]), .ui-pop, ' +
        '.modal-overlay.active, .action-popover.open, [class*="-scrim"].active'
    );
}

function _isMobileNavigationBlocked() {
    return isMobile() && (
        Date.now() < _mobileNavigationBlockedUntil ||
        _mobileBlockingOverlayOpen()
    );
}

function blockMobileNavigation(ms) {
    if (!isMobile()) return;
    var until = Date.now() + Math.max(0, ms || 0);
    if (until > _mobileNavigationBlockedUntil) _mobileNavigationBlockedUntil = until;
}

window.RS = window.RS || {};
window.RS.blockMobileNavigation = blockMobileNavigation;
window.RS.isMobileNavigationBlocked = _isMobileNavigationBlocked;

// One vibration setting for every app, stored in the host; this mirrors it.
var _hapticsEnabled = false;

function getHapticsEnabled() {
    return _hapticsEnabled;
}

function adoptHapticsEnabled(enabled) {
    _hapticsEnabled = enabled === true;
}

function setHapticsEnabled(enabled) {
    _hapticsEnabled = !!enabled;
    return RS.invoke('set_haptics_enabled', { enabled: _hapticsEnabled }).catch(function() {});
}

window.RS.haptics = window.RS.haptics || {};
window.RS.haptics.isEnabled = getHapticsEnabled;
window.RS.haptics.setEnabled = setHapticsEnabled;
window.getHapticsEnabled = getHapticsEnabled;
window.setHapticsEnabled = setHapticsEnabled;

// Accepts semantic names, duration-ish intensity numbers, or a vibration-style
// pattern array. Mobile routes through tauri-plugin-haptics on both iOS and
// Android; browser fallback uses navigator.vibrate.
function haptic(pattern) {
    if (!getHapticsEnabled()) return;
    if (!isTauriMobile()) {
        if (navigator.vibrate) {
            var fallback = _hapticFallbackPattern(pattern);
            if (fallback !== null) navigator.vibrate(fallback);
        }
        return;
    }
    _dispatchHaptic(pattern);
}

function _dispatchHaptic(pattern) {
    if (typeof pattern === 'string') {
        var named = _nameToHapticStep(pattern);
        if (named) _fireHapticStep(named);
        return;
    }
    if (typeof pattern === 'number') {
        var step = _patternToHaptic(pattern);
        if (step) _fireHapticStep(step);
        return;
    }
    if (Array.isArray(pattern)) {
        // [vibrate_ms, gap_ms, ...] — iOS lacks pattern-array native support,
        // so decompose into a setTimeout chain of single feedback calls.
        var t = 0;
        for (var i = 0; i < pattern.length; i += 2) {
            var dur = pattern[i];
            var gap = pattern[i + 1] || 0;
            if (dur > 0) {
                var step = _patternToHaptic(dur);
                if (step) setTimeout(_fireHapticStep.bind(null, step), t);
            }
            t += dur + gap;
        }
    }
}

function _nameToHapticStep(name) {
    switch (name) {
        case 'selection':
            return { kind: 'selection' };
        case 'light':
        case 'impactLight':
            return { kind: 'impact', payload: { style: 'light' } };
        case 'medium':
        case 'impactMedium':
            return { kind: 'impact', payload: { style: 'medium' } };
        case 'heavy':
        case 'impactHeavy':
            return { kind: 'impact', payload: { style: 'heavy' } };
        case 'success':
            return { kind: 'notify', payload: { type: 'success' } };
        case 'warning':
            return { kind: 'notify', payload: { type: 'warning' } };
        case 'error':
            return { kind: 'notify', payload: { type: 'error' } };
        default:
            return null;
    }
}

function _hapticFallbackPattern(pattern) {
    if (typeof pattern === 'number' || Array.isArray(pattern)) return pattern;
    if (typeof pattern !== 'string') return null;
    var map = (window.RS && RS.gestures && RS.gestures.HAPTIC_DURATION_MAP) || {};
    return typeof map[pattern] === 'number' ? map[pattern] : null;
}

// Boundaries: ≤12 light, ≤22 medium, ≤35 heavy, 40+ error.
function _patternToHaptic(ms) {
    if (ms <= 12)  return { kind: 'impact',  payload: { style: 'light'  } };
    if (ms <= 22)  return { kind: 'impact',  payload: { style: 'medium' } };
    if (ms <= 35)  return { kind: 'impact',  payload: { style: 'heavy'  } };
    return         { kind: 'notify', payload: { type: 'error' } };
}

function _fireHapticStep(step) {
    try {
        var method = step.kind === 'impact'    ? 'impact_feedback'
                   : step.kind === 'notify'    ? 'notification_feedback'
                   : step.kind === 'vibrate'   ? 'vibrate'
                   :                             'selection_feedback';
        var payload = step.payload || {};
        var result = _rsHapticsInvoke(method, payload);
        if (result && typeof result.catch === 'function') result.catch(function() {});
    } catch (e) { /* swallow — haptics never block a gesture */ }
}

function _cleanTransitionClasses(el) {
    TRANSITION_CLASSES.forEach(function(cls) { el.classList.remove(cls); });
}

function _focusView(viewEl) {
    if (!viewEl) return;
    requestAnimationFrame(function() {
        var target = viewEl.querySelector('.panel-header, h2, h3, [tabindex="-1"].view-focus-target');
        if (target) {
            target.setAttribute('tabindex', '-1');
            target.focus({ preventScroll: true });
        } else {
            viewEl.setAttribute('tabindex', '-1');
            viewEl.focus({ preventScroll: true });
        }
    });
}

function _animateViewSwitch(oldView, newView, transitionType) {
    if (!oldView || !newView || oldView === newView || !isCompactLayout()) {
        if (oldView) { oldView.classList.remove('active'); _cleanTransitionClasses(oldView); }
        if (newView) { newView.classList.add('active'); }
        return;
    }

    var enterCls, exitCls;
    if (transitionType === 'slide-right') {
        enterCls = 'slide-in-right';
        exitCls = 'slide-out-left';
    } else if (transitionType === 'slide-left') {
        enterCls = 'slide-in-left';
        exitCls = 'slide-out-right';
    } else {
        if (oldView) { oldView.classList.remove('active'); _cleanTransitionClasses(oldView); }
        if (newView) { newView.classList.add('active'); }
        return;
    }

    _navTransitioning = true;

    newView.classList.add('active', 'entering', enterCls);
    oldView.classList.add('exiting', exitCls);

    var cleaned = false;
    function cleanup() {
        if (cleaned) return;
        cleaned = true;
        oldView.classList.remove('active');
        _cleanTransitionClasses(oldView);
        _cleanTransitionClasses(newView);
        _navTransitioning = false;
        _focusView(newView);
    }

    newView.addEventListener('animationend', cleanup, { once: true });
    // Fallback if animationend is swallowed (background tab, reduced motion).
    setTimeout(cleanup, 350);
}

// The tray menu opens the window at a view, or at a new interface through the
// Network view's own way for that kind.
var APP_ROUTE_ADD_KINDS = ['tcp', 'ble', 'local', 'lora', 'host'];

function applyAppRoute(route) {
    if (!route || typeof route !== 'object') return;
    if (route.host) {
        var target = hostRouteTarget(route.host);
        return target ? applyAppRoute(target) : undefined;
    }
    if (route.confirm === 'turn_off') return confirmTurnOff();
    // Ratspeak's welcome: restore during setup, then the connect step.
    if (route.setup === 'restore') {
        if (typeof showSetupRestore === 'function') showSetupRestore();
        return;
    }
    // The window waits on the agreement; the route opens once it is accepted.
    if (typeof setupAgreementHolds === 'function' && setupAgreementHolds()) return holdSetupAgreementRoute(route);
    if (typeof needsSetup !== 'undefined' && needsSetup) return;
    if (route.tour === 'connect') {
        if (RS.connectTour) RS.connectTour.open();
        return;
    }
    if (!_normalizeViewId(route.view)) return;
    switchView(route.view);
    if (route.view === 'activity' && typeof route.message === 'string') {
        var message = /^([0-9a-f]{64})(\/retryable)?$/i.exec(route.message);
        if (message && typeof showMessageInActivity === 'function') {
            showMessageInActivity(message[1], { retryable: !!message[2], focusChip: true });
        }
    }
    if (route.view === 'settings' && route.section && typeof selectSettingsSection === 'function') {
        selectSettingsSection(route.section, { showMobileDetail: isCompactLayout() });
    }
    if (route.action === 'backup') revealActiveRecoveryPhraseWhenLoaded();
    if (route.action === 'export') exportActiveIdentityWhenLoaded();
    if (route.passkey && typeof _promptBleRnodePasskey === 'function') {
        _promptBleRnodePasskey(route.passkey);
    }
    // A phone waiting to pair, from this app's alert.
    if (route.share === 'pair' && RS.devices) RS.devices.showRequest();
    if (APP_ROUTE_ADD_KINDS.indexOf(route.add) !== -1 && RS.networkView &&
            typeof RS.networkView.openAdd === 'function') {
        RS.networkView.openAdd(route.add);
    }
}

// The identity list loads with its view; ask for the phrase once it has.
function revealActiveRecoveryPhraseWhenLoaded() {
    var started = Date.now();
    (function attempt() {
        var ready = typeof activeIdentity === 'function' && activeIdentity();
        if (ready && typeof viewActiveRecoveryPhrase === 'function') {
            viewActiveRecoveryPhrase();
        } else if (Date.now() - started < 5000) {
            setTimeout(attempt, 100);
        }
    })();
}

// An identity with no phrase on this device is backed up as a file instead.
function exportActiveIdentityWhenLoaded() {
    var started = Date.now();
    (function attempt() {
        var active = typeof activeIdentity === 'function' && activeIdentity();
        if (active && typeof exportIdentityBackup === 'function') {
            exportIdentityBackup(active.hash);
        } else if (Date.now() - started < 5000) {
            setTimeout(attempt, 100);
        }
    })();
}

// Turn off, from Settings and from the tray on Linux, where no native
// confirmation is certain to show. It names the apps that go offline. The
// app closes with the network: the desktop app exits, and Android stops its
// network service and finishes this window. With the network
// already off, the desktop app just closes.
function confirmTurnOff() {
    var desktop = !!window.__RATSPEAK_DESKTOP__;
    if (desktop && typeof hostState !== 'undefined' && hostState.state === 'absent') {
        RS.invoke('quit_app').catch(function() {});
        return null;
    }
    var busy = false;
    var built = RS.kit.dialog({
        title: 'Turn off Ratspeak Core?',
        size: 'sm',
        className: 'turn-off-dialog',
        body: '<p>' + escapeHtml(hostTurnOffMessage(hostOfflineAppNames(hostClients))) + '</p>',
        foot: '<button type="button" class="ui-btn ui-btn--quiet ui-desk-only" data-ui-close>Cancel</button>' +
            '<button type="button" class="ui-btn ui-btn--danger ui-btn--primary" data-turn-off>Turn off</button>',
        closeButton: false,
        focus: '.ui-dialog-foot [data-ui-close]',
        canClose: function() { return !busy; }
    });
    var button = built.q('[data-turn-off]');
    button.addEventListener('click', function() {
        if (busy) return;
        busy = true;
        button.disabled = true;
        button.textContent = 'Turning off…';
        RS.invoke(desktop ? 'quit_app' : 'host_stop').then(function() {
            busy = false;
            built.close(true);
            if (!desktop && window.RatspeakAndroid && typeof window.RatspeakAndroid.returnToRatspeak === 'function') {
                window.RatspeakAndroid.returnToRatspeak();
            }
        }, function(error) {
            busy = false;
            button.disabled = false;
            button.textContent = 'Turn off';
            showToast(toastErrorCopy(error, 'Couldn’t turn off the network'), 'toast-error', 5000);
        });
    });
    return built;
}

function takeAppRoute() {
    return RS.invoke('take_app_route').then(applyAppRoute).catch(function() {});
}

// Ratspeak's handoffs (request_app_route to this app): each route and its arg
// as a place in this window. The tray forwards them on the desktop; on Android
// the host's app_route arrives here directly.
var HOST_ROUTE_SETTINGS = {
    network: 'panel-settings-network',
    privacy: 'panel-settings-privacy',
    storage: 'panel-settings-storage',
    developer: 'panel-settings-developer',
    // Ratspeak's About hands off for Ratspeak Core updates.
    about: 'panel-settings-about'
};
var HOST_ROUTES = {
    setup: function(arg) { return arg === 'restore' ? { setup: 'restore' } : null; },
    identity: function(arg) { return arg === 'backup' ? { view: 'identity', action: 'backup' } : { view: 'identity' }; },
    hosting: function() { return { view: 'hosting' }; },
    connection: function() { return { view: 'network' }; },
    connections: function() { return { view: 'network' }; },
    connections_new: function(arg) {
        return APP_ROUTE_ADD_KINDS.indexOf(arg) !== -1 ? { view: 'network', add: arg } : { view: 'network' };
    },
    overview: function() { return { view: 'network' }; },
    message_activity: function(arg) {
        return typeof arg === 'string' ? { view: 'activity', message: arg } : { view: 'activity' };
    },
    path: function() { return { view: 'activity' }; },
    tour_connect: function() { return { tour: 'connect' }; },
    settings: function(arg) {
        // Hosting an inbox for others is this app's Hosting view.
        if (arg === 'offline_inbox') return { view: 'hosting' };
        return Object.prototype.hasOwnProperty.call(HOST_ROUTE_SETTINGS, arg)
            ? { view: 'settings', section: HOST_ROUTE_SETTINGS[arg] }
            : { view: 'settings' };
    }
};

function hostRouteTarget(payload) {
    if (!payload || typeof payload.route !== 'string' ||
            !Object.prototype.hasOwnProperty.call(HOST_ROUTES, payload.route)) return null;
    return HOST_ROUTES[payload.route](typeof payload.arg === 'string' ? payload.arg : null);
}

function applyHostRoute(payload) {
    if (!payload || payload.app !== 'network_app') return false;
    var target = hostRouteTarget(payload);
    if (!target) return false;
    applyAppRoute(target);
    return true;
}

RS.listen('app_route', function(payload) {
    if (typeof isTauriMobile === 'function' && isTauriMobile() && applyHostRoute(payload)) return;
    takeAppRoute();
});

// One selected look: the fill on the sidebar item (and you, on Identity); the accent tab on a phone.
function _markNavigation(viewId) {
    document.querySelectorAll('#sidebar .ui-nav-item[data-view]').forEach(function(item) {
        if (item.dataset.view === viewId) item.setAttribute('aria-current', 'page');
        else item.removeAttribute('aria-current');
    });
    document.querySelectorAll('#bottom-bar .ui-tab').forEach(function(tab) {
        if (tab.dataset.view === viewId) tab.setAttribute('aria-current', 'page');
        else tab.removeAttribute('aria-current');
    });
}

function switchView(viewId, opts) {
    viewId = _normalizeViewId(viewId) || LANDING_VIEW;
    if (viewId === currentView && !_navInitialLoad) return;
    if (_navTransitioning) return;

    opts = opts || {};
    var previousView = currentView;
    var oldEl = document.getElementById('view-' + previousView);
    var newEl = document.getElementById('view-' + viewId);

    var transitionType = 'fade';
    if (!_navInitialLoad && isCompactLayout()) {
        if (opts.transition) {
            transitionType = opts.transition;
        } else if (opts.back) {
            transitionType = 'slide-left';
        } else if (TAB_VIEWS.indexOf(viewId) !== -1 && TAB_VIEWS.indexOf(previousView) !== -1) {
            // Native-feeling tab-to-tab: no animation.
            transitionType = null;
        }
    }

    if (_navInitialLoad || transitionType === 'none') {
        transitionType = null;
    }

    _recordViewTrail(previousView, viewId, opts);
    _prepareViewDetail(viewId, opts);

    VIEWS.forEach(function(v) {
        var el = document.getElementById('view-' + v);
        if (el && el !== oldEl && el !== newEl) {
            el.classList.remove('active');
            _cleanTransitionClasses(el);
        }
    });

    if (transitionType && !_navInitialLoad) {
        _animateViewSwitch(oldEl, newEl, transitionType);
    } else {
        if (oldEl) { oldEl.classList.remove('active'); _cleanTransitionClasses(oldEl); }
        if (newEl) newEl.classList.add('active');
    }

    _markNavigation(viewId);
    // The host gate keeps Settings reachable while the network is stopped.
    document.body.dataset.view = viewId;

    // Dismiss keyboard so new view doesn't inherit stale focus/viewport.
    var active = document.activeElement;
    if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA')) {
        active.blur();
    }

    currentView = viewId;

    if (!opts.skipHistory) {
        var historyMethod = 'replaceState';
        if (opts.pushState) {
            historyMethod = 'pushState';
        } else if (TAB_VIEWS.indexOf(viewId) !== -1) {
            historyMethod = 'replaceState';
        }
        history[historyMethod]({ view: viewId }, '', '#' + viewId);
    }

    try { localStorage.setItem('ratspeak_view', viewId); } catch(e) {}

    // Defer lifecycle past animation so heavy renders don't fight outgoing frame.
    if (transitionType && !_navInitialLoad && newEl) {
        var _lcFired = false;
        function _fireLc() {
            if (_lcFired) return;
            _lcFired = true;
            if (currentView !== viewId) return;
            _fireViewLifecycle(viewId);
        }
        newEl.addEventListener('animationend', _fireLc, { once: true });
        setTimeout(_fireLc, 400);
    } else {
        _fireViewLifecycle(viewId);
    }
}

// `dirty`: the view's layout changed while hidden, so it re-measures on entry.
var VIEW_LIFECYCLE = {
    network: function() {
        if (typeof window.showNetworkStartupWarnings === 'function') window.showNetworkStartupWarnings();
        requestAnimationFrame(function() {
            if (typeof lastStats !== 'undefined' && lastStats && typeof renderNetworkOverview === 'function') {
                renderNetworkOverview(lastStats);
            }
        });
        if (typeof loadIdentities === 'function') loadIdentities();
        if (typeof renderMergedConnections === 'function') renderMergedConnections();
    },

    hosting: function() {
        if (typeof renderHostingView === 'function') renderHostingView();
    },

    identity: function() {
        if (typeof loadIdentities === 'function') loadIdentities();
    },

    settings: function() {
        if (typeof initThemeToggle === 'function') initThemeToggle();
        if (typeof initHapticsToggle === 'function') initHapticsToggle();
        if (typeof initSettingsSectionNav === 'function') initSettingsSectionNav();
        // Settings is opened through switchView(). Bind backend-backed
        // controls from the real navigation lifecycle so a native radio
        // change cannot look selected without being persisted.
        if (typeof initDeveloperModeToggle === 'function') initDeveloperModeToggle();
        if (typeof initWindowDecorationsToggle === 'function') initWindowDecorationsToggle();
        if (typeof initDiagnosticLogToggle === 'function') initDiagnosticLogToggle();
        if (typeof initLoginItemToggle === 'function') initLoginItemToggle();
        if (typeof initCloseBehaviorToggle === 'function') initCloseBehaviorToggle();
    }
};

function _fireViewLifecycle(viewId) {
    var dirty = !!_viewDirty[viewId];
    clearViewDirty(viewId);
    var handler = VIEW_LIFECYCLE[viewId];
    if (handler) handler(dirty);
    _restorePendingDetail(viewId);
}

// Settings' lifecycle reopens its index; a detail restored by Back wins.
var _pendingDetailRestore = null;

function _restorePendingDetail(viewId) {
    if (!_pendingDetailRestore || _pendingDetailRestore.view !== viewId) return;
    var pending = _pendingDetailRestore;
    _pendingDetailRestore = null;
    VIEW_DETAIL_LEVELS[viewId].restore(pending.detail);
}

function _closeOpenBottomSheet() {
    if (window.RS && RS.kit && RS.kit.closeMenu && document.querySelector('.ui-pop:not(.msg-menu)')) {
        RS.kit.closeMenu();
        return true;
    }
    var openSheets = document.querySelectorAll('.rs-sheet-shell.open, .bottom-sheet.open');
    if (openSheets.length) {
        var topSheet = openSheets[openSheets.length - 1];
        if (typeof topSheet._ratspeakDismiss === 'function') {
            topSheet._ratspeakDismiss();
            return true;
        }
    }
    return false;
}

function _pushCurrentHistoryAnchor() {
    history.pushState({ view: currentView }, '', '#' + currentView);
}

function _handleAppBackNavigation(opts) {
    opts = opts || {};
    var fromPopState = opts.source === 'popstate';
    var state = opts.state || null;

    if (_closeOpenBottomSheet()) {
        if (fromPopState) _pushCurrentHistoryAnchor();
        return true;
    }

    // Only the view on screen: a detail left open in a hidden view must not swallow Back.
    var detail = _activeViewDetail();
    if (detail) {
        detail.close();
        if (fromPopState) _pushCurrentHistoryAnchor();
        return true;
    }

    if (RS.viewStack && typeof RS.viewStack.depth === 'function' && RS.viewStack.depth() > 1) {
        RS.viewStack.pop();
        if (fromPopState) _pushCurrentHistoryAnchor();
        return true;
    }

    // Back returns to Network before it leaves the app.
    if (isCompactLayout() && currentView !== LANDING_VIEW) {
        switchView(LANDING_VIEW, { back: true, skipHistory: !!fromPopState });
        if (fromPopState) _pushCurrentHistoryAnchor();
        return true;
    }

    return false;
}

window.RS = window.RS || {};
window.RS.nav = { registerDetail: function(viewId, level) { VIEW_DETAIL_LEVELS[viewId] = level; } };
window.RS.handleAppBackNavigation = _handleAppBackNavigation;
window.RS.handleAndroidBack = function() {
    return _handleAppBackNavigation({ source: 'android' });
};

function _initHistoryNavigation() {
    // Anchor prevents a back-swipe from landing on about:blank.
    history.replaceState({ view: currentView, anchor: true }, '', '#' + currentView);

    window.addEventListener('popstate', function(e) {
        var state = e.state;

        if (_handleAppBackNavigation({ source: 'popstate', state: state })) {
            return;
        }

        if (state && state.view && VIEWS.indexOf(state.view) !== -1) {
            switchView(state.view, { skipHistory: true, back: true });
        } else {
            // Re-push anchor so the WebView doesn't exit on next back.
            history.pushState({ view: currentView, anchor: true }, '', '#' + currentView);
        }
    });
}

function initSidebarCollapse() {
    var btn = document.getElementById('sidebar-collapse-btn');
    var sidebar = document.getElementById('sidebar');
    if (!btn || !sidebar) return;

    // Narrow desktop windows, including small screens the shell zooms out, use the icon rail.
    var narrow = window.matchMedia
        ? window.matchMedia('(min-width: ' + (RS.config.MOBILE_BREAKPOINT + 1) + 'px) and (max-width: 879px)')
        : null;

    function stored() {
        try { return localStorage.getItem('rs-sidebar-collapsed') === '1'; } catch(e) { return false; }
    }

    function apply() {
        var isCollapsed = stored() || !!(narrow && narrow.matches);
        sidebar.classList.toggle('collapsed', isCollapsed);
        var label = isCollapsed ? 'Expand sidebar' : 'Collapse sidebar';
        btn.setAttribute('aria-label', label);
        btn.title = label;
    }

    apply();
    if (narrow) narrow.addEventListener('change', apply);
    btn.addEventListener('click', function() {
        var next = !sidebar.classList.contains('collapsed');
        try { localStorage.setItem('rs-sidebar-collapsed', next ? '1' : '0'); } catch(e) {}
        apply();
    });
}

var _bbDidLongPress = false;

// Set by long-press completion; settings.js's authoritative IPC completion
// handler reads it to render the burst where the gesture happened.
var _pendingAnnounceOrigin = null;

function initBottomBar() {
    var bar = document.getElementById('bottom-bar');
    if (!bar) return;

    bar.querySelectorAll('.ui-tab[data-view]').forEach(function(item) {
        item.addEventListener('click', function(e) {
            e.preventDefault();
            if (_isMobileNavigationBlocked()) {
                e.stopPropagation();
                return;
            }
            if (_bbDidLongPress) { _bbDidLongPress = false; return; }
            // Tap haptic comes from RS.gestures.attachRipple (RIPPLE_SELECTORS).
            var view = this.dataset.view;
            if (view) switchView(view);
        });
        item.addEventListener('keydown', function(e) {
            if (e.key === 'Enter' || e.key === ' ') {
                e.preventDefault();
                this.click();
            }
        });
    });

    var DURATION = RS.gestures.LONG_PRESS_BOTTOM_BAR_MS;
    var DELAY = RS.gestures.LONG_PRESS_BOTTOM_BAR_DELAY_MS;
    var THRESHOLD_PROGRESS = 0.9;
    var ARC_R = 55;
    var ARC_C = 2 * Math.PI * ARC_R;  // ~345.58

    function _easeOutCubic(t) { return 1 - Math.pow(1 - t, 3); }

    // Home-indicator inset: system swipe-home wins over long-press in that strip.
    // Read per touch; a resize listener forced a style pass on every IME step.
    function _sabPx() {
        return parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--sab')) || 0;
    }

    // Captured by closures so attachLongPress stays UI-agnostic.
    var ringEl = null;
    var arcEl = null;
    var saturated = false;

    function _disposeRing() {
        if (!ringEl) return;
        var stale = ringEl;
        ringEl = null;
        arcEl = null;
        saturated = false;
        // Only a visible ring (opacity:1 in onProgress) needs the cancel fade.
        if (stale.style.opacity === '1') {
            stale.classList.add('cancelling');
            setTimeout(function() { stale.remove(); }, 120);
        } else {
            stale.remove();
        }
    }

    RS.gestures.attachLongPress(bar, {
        duration: DURATION,
        delayMs: DELAY,
        // Skip when touch lands in the OS home-indicator strip or during setup.
        excludeZone: function(touch) {
            if (typeof _isSetupActive === 'function' && _isSetupActive()) return true;
            var sab = _sabPx();
            return sab > 0 && touch.clientY > window.innerHeight - sab;
        },
        // begin = at DELAY (ringProgress 0); almost = 70% through post-delay window.
        hapticStages: [
            { at: DELAY / DURATION,                                  level: 'light'  },
            { at: DELAY / DURATION + (1 - DELAY / DURATION) * 0.7,   level: 'medium' }
        ],
        onStart: function(e) {
            _bbDidLongPress = false;
            if (_prefersReducedMotion) return;
            var touch = e.touches[0];
            var ring = document.createElement('div');
            ring.className = 'hold-ring';
            ring.style.left = touch.clientX + 'px';
            ring.style.top = touch.clientY + 'px';
            ring.innerHTML =
                '<svg viewBox="0 0 120 120">' +
                    '<circle class="hold-ring-track" cx="60" cy="60" r="' + ARC_R + '"/>' +
                    '<circle class="hold-ring-arc" cx="60" cy="60" r="' + ARC_R + '" ' +
                        'stroke-dasharray="' + ARC_C + '" ' +
                        'stroke-dashoffset="' + ARC_C + '" ' +
                        'transform="rotate(-90 60 60)"/>' +
                '</svg>';
            document.body.appendChild(ring);
            ringEl = ring;
            arcEl = ring.querySelector('.hold-ring-arc');
            saturated = false;
        },
        onProgress: function(progress) {
            // Convert overall progress to ringProgress (0..1 over post-delay window).
            var ringProgress = Math.min(
                Math.max(0, (progress * DURATION - DELAY) / (DURATION - DELAY)),
                1
            );
            if (ringEl) {
                ringEl.style.opacity = '1';
                ringEl.style.setProperty('--hold-progress', _easeOutCubic(ringProgress));
            }
            if (arcEl) {
                // Linear time fill so the arc reads as a true progress meter.
                arcEl.setAttribute('stroke-dashoffset', String(ARC_C * (1 - ringProgress)));
            }
            if (!saturated && ringEl && ringProgress >= THRESHOLD_PROGRESS) {
                saturated = true;
                ringEl.classList.add('threshold-reached');
            }
        },
        onCancel: _disposeRing,
        onFire: function(touch) {
            _bbDidLongPress = true;

            // Staged hold already primed the gesture; fire with a firm, non-error pop.
            haptic('heavy');

            var hit = document.elementFromPoint(touch.clientX, touch.clientY);
            var bbItem = (hit && hit.closest) ? hit.closest('.ui-tab') : null;
            if (bbItem) {
                bbItem.classList.add('announcing');
                setTimeout(function() { bbItem.classList.remove('announcing'); }, 1500);
            }

            var origin = { el: bar, cx: touch.clientX, cy: touch.clientY, t: Date.now() };
            var fired = tryTriggerAnnounce();
            if (fired) {
                // settings.js plays the burst once the backend confirms success.
                _pendingAnnounceOrigin = origin;
            } else {
                // Frontend gate (rate-limit / no interface); dampened animation only.
                showAnnounceFailAnimation(origin.el, origin.cx, origin.cy);
            }
            _disposeRing();
        }
    });
}

function _wobbleCirclePath(r, seed) {
    var points = 8;
    var d = 'M';
    for (var i = 0; i <= points; i++) {
        var angle = (i % points) * (2 * Math.PI / points);
        var wobble = r * 0.06 * Math.sin(angle * 3 + seed * 2.3);
        var rr = r + wobble;
        var x = 60 + rr * Math.cos(angle);
        var y = 60 + rr * Math.sin(angle);
        if (i === 0) {
            d += x.toFixed(1) + ' ' + y.toFixed(1);
        } else {
            var prevAngle = ((i - 1) % points) * (2 * Math.PI / points);
            var prevWobble = r * 0.06 * Math.sin(prevAngle * 3 + seed * 2.3);
            var prevR = r + prevWobble;
            var step = 2 * Math.PI / points;
            var cpLen = (4 / 3) * Math.tan(step / 4);
            var cp1x = 60 + prevR * (Math.cos(prevAngle) - cpLen * Math.sin(prevAngle));
            var cp1y = 60 + prevR * (Math.sin(prevAngle) + cpLen * Math.cos(prevAngle));
            var cp2x = 60 + rr * (Math.cos(angle) + cpLen * Math.sin(angle));
            var cp2y = 60 + rr * (Math.sin(angle) - cpLen * Math.cos(angle));
            d += ' C' + cp1x.toFixed(1) + ' ' + cp1y.toFixed(1) +
                 ' ' + cp2x.toFixed(1) + ' ' + cp2y.toFixed(1) +
                 ' ' + x.toFixed(1) + ' ' + y.toFixed(1);
        }
    }
    return d + 'Z';
}

function showAnnounceAnimation(originEl, cx, cy) {
    if (!originEl || _prefersReducedMotion) return;
    if (cx === undefined || cy === undefined) {
        var rect = originEl.getBoundingClientRect();
        cx = rect.left + rect.width / 2;
        cy = rect.top + rect.height / 2;
    }

    originEl.classList.add('announcing');
    setTimeout(function() { originEl.classList.remove('announcing'); }, 1500);

    var overlay = document.createElement('div');
    overlay.className = 'announce-overlay';
    overlay.style.setProperty('--ring-cx', cx + 'px');
    overlay.style.setProperty('--ring-cy', cy + 'px');

    // 3 rings, each with a unique wobbly SVG path
    for (var i = 0; i < 3; i++) {
        var ring = document.createElement('div');
        ring.className = 'announce-ring';
        ring.style.animationDelay = (i * 0.2) + 's';

        var ns = 'http://www.w3.org/2000/svg';
        var svg = document.createElementNS(ns, 'svg');
        svg.setAttribute('viewBox', '0 0 120 120');
        var path = document.createElementNS(ns, 'path');
        path.setAttribute('d', _wobbleCirclePath(55, i));
        path.setAttribute('fill', 'none');
        path.setAttribute('stroke', 'var(--accent)');
        path.setAttribute('stroke-width', '2.5');
        svg.appendChild(path);
        ring.appendChild(svg);

        overlay.appendChild(ring);
    }

    document.body.appendChild(overlay);
    setTimeout(function() { overlay.remove(); }, 2500);
}

// Subdued ring + head-shake when announce is rejected (rate-limited / offline).
function showAnnounceFailAnimation(originEl, cx, cy) {
    if (!originEl || _prefersReducedMotion) return;
    if (cx === undefined || cy === undefined) {
        var rect = originEl.getBoundingClientRect();
        cx = rect.left + rect.width / 2;
        cy = rect.top + rect.height / 2;
    }

    originEl.classList.add('announce-rejected');
    setTimeout(function() { originEl.classList.remove('announce-rejected'); }, 500);

    var overlay = document.createElement('div');
    overlay.className = 'announce-overlay';
    overlay.style.setProperty('--ring-cx', cx + 'px');
    overlay.style.setProperty('--ring-cy', cy + 'px');

    var ring = document.createElement('div');
    ring.className = 'announce-ring announce-ring-dampened';

    var ns = 'http://www.w3.org/2000/svg';
    var svg = document.createElementNS(ns, 'svg');
    svg.setAttribute('viewBox', '0 0 120 120');
    var path = document.createElementNS(ns, 'path');
    path.setAttribute('d', _wobbleCirclePath(55, 0));
    path.setAttribute('fill', 'none');
    path.setAttribute('stroke', 'var(--text-muted)');
    path.setAttribute('stroke-width', '2');
    svg.appendChild(path);
    ring.appendChild(svg);
    overlay.appendChild(ring);

    document.body.appendChild(overlay);
    setTimeout(function() { overlay.remove(); }, 750);
}

// You, in the sidebar foot: the ring in your connection's colour and the
// word under your name (RS.kit.netStatus, as in Ratspeak and the tray).
var _shellAddress = '';
var _shellName = '';
var _shellNetworkStatus = null;
function renderShellIdentity(hash, name) {
    if (!hash) return;
    _shellName = name || 'Unnamed';
    _shellAddress = hash;
    var sidebarIcon = document.getElementById('sidebar-identity-icon');
    if (sidebarIcon) sidebarIcon.innerHTML = identityAvatar(hash, 32);
    var nameEl = document.getElementById('sidebar-identity-name');
    if (nameEl) nameEl.textContent = _shellName;
    var me = document.getElementById('sidebar-identity');
    if (me) me.setAttribute('aria-label', _shellName + ', open Identity');
    renderShellReach();
}

// The host's network_status while it runs; "Network is off" once it is gone.
function shellReachSummary() {
    var ns = RS.kit.netStatus;
    var host = typeof hostState !== 'undefined' ? hostState.state : 'connecting';
    if (host === 'absent' || host === 'version_mismatch') return ns.summary(ns.model(null, { absent: true }));
    if (!_shellNetworkStatus) return null;
    return ns.summary(ns.model(_shellNetworkStatus, { reconnecting: host !== 'ready' }));
}

function renderShellReach() {
    var me = document.getElementById('sidebar-identity');
    var word = document.getElementById('sidebar-reach-word');
    var ns = RS.kit && RS.kit.netStatus;
    if (!me || !word || !ns) return;
    var summary = shellReachSummary();
    var tone = summary ? summary.tone : 'muted';
    ['online', 'warning', 'muted', 'error'].forEach(function(t) { me.classList.toggle('is-reach-' + t, t === tone); });
    word.className = ns.tones[tone].word;
    word.textContent = summary ? summary.word : '';
    var tip = document.getElementById('sidebar-identity-tip');
    if (tip) tip.textContent = [_shellName, summary && summary.word].filter(Boolean).join(' · ');
}

function adoptShellNetworkStatus(status) {
    _shellNetworkStatus = status && typeof status === 'object' ? status : null;
    // Bluetooth Peer links whose device has not sent its name yet: Network lists them as a count.
    var unnamed = _shellNetworkStatus && _shellNetworkStatus.ble ? Number(_shellNetworkStatus.ble.unnamed || 0) : 0;
    if (unnamed !== (window._blePeerUnnamed || 0)) {
        window._blePeerUnnamed = unnamed;
        if (typeof window._refreshBlePeerSectionState === 'function') window._refreshBlePeerSectionState();
    }
    renderShellReach();
}

function refreshShellReach() {
    return RS.invoke('api_network_status').then(adoptShellNetworkStatus, function() { renderShellReach(); });
}

RS.listen('network_status', adoptShellNetworkStatus);
// A Bluetooth Peer timer counts down in the word; a hidden window catches up when it shows.
setInterval(function() { if (RS.windowShown()) renderShellReach(); }, 30000);
window.addEventListener('rs-window-shown', function() { renderShellReach(); });

window.RS = window.RS || {};
RS.shell = { setIdentity: renderShellIdentity };

// Wires swipe-down + overlay-tap dismissal in one call.
function initSheetSwipeDismiss(sheetId, overlayId, closeFn) {
    var sheet = document.getElementById(sheetId);
    if (!sheet) return;
    var overlay = overlayId ? document.getElementById(overlayId) : null;
    var close = closeFn || function() {};
    sheet._ratspeakDismiss = close;
    if (overlay && !overlay._sheetDismissWired) {
        overlay.addEventListener('click', close);
        overlay._sheetDismissWired = true;
    }
    return RS.gestures.attachDragDismiss(sheet, {
        axis: 'y',
        blockIfScrolled: true,
        parallaxOverlay: overlay,
        onCommit: close
    });
}

var _keyboardStableTimer = null;
var _focusedFieldRevealFrame = null;
var _maxViewportHeight = 0;
// A viewport unchanged for this long has finished a multi-step IME resize.
var KEYBOARD_SETTLE_MS = 100;

function _visualViewportGeometry(visualHeight, offsetTop, pageTop, bodyTop, scrollTop) {
    var normalizedScroll = Math.max(0, Number(scrollTop) || 0);
    var reportedOffset = Math.max(0, Number(offsetTop) || 0);
    var pageOffset = Math.max(0, (Number(pageTop) || 0) - normalizedScroll);
    var renderedBodyOffset = Math.max(0, -(Number(bodyTop) || 0) - normalizedScroll);
    return {
        height: Math.max(0, Number(visualHeight) || 0),
        offset: Math.max(reportedOffset, pageOffset, renderedBodyOffset)
    };
}

function _keyboardViewportMetrics(innerHeight, visualHeight, offsetTop, maxViewportHeight) {
    var keyboardHeight = innerHeight - visualHeight;
    var heightDrop = maxViewportHeight > 0 ? maxViewportHeight - visualHeight : 0;
    var open = keyboardHeight > 150 || heightDrop > 150;
    return {
        open: open,
        inset: open ? Math.max(0, innerHeight - visualHeight - (offsetTop || 0)) : 0
    };
}

// The layout height fixed sheets sit in. iOS never shrinks it for the keyboard, but as the
// composer takes focus WKWebView briefly reports innerHeight at the shrunk height and sends no
// event when it recovers, so measure from the full height there. Elsewhere the layout really shrinks.
function _sheetLayoutHeight(innerHeight, maxViewportHeight, ios) {
    return ios ? Math.max(innerHeight, maxViewportHeight || 0) : innerHeight;
}

// IME resizes come in steps: open on the first past the threshold, close at full height or once settled.
function _keyboardOpenAfterResize(wasOpen, innerHeight, visualHeight, maxViewportHeight, settled) {
    if (_keyboardViewportMetrics(innerHeight, visualHeight, 0, maxViewportHeight).open) return true;
    return wasOpen && !settled && visualHeight < maxViewportHeight - 1;
}

// A root custom property write restyles the whole page; the inline read is free.
function _setRootStyleProperty(name, value) {
    var style = document.documentElement.style;
    if (style.getPropertyValue(name) !== value) style.setProperty(name, value);
}

function _revealFocusedSheetField(el) {
    if (!el || document.activeElement !== el) return;
    var sheet = el.closest && el.closest('.bottom-sheet.open');
    if (!sheet) {
        el.scrollIntoView({ block: 'nearest', behavior: 'auto' });
        return;
    }

    var scrollOwner = el.closest('.bottom-sheet-body') || sheet;
    var ownerRect = scrollOwner.getBoundingClientRect();
    var fieldRect = el.getBoundingClientRect();
    var visibleBottom = window.visualViewport
        ? window.visualViewport.offsetTop + window.visualViewport.height
        : window.innerHeight;
    var ownerBottom = Math.min(ownerRect.bottom, visibleBottom);
    var edge = parseFloat(
        getComputedStyle(document.documentElement).getPropertyValue('--space-6')
    ) || 0;
    if (fieldRect.bottom > ownerBottom - edge) {
        scrollOwner.scrollTop += fieldRect.bottom - ownerBottom + edge;
    } else if (fieldRect.top < ownerRect.top + edge) {
        scrollOwner.scrollTop -= ownerRect.top + edge - fieldRect.top;
    }
}

function _scheduleFocusedFieldReveal(el) {
    if (_focusedFieldRevealFrame) cancelAnimationFrame(_focusedFieldRevealFrame);
    _focusedFieldRevealFrame = requestAnimationFrame(function() {
        _focusedFieldRevealFrame = null;
        _revealFocusedSheetField(el);
    });
}

function initKeyboardDetection() {
    var bar = document.getElementById('bottom-bar');
    document.documentElement.setAttribute(
        'data-keyboard-platform',
        isIOS() ? 'ios' : (isAndroid() ? 'android' : 'other')
    );
    if (!window.visualViewport) return;

    var _prevKeyboardOpen = false;
    var _viewportFrame = null;
    var _viewportFramePending = false;
    var _viewportOffsetTop = window.visualViewport.offsetTop;

    function setKeyboardOpen(open) {
        if (open === _prevKeyboardOpen) return;
        _prevKeyboardOpen = open;
        if (bar) bar.classList.toggle('keyboard-open', open);
        document.documentElement.classList.toggle('keyboard-open', open);
    }

    // Android: IME padding resizes WebView; geometry is read before any write.
    // Other inputs leave --app-height alone while the keyboard is up, so nothing reflows.
    function applyViewport(settled) {
        var currentHeight = window.visualViewport.height;
        var innerHeight = window.innerHeight;
        if (currentHeight > _maxViewportHeight) _maxViewportHeight = currentHeight;
        var keyboardOpen = _keyboardOpenAfterResize(
            _prevKeyboardOpen, innerHeight, currentHeight, _maxViewportHeight, settled);
        if (isMobile() && !keyboardOpen) _setRootStyleProperty('--app-height', currentHeight + 'px');
        setKeyboardOpen(keyboardOpen);

        clearTimeout(_keyboardStableTimer);
        if (!settled) {
            _keyboardStableTimer = setTimeout(function() { applyViewport(true); }, KEYBOARD_SETTLE_MS);
        }
    }

    // Apply in the event (a rAF paints a frame of old layout at the new size); coalesce the rest.
    function scheduleViewport() {
        if (_viewportFrame !== null) {
            _viewportFramePending = true;
            return;
        }
        applyViewport(false);
        _viewportFrame = requestAnimationFrame(function() {
            _viewportFrame = null;
            if (!_viewportFramePending) return;
            _viewportFramePending = false;
            applyViewport(false);
        });
    }

    function onResize() {
        if (!isIOS()) {
            scheduleViewport();
            return;
        }
        var vv = window.visualViewport;
        var currentHeight = vv.height;
        if (currentHeight > _maxViewportHeight) _maxViewportHeight = currentHeight;

        var documentScroll = Math.max(
            Number(window.scrollY) || 0,
            Number(document.documentElement.scrollTop) || 0
        );
        var bodyRect = document.body.getBoundingClientRect();
        var visualGeometry = _visualViewportGeometry(
            currentHeight,
            vv.offsetTop,
            vv.pageTop,
            bodyRect.top,
            documentScroll
        );

        // WKWebView can report offsetTop late, so use the effective
        // rendered offset when anchoring fixed sheets.
        var keyboardMetrics = _keyboardViewportMetrics(
            _sheetLayoutHeight(window.innerHeight, _maxViewportHeight, true),
            currentHeight,
            visualGeometry.offset,
            _maxViewportHeight
        );
        var keyboardOpen = keyboardMetrics.open;

        // Fixed sheets are laid out against WKWebView's layout viewport,
        // while the keyboard reduces the visual viewport. Publish both
        // measurements so every form sheet can stay above the IME.
        document.documentElement.style.setProperty('--visual-viewport-height', currentHeight + 'px');
        document.documentElement.style.setProperty('--visual-viewport-top', visualGeometry.offset + 'px');
        document.documentElement.style.setProperty('--keyboard-inset', keyboardMetrics.inset + 'px');
        if (!keyboardOpen) document.documentElement.style.setProperty('--app-height', currentHeight + 'px');

        if (keyboardOpen) {
            if (bar) bar.classList.add('keyboard-open');
            document.documentElement.classList.add('keyboard-open');
            var active = document.activeElement;
            if (active && active.closest && active.closest('.bottom-sheet.open')) {
                _scheduleFocusedFieldReveal(active);
            }
        } else {
            if (bar) bar.classList.remove('keyboard-open');
            document.documentElement.classList.remove('keyboard-open');
        }
        _prevKeyboardOpen = keyboardOpen;
    }

    window.visualViewport.addEventListener('resize', onResize);
    if (isIOS()) window.addEventListener('resize', onResize);
    window.visualViewport.addEventListener('scroll', function() {
        if (!isIOS()) {
            // A scroll without an offset change cannot move anything fixed.
            var offsetTop = window.visualViewport.offsetTop;
            if (offsetTop === _viewportOffsetTop) return;
            _viewportOffsetTop = offsetTop;
            scheduleViewport();
            return;
        }
        onResize();
    });
    if (isIOS()) onResize();
    else applyViewport(true);

    // Rotating with the keyboard up leaves the layout half-resized.
    window.addEventListener('orientationchange', function() {
        _maxViewportHeight = 0;
        var active = document.activeElement;
        if (active && (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA')) {
            active.blur();
        }
        setTimeout(function() {
            if (window.visualViewport) {
                var h = window.visualViewport.height;
                _maxViewportHeight = h;
                document.documentElement.style.setProperty('--app-height', h + 'px');
            }
        }, 400);
    });

    // Search fields float above the keyboard already; sheet fields keep
    // themselves above it; other inputs scrollIntoView.
    document.addEventListener('focusin', function(e) {
        var el = e.target;
        if (el.tagName !== 'INPUT' && el.tagName !== 'TEXTAREA') return;
        if (el.closest('.ui-pane-search')) return;

        if (el.closest('.modal, .bottom-sheet')) {
            if (isIOS()) {
                _scheduleFocusedFieldReveal(el);
            } else {
                setTimeout(function() {
                    el.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
                }, 150);
            }
            return;
        }

        if (isIOS()) {
            requestAnimationFrame(function() {
                el.scrollIntoView({ block: 'nearest', behavior: 'auto' });
            });
        } else {
            setTimeout(function() {
                el.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
            }, 300);
        }
    });
}

// What a back swipe closes, as Back would: an open detail, then the view stack. Null when there
// is nothing to close or something sits in front of the page.
function _backSwipeSurface() {
    if (!isCompactLayout() || _isMobileNavigationBlocked() || _navTransitioning) return null;
    if (typeof _isSetupActive === 'function' && _isSetupActive()) return null;
    var detail = _activeViewDetail();
    if (detail) {
        var pane = document.querySelector(detail.pane);
        return pane ? { top: pane, under: _splitPaneBeside(pane), commit: function() { detail.close(); } } : null;
    }
    var below = RS.viewStack && typeof RS.viewStack.below === 'function' ? RS.viewStack.below() : null;
    var view = below && document.getElementById('view-' + currentView);
    if (!view) return null;
    return {
        top: view,
        under: document.getElementById('view-' + below.viewId),
        commit: function() { RS.viewStack.pop({ transition: 'none' }); }
    };
}

// The list a phone's detail covers: the kit split's pane beside it.
function _splitPaneBeside(detail) {
    var siblings = detail.parentElement ? detail.parentElement.children : [];
    for (var i = 0; i < siblings.length; i++) {
        if (siblings[i] !== detail && siblings[i].classList.contains('ui-pane')) return siblings[i];
    }
    return null;
}

// A swipe right from the leading edge, or from anywhere on the page, goes back (a Settings section
// or an identity to its list, a pushed view to the one beneath).
function initViewDetailSwipeBack() {
    if (!isTouchDevice()) return;
    RS.gestures.attachBackSwipe({
        resolve: _backSwipeSurface,
        systemEdges: isAndroid(),
        hapticAt: { commit: 'selection' }
    });
}

function initTabSwipe() {
    if (!isTouchDevice()) return;

    RS.gestures.attachSwipe(document, {
        direction: 'horizontal',
        edgeMargin: RS.gestures.EDGE_MARGIN_TAB_SWIPE_PX,
        distanceThreshold: RS.gestures.SWIPE_DISTANCE_PX,
        skipIf: function(e) {
            if (!isCompactLayout()) return true;
            if (typeof _isSetupActive === 'function' && _isSetupActive()) return true;
            if (_isMobileNavigationBlocked()) return true;
            if (_navTransitioning) return true;
            if (_viewDetailSwipeActive()) return true;
            if (RS.viewStack && typeof RS.viewStack.depth === 'function' && RS.viewStack.depth() > 1) return true;
            if (e.target.closest('button, a, input, select, .selector-badge')) return true;
            return false;
        },
        onCommit: function(_target, dx) {
            var nextIdx = VIEWS.indexOf(currentView) + (dx < 0 ? 1 : -1);
            if (nextIdx < 0 || nextIdx >= VIEWS.length) return;
            haptic('selection');
            switchView(VIEWS[nextIdx]);
        }
    });
}

// The phone's top inset takes the colour of the surface beneath it. Named here, not through
// :has(): iOS 27 WebKit keeps a :has() match from the previous view.
function initTopInsetSurface() {
    var layout = document.querySelector('.app-layout');
    var main = document.querySelector('.main-content');
    if (!layout || !main || typeof MutationObserver !== 'function') return;
    var pending = false;
    function update() {
        pending = false;
        var view = main.querySelector('.view.active');
        var surface = 'page';
        if (view && view.querySelector('.ui-split > .ui-detail.is-open')) surface = 'panel';
        else if (view && view.querySelector('.ui-split > .ui-pane')) surface = 'workspace';
        if (layout.dataset.topSurface !== surface) layout.dataset.topSurface = surface;
    }
    new MutationObserver(function() {
        if (pending) return;
        pending = true;
        (window.requestAnimationFrame || setTimeout)(update);
    }).observe(main, { subtree: true, attributes: true, attributeFilter: ['class'] });
    update();
}

document.addEventListener('DOMContentLoaded', function() {
        if (isTauriMobile()) document.documentElement.dataset.nativeMobile = 'true';
    var initialView = _resolveInitialView();
    // Destinations whose screen is not in this build stay out of the navigation.
    document.querySelectorAll('#sidebar [data-view], #bottom-bar [data-view]').forEach(function(item) {
        if (!document.getElementById('view-' + item.dataset.view)) item.hidden = true;
    });
    document.querySelectorAll('#sidebar .ui-nav-item[data-view]').forEach(function(item) {
        item.addEventListener('click', function(e) {
            e.preventDefault();
            switchView(this.dataset.view);
        });
    });

    initSidebarCollapse();
    initBottomBar();
    initKeyboardDetection();
    RS.gestures.attachRipple(document, {
        selectors: RS.gestures.RIPPLE_SELECTORS,
        hapticOnTap: 'light'
    });
    initViewDetailSwipeBack();
    initTabSwipe();

    if (typeof needsSetup !== 'undefined' && needsSetup) {
        _initHistoryNavigation();
        return;
    }

    initTopInsetSurface();
    switchView(initialView);
    _initHistoryNavigation();

    _navInitialLoad = false;
    takeAppRoute();
    var held = typeof takeHeldAgreementRoute === 'function' ? takeHeldAgreementRoute() : null;
    if (held) applyAppRoute(held);
});
