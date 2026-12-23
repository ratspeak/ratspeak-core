var needsSetup = false;
// Set from the click that creates this window's identity: its step fades in later.
var setupCreatingHere = false;
// Ratspeak's welcome opened setup to restore: once an identity results, the
// window returns to the tray and Ratspeak carries on.
var setupRoutedFromRatspeak = false;
var SETUP_RECOVERY_PHRASE_WORDS = 12;
var setupRecoveryMnemonic = '';
var setupRecoveryIdentity = '';

// Each row of a progress list shows as running at least this long before it
// turns Done, and the list holds this long after its last Done, so work that
// finished early still ticks row by row and never just flashes. A minimum,
// never an addition to real work.
var SETUP_STEP_MIN_MS = 600;
var SETUP_START_POLL_MS = 150;
var SETUP_START_GIVE_UP_MS = 60000;
// The announce stamp shows its seconds from this long, and Continue from this long, after its row starts.
var SETUP_STAMP_SECONDS_MS = 2000;
var SETUP_STAMP_SLOW_MS = 3000;

// The app asks for notification permission once per install by itself, for its
// own alerts (an RNode PIN, a connection that could not start):
// during first run, or on the first launch of an install that predates the
// ask. Every later ask is the person's, from Settings.
var SETUP_NOTIFICATION_ASK_KEY = 'ratspeak_notification_prompt_settled';

function _setupNotificationAskSettled() {
    if (typeof _mobileNotificationPermissionWasRequested === 'function' &&
            _mobileNotificationPermissionWasRequested()) return true;
    try { return localStorage.getItem(SETUP_NOTIFICATION_ASK_KEY) === '1'; }
    catch (_) { return false; }
}

// Resolves once the request is issued, not answered, so startup never waits on it.
function requestNotificationPermissionOnce() {
    if (typeof isTauriMobile !== 'function' || !isTauriMobile()) return Promise.resolve(false);
    if (typeof rsNotify === 'undefined' || !rsNotify.available()) return Promise.resolve(false);
    if (_setupNotificationAskSettled()) return Promise.resolve(false);
    try { localStorage.setItem(SETUP_NOTIFICATION_ASK_KEY, '1'); } catch (_) {}
    return RS.invoke('api_notification_settings').then(function(data) {
        if (!data || data.enabled !== true) return false;
        rsNotify.setEnabled(true);
        return rsNotify.permissionState().then(function(state) {
            if (state !== 'prompt') return false;
            rsNotify.requestPermission();
            return true;
        });
    }).catch(function() { return false; });
}

// Steps a phone's screen reader is taken to as well; their titles bring up no keyboard.
var SETUP_TITLE_FOCUS_ON_PHONES = ['setup-step-agreement', 'setup-step-vpn-off', 'setup-step-ready', 'setup-step-alerts', 'setup-step-arrived', 'setup-step-on'];

function dismissSetupKeyboard() {
    var input = document.getElementById('setup-display-name');
    if (input && typeof input.blur === 'function') input.blur();
}

function transitionStep(hideEl, showEl, callback) {
    var FADE_OUT = 200;
    var FADE_IN = 280;
    if (hideEl) hideEl.classList.add('setup-fade-out');
    setTimeout(function() {
        if (hideEl) { hideEl.style.display = 'none'; hideEl.classList.remove('setup-fade-out'); }
        if (showEl) {
            showEl.style.display = 'block';
            showEl.classList.add('setup-fade-in');
            var title = showEl.querySelector('.solo-title');
            if (title && (!isMobile() || SETUP_TITLE_FOCUS_ON_PHONES.indexOf(showEl.id) !== -1)) title.focus({ preventScroll: true });
            setTimeout(function() {
                showEl.classList.remove('setup-fade-in');
                if (callback) callback();
            }, FADE_IN);
        } else if (callback) {
            callback();
        }
    }, hideEl ? FADE_OUT : 0);
}

function visibleSetupStep() {
    var visible = null;
    document.querySelectorAll('#view-setup .setup-step').forEach(function(step) {
        if (!visible && step.style.display !== 'none') visible = step;
    });
    return visible;
}

// Settles once this page knows whether it is set up, so other checks never race the first run or the agreement.
var setupSettledResolve = null;
var setupSettled = new Promise(function(resolve) { setupSettledResolve = resolve; });

function checkSetupStatus() {
    return RS.invoke('api_setup_status').then(applySetupStatus, function() {
        return RS.invoke('host_state').then(null, function() { return null; }).then(awaitSetupStatus);
    });
}

function applySetupStatus(data) {
    var due = data.needs_setup ? null : setupAgreementPlan().variant;
    var resume = takeSetupPath();
    if (data.needs_setup) {
        needsSetup = true;
        enterSetupMode();
        if (resume) chooseSetupPath(resume);
        else if (setupOnPhone()) RS.invoke('ratspeak_handover').then(function(handover) {
            showSetupWelcome(handover, true);
        }, function() {});
    } else if (due) {
        // Set up before this app asked: the agreement holds the window; the network keeps running.
        showSetupAgreementGate(due === 'first' ? 'existing' : due);
    } else if (resume === 'handover' || takeSetupArrival()) {
        // The host took Ratspeak's profile whole as it started.
        startSetupArrival();
    } else {
        document.body.classList.remove('setup-active');
        // Installs from before the one-time ask get it once, here.
        requestNotificationPermissionOnce();
        checkClientAlertPermission();
    }
    document.body.classList.remove('checking-setup');
}

// A status the host did not answer is unknown, never "set up": the page stays covered and asks again
// on the next ready, and meanwhile while a host still reads attached (a link between connections).
// A host that is away leaves the page to the service gate; its return asks again.
var SETUP_STATUS_RETRY_MS = 1000;
var SETUP_STATUS_RETRY_MAX_MS = 5000;
var _setupStatusWait = null;

function awaitSetupStatus(state) {
    if (!_setupStatusWait) {
        var wait = _setupStatusWait = { timer: null, delay: SETUP_STATUS_RETRY_MS, asking: false, done: null };
        wait.promise = new Promise(function(resolve) { wait.done = resolve; });
    }
    noteHostForSetupStatus(state);
    return _setupStatusWait.promise;
}

// arrived: a state the host just reported, whose ready is worth asking at once.
function noteHostForSetupStatus(state, arrived) {
    var wait = _setupStatusWait;
    if (!wait || wait.asking) return;
    clearTimeout(wait.timer);
    var current = state && state.state;
    if (current === 'absent' || current === 'version_mismatch') {
        document.body.classList.remove('checking-setup');
    } else if (current === 'ready' || current === 'starting' || current === 'switching') {
        wait.timer = setTimeout(retrySetupStatus, arrived && current === 'ready' ? 0 : wait.delay);
    }
}

function retrySetupStatus() {
    var wait = _setupStatusWait;
    if (!wait || wait.asking) return;
    wait.asking = true;
    RS.invoke('api_setup_status').then(function(data) {
        _setupStatusWait = null;
        applySetupStatus(data);
        wait.done();
    }, function() {
        wait.asking = false;
        wait.delay = Math.min(wait.delay * 2, SETUP_STATUS_RETRY_MAX_MS);
        return RS.invoke('host_state').then(null, function() { return null; }).then(noteHostForSetupStatus);
    });
}

// ---- The first-run agreement ----
// This app asks once for its own: "Your data" and the three documents, each opened before Agree
// works, between the welcome's choice and the chosen path. The record (each document's version)
// lives in this app's preferences, so it answers before any host runs: on iOS the step comes
// before the first Start and so before the system's VPN prompt.

var SETUP_AGREEMENT_LEADS = {
    first: 'No analytics, no ads, and no overreach. These explain the rest.',
    rest: 'You’ve already agreed to the rest in Ratspeak.',
    existing: 'No analytics, no ads, and no overreach. We care about privacy.'
};
var SETUP_AGREEMENT_IOS_NEXT = 'Next, iOS asks to add Ratspeak Core’s VPN.';
// The path chosen before iOS's prompt, kept across the reload a starting host brings.
var SETUP_PATH_KEY = 'ratspeak_setup_path';
var SETUP_HELD_ROUTE_KEY = 'ratspeak_agreement_route';
// A Start whose prompt never reported back shows the off step after this long; a later Allow still continues.
var SETUP_VPN_GIVE_UP_MS = 20000;
var setupAgreement = { load: null, accepted: null, elsewhere: null, viewed: {}, gate: '', start: null, lastPath: '', welcome: '' };
// iOS before its first Start: no host serves, so the welcome and the agreement draw without one.
var setupHostless = false;

function setupOnIos() {
    return typeof isTauriMobile === 'function' && isTauriMobile() && typeof isIOS === 'function' && isIOS();
}

function setupOnAndroid() {
    return typeof isTauriMobile === 'function' && isTauriMobile() && typeof isAndroid === 'function' && isAndroid();
}

function setupOnPhone() {
    return setupOnIos() || setupOnAndroid();
}


function loadSetupAgreement() {
    if (!setupAgreement.load) {
        setupAgreement.load = RS.invoke('agreement_state').then(function(reply) {
            var accepted = reply && reply.accepted;
            setupAgreement.accepted = accepted && typeof accepted === 'object' ? accepted : null;
            // What Ratspeak already asked for; it never stands for this app's own acceptance, which a host needs.
            setupAgreement.elsewhere = (reply && reply.elsewhere) || null;
        }, function() {
            setupAgreement.accepted = null;
        });
    }
    return setupAgreement.load;
}

function setupAgreementDocs() {
    return RS.legal && typeof RS.legal.agreement === 'function' ? RS.legal.agreement() : [];
}

function setupAgreementPlan() {
    var docs = setupAgreementDocs();
    return RS.kit.agreement.plan(docs, RS.kit.agreement.held(docs, setupAgreement.accepted, setupAgreement.elsewhere));
}

// True while the window waits on Agree (Before you continue, Updated policies).
function setupAgreementHolds() {
    return !!setupAgreement.gate;
}

function openSetupAgreementDocument(id, changed) {
    return new Promise(function(resolve) {
        var shown = [];
        var sheet = RS.legal && typeof RS.legal.open === 'function' && RS.legal.open(id, {
            changed: changed,
            onView: function(docId) { if (shown.indexOf(docId) === -1) shown.push(docId); },
            onClose: function() { resolve(shown); }
        });
        if (!sheet) {
            if (typeof showToast === 'function') showToast('This document could not be opened.', 'toast-error', 5000);
            resolve([]);
        }
    });
}

function acceptSetupAgreement(docs) {
    var documents = RS.kit.agreement.record(docs);
    return RS.invoke('accept_agreement', { documents: documents }).then(function(reply) {
        setupAgreement.accepted = (reply && reply.accepted) || { documents: documents };
    });
}

// variant: first (the welcome's choice), existing or update (the window waits); proceed runs after the save.
function renderSetupAgreement(variant, proceed) {
    var docs = setupAgreementDocs();
    var plan = setupAgreementPlan();
    var update = variant === 'update';
    var rest = variant === 'rest';
    var prompt = setupHostless && (variant === 'first' || rest);
    // Someone who used the app before reads what changed since; a new person does not.
    var changed = update ? plan.updated : variant === 'existing'
        ? docs.filter(function(doc) { return !!doc.change; }).map(function(doc) { return doc.id; }) : [];
    return RS.kit.agreement({
        root: document.getElementById('setup-step-agreement'),
        variant: variant,
        rows: rest ? docs.filter(function(doc) { return plan.required.indexOf(doc.id) !== -1; }) : docs,
        required: update ? plan.required : null,
        updated: update ? plan.updated : [],
        viewed: setupAgreement.viewed,
        lead: update ? RS.kit.agreement.updateLead(docs, plan.updated) : SETUP_AGREEMENT_LEADS[variant],
        // The 18 or older line and the Terms were agreed to in Ratspeak.
        consent: rest ? '' : null,
        label: rest ? 'Continue' : '',
        next: prompt && setupOnIos() ? SETUP_AGREEMENT_IOS_NEXT : '',
        busy: prompt ? (setupOnIos() ? 'Turning on…' : 'Starting…') : '',
        // The first run goes back to the welcome's choice; nothing has been created yet.
        back: !setupAgreement.gate && (variant === 'first' || rest),
        onBack: function() {
            transitionStep(document.getElementById('setup-step-agreement'), setupWelcomeStep());
        },
        open: function(id) { return openSetupAgreementDocument(id, changed); },
        agree: function() {
            return acceptSetupAgreement(docs).then(proceed);
        }
    });
}

function showSetupAgreementGate(variant) {
    setupAgreement.gate = variant;
    document.body.classList.add('setup-active');
    var sidebar = document.getElementById('sidebar');
    if (sidebar) sidebar.style.display = 'none';
    var bottomBar = document.getElementById('bottom-bar');
    if (bottomBar) bottomBar.style.display = 'none';
    document.querySelectorAll('.view').forEach(function(v) { v.classList.remove('active'); });
    var setupView = document.getElementById('view-setup');
    if (setupView) setupView.classList.add('active');
    document.querySelectorAll('#view-setup .setup-step').forEach(function(step) { step.style.display = 'none'; });
    renderSetupAgreement(variant, function() {
        setupAgreement.gate = '';
        reloadToAppLanding();
    });
    transitionStep(null, document.getElementById('setup-step-agreement'));
}

// A route that arrived while the window waited opens once Agree has reloaded it.
function holdSetupAgreementRoute(route) {
    try { sessionStorage.setItem(SETUP_HELD_ROUTE_KEY, JSON.stringify(route)); } catch (_) {}
}

function takeHeldAgreementRoute() {
    var route = null;
    try {
        route = JSON.parse(sessionStorage.getItem(SETUP_HELD_ROUTE_KEY) || 'null');
        sessionStorage.removeItem(SETUP_HELD_ROUTE_KEY);
    } catch (_) {}
    return route && typeof route === 'object' ? route : null;
}

// The welcome on screen: Ratspeak's waiting identities, or the three choices.
function setupWelcomeStep() {
    return document.getElementById(setupAgreement.welcome || 'setup-step-1');
}

// The welcome's choices pass through the agreement until it is accepted.
function chooseSetupPath(path) {
    var first = setupWelcomeStep();
    var plan = setupAgreementPlan();
    if (!plan.variant && !setupHostless) return runSetupPath(path, first);
    // iOS, agreed before but without its VPN: the VPN step says why before iOS asks again.
    if (!plan.variant && setupOnIos()) return showSetupVpnFirst(path, first);
    if (!plan.variant) return startSetupHostFrom(path, first);
    renderSetupAgreement(plan.variant, function() {
        if (setupHostless) return startSetupHostFrom(path, document.getElementById('setup-step-agreement'));
        runSetupPath(path, document.getElementById('setup-step-agreement'));
    });
    transitionStep(first, document.getElementById('setup-step-agreement'));
}

function runSetupPath(path, fromEl) {
    var first = document.getElementById('setup-step-1');
    if (path === 'handover') {
        setupAgreement.welcome = '';
        // Android: a host serving with no identity takes the profile Ratspeak holds only as it starts.
        if (setupOnAndroid() && typeof restartToTakeHandover === 'function') {
            showSetupMoving(fromEl);
            var restarting = restartToTakeHandover();
            if (restarting) return restarting;
            fromEl = document.getElementById('setup-step-moving');
        }
        // Otherwise it took no profile from Ratspeak: the usual welcome.
        if (fromEl && fromEl !== first) transitionStep(fromEl, first);
        return;
    }
    if (path === 'create') return startSetupCreate(fromEl);
    var open = path === 'hardware'
        ? function() { if (typeof openHardwareWizard === 'function') openHardwareWizard({ fromSetup: true }); }
        : function() {
            window._identityImportFromSetup = true;
            if (typeof importIdentity === 'function') importIdentity();
        };
    // Restore and a hardware key are dialogs over the welcome.
    if (fromEl && fromEl !== first) transitionStep(fromEl, first, open);
    else open();
}

// The reload a starting host brings lands back on the path chosen before iOS's prompt, once.
function takeSetupPath() {
    var path = null;
    try {
        path = sessionStorage.getItem(SETUP_PATH_KEY);
        sessionStorage.removeItem(SETUP_PATH_KEY);
    } catch (_) {}
    return path === 'create' || path === 'restore' || path === 'hardware' || path === 'handover' ? path : null;
}

function enterHostlessWelcome() {
    setupHostless = true;
    needsSetup = true;
    document.body.classList.add('setup-hostless');
    enterSetupMode();
    document.body.classList.remove('checking-setup');
}

// Android: Agree on Ratspeak's waiting profile shows the move while the service takes it, and the
// page that reloads on the host continues to the arrival. Never Create or Restore meanwhile.
function startSetupHostFrom(path, fromEl) {
    if (path === 'handover' && setupOnAndroid()) showSetupMoving(fromEl);
    return startSetupHost(path);
}

function showSetupMoving(fromEl) {
    var moving = document.getElementById('setup-step-moving');
    if (!moving || moving.style.display !== 'none') return;
    transitionStep(fromEl || visibleSetupStep(), moving);
    var title = moving.querySelector('.solo-title');
    if (title) title.focus({ preventScroll: true });
}

// Start after Agree. iOS: the system's VPN prompt; Allow starts the host and the chosen path follows,
// Don't Allow shows "Ratspeak Core is off" with Turn on. Android: the service starts, takes
// Ratspeak's profile if it holds one, and serves. Desktop: the host starts and adopts the profile in
// place. A failure, or a wait, shows the service gate.
function startSetupHost(path) {
    try { sessionStorage.setItem(SETUP_PATH_KEY, path); } catch (_) {}
    if (setupAgreement.start) clearTimeout(setupAgreement.start.timer);
    setupAgreement.lastPath = path;
    return new Promise(function(resolve) {
        var run = setupAgreement.start = { path: path, resolve: resolve, asked: false, timer: null };
        if (!setupOnIos()) {
            RS.invoke('host_start').catch(function() {
                if (setupAgreement.start === run) leaveSetupHostless();
            });
            return;
        }
        run.timer = setTimeout(function() {
            if (setupAgreement.start === run) showSetupVpnOff();
        }, SETUP_VPN_GIVE_UP_MS);
        RS.invoke('host_start').catch(function() {
            if (setupAgreement.start === run) showSetupVpnOff();
        });
    });
}

// Android and desktop: a start that could not serve after Agree says why through the service gate (a
// failure, Ratspeak 1.1 still open, the one-time update), and the page starts over once one serves.
var SETUP_START_HOLDS = ['stopped', 'not_set_up'];
function leaveSetupHostless() {
    document.body.classList.remove('setup-hostless');
}

function showSetupVpnFirst(path, fromEl) {
    setupAgreement.lastPath = path;
    var off = document.getElementById('setup-step-vpn-off');
    if (fromEl !== off) transitionStep(fromEl, off);
}

function showSetupVpnOff() {
    var run = setupAgreement.start;
    if (run) run.resolve();
    var off = document.getElementById('setup-step-vpn-off');
    var from = visibleSetupStep();
    if (from !== off) transitionStep(from, off);
}

function setupHostChanged(state) {
    noteHostForSetupStatus(state, true);
    if (leaveSetupIfIdentityAppeared(state)) return;
    var run = setupAgreement.start;
    // A page drawn without a host starts over on the one that serves; a kept path continues there.
    if (setupHostless && state && state.state === 'ready') {
        if (run) {
            setupAgreement.start = null;
            clearTimeout(run.timer);
            run.resolve();
        }
        reloadToAppLanding();
        return;
    }
    if (!run || !state) return;
    if (!setupOnIos()) {
        if (state.blocked && SETUP_START_HOLDS.indexOf(state.blocked) === -1) leaveSetupHostless();
        return;
    }
    if (state.state === 'ready') {
        setupAgreement.start = null;
        clearTimeout(run.timer);
        run.resolve();
        reloadToAppLanding();
        return;
    }
    // No block while iOS asks; one after that is its answer.
    if (state.blocked !== 'not_added' && state.blocked !== 'stopped') run.asked = true;
    else if (run.asked) showSetupVpnOff();
}

// A host on its way to serving: the page waits for it rather than drawing without one.
var SETUP_HOST_COMING = ['starting', 'connecting', 'switching'];

function beginSetupCheck() {
    var settle = function() { setupSettledResolve(); };
    loadSetupAgreement().then(function() {
        if (setupAgreement.accepted && !setupOnIos()) return checkSetupStatus();
        // No record: no host runs before Agree (iOS's tunnel waits for its Start; Android's service
        // and a desktop's launchers refuse), so the welcome draws without one unless one already serves.
        return RS.invoke('host_state').then(null, function() { return null; }).then(function(state) {
            var current = state && state.state;
            if (current === 'ready') return checkSetupStatus();
            if (!setupAgreement.accepted) return drawHostlessWelcome();
            // iOS, agreed but with no identity and no tunnel coming (its VPN declined or removed, or
            // everything deleted): the welcome, not Turn on over an empty app.
            if (SETUP_HOST_COMING.indexOf(current) !== -1) return checkSetupStatus();
            return RS.invoke('profile_has_identity').then(null, function() { return true; }).then(function(has) {
                return has ? checkSetupStatus() : drawHostlessWelcome();
            });
        });
    }).then(settle, settle);
}

function drawHostlessWelcome() {
    return RS.invoke('ratspeak_handover').catch(function() { return null; }).then(function(handover) {
        enterHostlessWelcome();
        showSetupWelcome(handover, false);
    });
}

// Onboarding is idle on its first step with no dialog open. An identity this
// window is creating shows another step or a dialog, so only one set up
// elsewhere (another network app, the command line) ends onboarding.
function setupIdle() {
    if (setupCreatingHere) return false;
    // The welcome, or the agreement after its choice: nothing has been created here yet.
    var shown = function(id) {
        var step = document.getElementById(id);
        return !!step && step.style.display !== 'none';
    };
    if (!SETUP_WELCOMES.concat(['setup-step-agreement', 'setup-step-moving']).some(shown)) return false;
    return !document.querySelector('.ui-modal.open, #hw-modal-overlay:not([hidden])');
}

function leaveSetupIfIdentityAppeared(state) {
    var identity = state && state.state === 'ready' ? state.identity : null;
    if (!needsSetup || !identity || !identity.active || !setupIdle()) return false;
    reloadToAppLanding();
    return true;
}

// Onboarding on screen holds the page: its steps carry on across a host's absence, which the
// service gate covers, and it ends with its own reload, which re-reads every view.
function setupOwnsPage() {
    return document.body.classList.contains('setup-active');
}

function enterSetupMode() {
    // One may have appeared between the status check and now.
    RS.invoke('host_state').then(leaveSetupIfIdentityAppeared, function() {});
    document.body.classList.add('setup-active');

    var sidebar = document.getElementById('sidebar');
    if (sidebar) sidebar.style.display = 'none';

    document.querySelectorAll('.view').forEach(function(v) {
        v.classList.remove('active');
    });

    var setupView = document.getElementById('view-setup');
    if (setupView) setupView.classList.add('active');

    var bottomBar = document.getElementById('bottom-bar');
    if (bottomBar) bottomBar.style.display = 'none';

    if (setupRestorePending) showSetupRestore();
}

// ---- Progress rows ----

function setSetupProgressStep(id, status) {
    var row = document.getElementById(id);
    if (!row) return;
    row.className = 'progress-step' + (status && status !== 'pending' ? ' is-' + status : '');
    var meta = row.querySelector('.progress-step-meta');
    if (meta) meta.textContent = status === 'done' ? 'Done' : status === 'failed' ? 'Stopped' : '';
}

function announceSetupProgress(id, text) {
    var live = document.getElementById(id);
    if (live) live.textContent = text;
}

// Keys and address come back in one reply: the keys tick when it arrives, the
// address holds to the minimum.
function runGenerateProgress(backendPromise) {
    var shownAt = Date.now();
    setSetupProgressStep('setup-gen-keys', 'active');
    setSetupProgressStep('setup-gen-address', 'pending');
    announceSetupProgress('setup-generate-live', '');
    var wait = function(ms) { return new Promise(function(resolve) { setTimeout(resolve, Math.max(0, ms)); }); };
    return backendPromise.then(function(result) {
        return wait(shownAt + SETUP_STEP_MIN_MS - Date.now()).then(function() {
            setSetupProgressStep('setup-gen-keys', 'done');
            setSetupProgressStep('setup-gen-address', 'active');
            announceSetupProgress('setup-generate-live', 'Generating your keys: done.');
            return wait(SETUP_STEP_MIN_MS);
        }).then(function() {
            setSetupProgressStep('setup-gen-address', 'done');
            return wait(SETUP_STEP_MIN_MS);
        }).then(function() { return result; });
    });
}

// ---- Recovery phrase ----

function setupRecoveryWords(mnemonic) {
    if (RS.recoveryPhrase) {
        return RS.recoveryPhrase.words(mnemonic);
    }
    return String(mnemonic || '').trim().split(/\s+/).filter(Boolean);
}

// Covered, the well holds stand-ins; the words exist in the page only once shown.
function renderSetupPhrase(words) {
    var grid = document.getElementById('setup-mnemonic-grid');
    if (!grid) return;
    var shown = !!words;
    var items = [];
    for (var i = 0; i < SETUP_RECOVERY_PHRASE_WORDS; i++) {
        items.push('<li>' + (shown ? escapeHtml(words[i] || '') : 'xxxxxx') + '</li>');
    }
    grid.innerHTML = items.join('');
    grid.setAttribute('aria-hidden', shown ? 'false' : 'true');
    var shell = document.getElementById('setup-mnemonic-shell');
    if (shell) shell.classList.toggle('is-covered', !shown);
    var cover = document.getElementById('setup-mnemonic-cover');
    if (cover) cover.hidden = shown;
    var copy = document.getElementById('setup-mnemonic-copy-btn');
    if (copy) copy.disabled = !shown;
    var confirm = document.getElementById('setup-mnemonic-confirm');
    if (confirm) {
        confirm.disabled = !shown;
        if (!shown) confirm.checked = false;
    }
    var continueBtn = document.getElementById('setup-mnemonic-continue-btn');
    if (continueBtn) continueBtn.disabled = !(shown && confirm && confirm.checked);
}

function resetSetupRecoveryStep() {
    setupRecoveryMnemonic = '';
    renderSetupPhrase(null);
}

function showSetupRecoveryStep(mnemonic, fromEl) {
    var words = setupRecoveryWords(mnemonic);
    if (words.length !== SETUP_RECOVERY_PHRASE_WORDS) {
        showSetupIdentityStep(fromEl);
        return;
    }
    setupRecoveryMnemonic = mnemonic;
    renderSetupPhrase(null);
    transitionStep(fromEl, document.getElementById('setup-step-backup'), function() {
        var cover = document.getElementById('setup-mnemonic-cover');
        if (cover && !isMobile()) cover.focus();
    });
}

function showSetupIdentityStep(fromEl) {
    transitionStep(fromEl, document.getElementById('setup-step-2'), function() {
        var nameInput = document.getElementById('setup-display-name');
        if (nameInput && !isMobile()) nameInput.focus();
    });
}

function renderSetupAddress(hash) {
    var el = document.getElementById('setup-lxmf-hash');
    if (!el) return;
    if (hash && RS.kit && RS.kit.hash) {
        el.innerHTML = RS.kit.hash.copy(hash, { form: 'full', noun: 'LXMF address' });
    } else {
        el.textContent = hash || '—';
    }
}

// ---- Starting Ratspeak ----

// Startup timing rule. The rows run in the runtime's order: the identity is
// loaded once the stage reaches "rns", the network is up at "ready", and the
// announce stamp once the runtime says it is made, which may have been during
// setup. Rows turn Done one after another, each running SETUP_STEP_MIN_MS at
// least, and the screen holds as long after the last; real work that takes
// longer is never padded. A stamp still being made SETUP_STAMP_SLOW_MS after the
// network row turned Done offers Continue; it then finishes in the background.
var SETUP_START_STAGE_RANK = { lxmf: 1, rns: 2, ready: 3 };
var SETUP_START_ROWS = ['identity', 'network', 'stamp'];

function createSetupStartTimeline(shownAt) {
    return {
        identity: 'active',
        network: 'pending',
        stamp: 'pending',
        activeAt: { identity: shownAt, network: null, stamp: null },
        work: { identity: false, network: false, stamp: false },
        doneAt: null,
        slow: false,
        finished: false,
        failed: null
    };
}

// stampState is the runtime's: "working" while the stamp is still being made.
function advanceSetupStartTimeline(t, stage, now, stampState) {
    if (t.finished || t.failed) return t;
    if (stage === 'error') {
        // The step whose work stopped fails; the rows after it stay pending.
        t.failed = t.work.identity ? 'network' : 'identity';
        if (t.failed === 'network') t.identity = 'done';
        else t.network = 'pending';
        t[t.failed] = 'failed';
        t.stamp = 'pending';
        t.slow = false;
        return t;
    }
    var rank = SETUP_START_STAGE_RANK[stage] || 0;
    if (rank >= 2) t.work.identity = true;
    if (rank >= 3) {
        t.work.network = true;
        t.work.stamp = stampState !== 'working';
    }
    return tickSetupStartTimeline(t, now);
}

function tickSetupStartTimeline(t, now) {
    if (t.finished || t.failed) return t;
    for (var i = 0; i < SETUP_START_ROWS.length; i++) {
        var row = SETUP_START_ROWS[i];
        if (t[row] === 'done') continue;
        if (t[row] === 'pending') {
            t[row] = 'active';
            t.activeAt[row] = now;
        }
        if (!t.work[row] || now - t.activeAt[row] < SETUP_STEP_MIN_MS) break;
        t[row] = 'done';
        if (row === 'stamp') t.doneAt = now;
    }
    t.slow = t.stamp === 'active' && !t.work.stamp && now - t.activeAt.stamp >= SETUP_STAMP_SLOW_MS;
    if (t.stamp === 'done' && now - t.doneAt >= SETUP_STEP_MIN_MS) t.finished = true;
    return t;
}

// How long until a row can change with no new work, once all of it is in.
function setupStartNextTick(t, now) {
    var at = t.stamp === 'done' ? t.doneAt : null;
    SETUP_START_ROWS.forEach(function(row) { if (t[row] === 'active') at = t.activeAt[row]; });
    return at === null ? 0 : Math.max(0, at + SETUP_STEP_MIN_MS - now);
}

// Whole seconds waited on the stamp, once there are enough to be worth saying.
function setupStampSeconds(t, now) {
    if (t.stamp !== 'active' || t.work.stamp || now - t.activeAt.stamp < SETUP_STAMP_SECONDS_MS) return '';
    return Math.floor((now - t.activeAt.stamp) / 1000) + ' s';
}

function setupStartFailureLead(step, detail) {
    var text = String(detail || '');
    var reason;
    if (step === 'identity') {
        reason = 'Ratspeak Core couldn’t load your identity.';
    } else if (/already in use|os error (98|48|10048)\b|address in use/i.test(text)) {
        reason = 'The network didn’t start because another app is using its port.';
    } else {
        reason = 'The network didn’t start.';
    }
    return reason + ' Your identity is saved, so nothing is lost.';
}

var _setupStartRun = null;
var _setupStartDetail = '';
var _setupStartVisibleAt = 0;
var _setupStartIdentityLabel = 'Loading your identity';

var SETUP_START_LEAD = 'Getting everything ready. This takes a moment.';
var SETUP_STAMP_SLOW_LEAD = 'Almost ready. Your stamp is taking a little longer on this device.';
var SETUP_STAMP_SLOW_NOTE = 'You can continue. The stamp finishes in the background, and your first announce goes out when it’s done.';

function renderSetupStart(t, now) {
    setSetupProgressStep('setup-start-identity', t.identity);
    setSetupProgressStep('setup-start-network', t.network);
    setSetupProgressStep('setup-start-stamp', t.stamp);
    var seconds = setupStampSeconds(t, now || Date.now());
    var stampMeta = document.querySelector('#setup-start-stamp .progress-step-meta');
    if (stampMeta && seconds) stampMeta.textContent = seconds;
    var steps = document.getElementById('setup-start-steps');
    if (steps) steps.classList.toggle('is-running', !t.failed);
    var slow = !!t.slow && !t.failed;
    var lead = document.getElementById('setup-start-lead');
    if (lead && !t.failed) lead.textContent = slow ? SETUP_STAMP_SLOW_LEAD : SETUP_START_LEAD;
    var wait = document.getElementById('setup-start-wait');
    if (wait) wait.hidden = !slow;
    var note = document.getElementById('setup-start-wait-note');
    if (note) note.hidden = !slow;
    var done = [];
    if (t.identity === 'done') done.push(_setupStartIdentityLabel + ': done.');
    if (t.network === 'done') done.push('Starting the network: done.');
    if (t.stamp === 'done') done.push('Making your announce stamp: done.');
    announceSetupProgress('setup-start-live', slow ? SETUP_STAMP_SLOW_LEAD + ' You can continue.' : done.join(' '));
}

function resetSetupStartScreen() {
    var title = document.getElementById('setup-start-title');
    if (title) title.textContent = 'Starting Ratspeak Core';
    var lead = document.getElementById('setup-start-lead');
    if (lead) lead.textContent = SETUP_START_LEAD;
    var label = document.querySelector('#setup-start-identity .progress-step-label');
    if (label) label.textContent = _setupStartIdentityLabel;
    var actions = document.getElementById('setup-start-actions');
    if (actions) actions.hidden = true;
    announceSetupProgress('setup-start-alert', '');
    _setupStartDetail = '';
    renderSetupStart(createSetupStartTimeline(Date.now()));
}

// creating: a new identity; otherwise one restored, or already on this device.
function showSetupConnectingStep(creating) {
    needsSetup = false;
    _setupStartIdentityLabel = creating ? 'Creating your identity' : 'Loading your identity';
    resetSetupStartScreen();
    var step = document.getElementById('setup-step-connecting');
    var from = visibleSetupStep();
    if (from === step) return;
    // The hold counts from when the card is on screen, after the fade out.
    _setupStartVisibleAt = Date.now() + (from ? 200 : 0);
    transitionStep(from, step);
}

function stopSetupStartRun() {
    if (!_setupStartRun) return;
    clearTimeout(_setupStartRun.timer);
    _setupStartRun = null;
}

function finishSetupStart() {
    stopSetupStartRun();
    return askSetupAlerts().then(leaveSetupStart);
}

function leaveSetupStart() {
    if (setupArriving) return showSetupArrival();
    if (setupRoutedFromRatspeak) return returnToRatspeak().then(reloadToAppLanding);
    if (setupOnIos()) return offerRatspeakAfterStart();
    if (!setupOnAndroid() && !(typeof isTauriMobile === 'function' && isTauriMobile())) return offerRatspeakDownload();
    reloadToAppLanding();
}

// ---- Alerts on iOS ----
// Ratspeak Core posts Ratspeak's message and call alerts, and only this app can ask iOS for them: once,
// when its first run ends, unless iOS already has an answer. Ratspeak registering later asks again
// (askAlertPermissionFor) for anyone who chose Not now.

var _setupAlertsDone = null;

function askSetupAlerts() {
    if (!setupOnIos()) return Promise.resolve();
    var step = document.getElementById('setup-step-alerts');
    if (!step) return Promise.resolve();
    return RS.invoke('alert_permission_state').then(function(reply) {
        return !!reply && reply.state === 'not_determined';
    }, function() { return false; }).then(function(ask) {
        if (!ask) return;
        return new Promise(function(resolve) {
            _setupAlertsDone = resolve;
            transitionStep(visibleSetupStep(), step);
        });
    });
}

function answerSetupAlerts(turnOn) {
    var done = _setupAlertsDone;
    if (!done) return;
    _setupAlertsDone = null;
    var on = document.getElementById('setup-alerts-on-btn');
    var later = document.getElementById('setup-alerts-later');
    if (later) later.disabled = true;
    if (!turnOn) { done(); return; }
    setSetupButtonBusy(on, 'Turning on…');
    // Continues once the person has answered iOS's prompt, whatever they chose.
    RS.invoke('request_alert_permission', { wait: true }).catch(function() {}).then(function() { done(); });
}

// ---- Ratspeak beside Ratspeak Core on iOS ----
// After a whole move the start screen loads Ratspeak's identities, then says they are here (n2-arrived);
// after any other first start, Ratspeak installed and never seen here is offered (n2-new).

var setupArriving = false;
// Set before a host serving with no identity restarts to take Ratspeak's profile (import_identities.js).
var SETUP_ARRIVAL_KEY = 'ratspeak_handover_arrival';

function takeSetupArrival() {
    var arriving = false;
    try {
        arriving = sessionStorage.getItem(SETUP_ARRIVAL_KEY) === '1';
        sessionStorage.removeItem(SETUP_ARRIVAL_KEY);
    } catch (_) {}
    return arriving;
}

function startSetupArrival() {
    setupArriving = true;
    enterSetupMode();
    document.querySelectorAll('#view-setup .setup-step').forEach(function(step) { step.style.display = 'none'; });
    showSetupConnectingStep(false);
    runConnectingProgress();
}

// "Sam", "Sam and Jo", "Sam, Jo, and Club radio", "Sam, Jo, and 2 more".
function setupNameList(names) {
    if (names.length <= 1) return names[0] || '';
    if (names.length === 2) return names[0] + ' and ' + names[1];
    if (names.length === 3) return names[0] + ', ' + names[1] + ', and ' + names[2];
    return names[0] + ', ' + names[1] + ', and ' + (names.length - 2) + ' more';
}

function setupIdentityName(identity) {
    return (identity && (identity.display_name || identity.nickname)) || 'Unnamed';
}

function setupOpenRatspeakButton(id, kind) {
    var glyph = RS.kit && typeof RS.kit.icon === 'function' ? RS.kit.icon('external') : '';
    return '<button type="button" class="ui-btn ' + kind + ' ui-btn--lg ui-btn--block" id="' + id + '">' +
        glyph + '<span>Open Ratspeak</span></button>';
}

function renderSetupArrival(identities) {
    var active = identities.filter(function(identity) { return identity.is_active; })[0] || identities[0] || null;
    var ordered = identities.slice().sort(function(a, b) { return (b === active) - (a === active); });
    var names = ordered.map(setupIdentityName);
    var name = setupIdentityName(active);
    var phrase = !!active && active.has_mnemonic === true && !active.is_hardware;
    var step = document.getElementById('setup-step-arrived');
    if (!step) return;
    var saved = !!active && active.backup === 'saved';
    step.innerHTML = '<h1 class="solo-title" tabindex="-1">' + escapeHtml(setupNameList(names) + (names.length > 1 ? ' are here' : ' is here')) + '</h1>' +
        '<p class="solo-lead">Ratspeak now sends and receives through Ratspeak Core.' +
        (saved ? '' : ' ' + escapeHtml(phrase ? 'Save ' + name + '’s recovery phrase so you never lose it.' : 'Export a backup of ' + name + ' so you never lose it.')) + '</p>' +
        '<div class="solo-actions">' +
        (saved ? '' : '<button type="button" class="ui-btn ui-btn--primary ui-btn--lg ui-btn--block" id="setup-arrived-save" data-arrived-action="' + (phrase ? 'backup' : 'export') + '">' +
            (phrase ? 'Save recovery phrase' : 'Export a backup') + '</button>') +
        setupOpenRatspeakButton('setup-arrived-open', saved ? 'ui-btn--primary' : '') +
        '<button type="button" class="ui-link" id="setup-arrived-later">Not now</button></div>';
}

function showSetupArrival() {
    setupArriving = false;
    return RS.invoke('api_list_identities').then(function(list) {
        return Array.isArray(list) ? list : [];
    }, function() { return []; }).then(function(identities) {
        renderSetupArrival(identities);
        transitionStep(visibleSetupStep(), document.getElementById('setup-step-arrived'));
    });
}

// i-core-first: Ratspeak holds identities of its own (its summary in the group; names and
// counts, no keys), so the first run offers to bring them before it offers a new one.
function setupCount(count, one, many) {
    var n = Math.max(0, Number(count) || 0);
    return n + ' ' + (n === 1 ? one : many);
}

function renderSetupBring(summary) {
    var identities = summary.identities.slice().sort(function(a, b) { return (b.in_use ? 1 : 0) - (a.in_use ? 1 : 0); });
    var names = identities.map(function(identity) { return String(identity.name || '').trim() || 'Unnamed'; });
    var one = identities.length === 1;
    var step = document.getElementById('setup-step-bring');
    if (!step) return null;
    var rows = identities.map(function(identity, index) {
        var name = names[index];
        var counts = setupCount(identity.messages, 'message', 'messages') + ' · ' + setupCount(identity.contacts, 'contact', 'contacts');
        return '<li class="ui-menu-item" aria-label="' + escapeHtml(name + ', ' + counts.replace(' · ', ', ')) + '">' +
            (RS.kit && typeof RS.kit.avatar === 'function' ? RS.kit.avatar(String(identity.address || ''), 40) : '') +
            '<span class="lbl" aria-hidden="true"><span>' + escapeHtml(name) + '</span><small>' + escapeHtml(counts) + '</small></span></li>';
    }).join('');
    step.innerHTML = '<h1 class="solo-title" tabindex="-1">Your Ratspeak data is on this iPhone</h1>' +
        '<p class="solo-lead">Ratspeak has ' + escapeHtml(setupNameList(names)) + (one ? ', with its messages and contacts. Bring it' : ', with their messages and contacts. Bring them') +
        ' here instead of starting over.</p>' +
        '<ul class="ui-choices setup-bring-list" aria-label="Identities in Ratspeak">' + rows + '</ul>' +
        '<div class="solo-actions">' +
        '<button type="button" class="ui-btn ui-btn--primary ui-btn--lg ui-btn--block" id="setup-bring-open">' +
        (one ? 'Open Ratspeak to bring it' : 'Open Ratspeak to bring them') + '</button>' +
        '<button type="button" class="ui-btn ui-btn--quiet ui-btn--lg ui-btn--block" id="setup-bring-new">Start with a new identity</button></div>';
    return step;
}

// The welcomes, chosen from what Ratspeak holds; only one shows, and only in place of another.
var SETUP_WELCOMES = ['setup-step-1', 'setup-step-ready', 'setup-step-bring', 'setup-step-older'];
// A new identity chosen in this tab over Ratspeak's: 'older' (its update screen), or 'bring' (its
// identities, and the update screen with them). Neither is offered again; a staged profile still is.
var SETUP_FRESH_KEY = 'ratspeak_start_fresh';

function setupFreshChosen(over) {
    var chosen = null;
    try { chosen = sessionStorage.getItem(SETUP_FRESH_KEY); } catch (_) {}
    return chosen === 'bring' || chosen === over;
}

function chooseSetupFresh(over) {
    try { sessionStorage.setItem(SETUP_FRESH_KEY, over); } catch (_) {}
}

// Ratspeak's profile staged or held for this host (n2-ready), its identities to bring (i-core-first), an
// older Ratspeak to update first, else the three choices. hosted: a host serves with no identity; on iOS
// a staged profile is then taken by its restart (import_identities.js), so the usual welcome shows.
function setupWelcomeFor(handover, hosted) {
    if (!handover) return 'setup-step-1';
    if (handover.staged === true) return hosted && setupOnIos() ? 'setup-step-1' : 'setup-step-ready';
    var summary = handover.ratspeak;
    if (summary && Array.isArray(summary.identities) && summary.identities.length && !setupFreshChosen('bring')) {
        return 'setup-step-bring';
    }
    var waiting = handover.ratspeak_waiting;
    if (setupOnPhone() && waiting && (waiting.action === 'update' || waiting.action === 'open') && !setupFreshChosen('older')) {
        return 'setup-step-older';
    }
    return 'setup-step-1';
}

// Shows the welcome `handover` calls for, in place of the welcome on screen and never over a later step.
function showSetupWelcome(handover, hosted) {
    var current = visibleSetupStep();
    if (!current || SETUP_WELCOMES.indexOf(current.id) === -1) return;
    var id = setupWelcomeFor(handover, hosted);
    if (id === 'setup-step-bring' && !renderSetupBring(handover.ratspeak)) id = 'setup-step-1';
    if (id === 'setup-step-older' && !renderSetupOlder(handover.ratspeak_waiting)) id = 'setup-step-1';
    var step = document.getElementById(id);
    if (!step) return;
    setupAgreement.welcome = id === 'setup-step-1' ? '' : id;
    if (current === step) return;
    current.style.display = 'none';
    step.style.display = 'block';
    var title = step.querySelector('.solo-title');
    if (title) title.focus({ preventScroll: true });
}

// An older Ratspeak may hold identities that only its update can bring here (1.x publishes nothing this app
// can read), or a Ratspeak 2.0 has not run since it arrived (iOS): it leads, and starting fresh is second.
function renderSetupOlder(waiting) {
    var step = document.getElementById('setup-step-older');
    if (!step || !waiting) return null;
    var update = waiting.action === 'update';
    var glyph = RS.kit && typeof RS.kit.icon === 'function' ? RS.kit.icon('external') : '';
    step.innerHTML = '<h1 class="solo-title" tabindex="-1">Welcome to Ratspeak Core</h1>' +
        '<p class="solo-lead">' + (update ? 'Update' : 'Open') +
        ' Ratspeak to bring your identities and messages into Ratspeak Core.</p>' +
        '<div class="solo-actions">' +
        '<button type="button" class="ui-btn ui-btn--primary ui-btn--lg ui-btn--block" id="setup-older-go"' +
        ' data-older-action="' + (update ? 'update' : 'open') + '"' +
        (update ? ' data-older-url="' + escapeHtml(String(waiting.url || '')) + '"' : '') + '>' +
        glyph + '<span>' + (update ? 'Update Ratspeak' : 'Open Ratspeak') + '</span></button>' +
        '<button type="button" class="ui-btn ui-btn--quiet ui-btn--lg ui-btn--block" id="setup-older-fresh">Start fresh instead</button></div>';
    return step;
}

function goToOlderRatspeak(button) {
    if (button.getAttribute('data-older-action') === 'open') return bringRatspeakData();
    var url = button.getAttribute('data-older-url') || '';
    return Promise.resolve(/^https:\/\//.test(url) && RS.openExternalUrl ? RS.openExternalUrl(url) : false).then(function(opened) {
        if (!opened && typeof showToast === 'function') showToast('Couldn’t open the update. Update Ratspeak, then come back.', 'toast-error', 5000);
    }, function() {
        if (typeof showToast === 'function') showToast('Couldn’t open the update. Update Ratspeak, then come back.', 'toast-error', 5000);
    });
}

// Starting fresh is confirmed: Ratspeak's identities stay in it, and its update later offers them here.
function startFreshBesideRatspeak() {
    var step = document.getElementById('setup-step-older');
    var go = document.getElementById('setup-older-go');
    var update = !go || go.getAttribute('data-older-action') !== 'open';
    var ask = typeof rsConfirm === 'function' ? rsConfirm({
        title: 'Start fresh?',
        message: 'Your identities and messages stay in Ratspeak until you ' + (update ? 'update' : 'open') +
            ' it. Then Ratspeak Core offers to add them beside your new one.',
        confirmText: 'Start fresh',
        cancelText: 'Cancel'
    }) : Promise.resolve(false);
    return ask.then(function(confirmed) {
        if (!confirmed) return;
        return RS.invoke('ratspeak_start_fresh').then(function() {
            chooseSetupFresh('older');
            setupAgreement.welcome = '';
            transitionStep(step, document.getElementById('setup-step-1'));
        }, function() {
            if (typeof showToast === 'function') showToast('Couldn’t save that. Try again.', 'toast-error', 4000);
        });
    });
}

// Ratspeak installed, updated or moved its data while a welcome shows: read it again (on return to this
// window, and on Android when its package changes), so the welcome follows without a relaunch.
var _setupWelcomeRefresh = { running: false, again: false };

function refreshSetupWelcome() {
    if (!setupOnPhone() || !needsSetup || setupCreatingHere || setupAgreement.start) return;
    var current = visibleSetupStep();
    if (!current || SETUP_WELCOMES.indexOf(current.id) === -1) return;
    if (document.querySelector('.ui-modal.open, #hw-modal-overlay:not([hidden])')) return;
    if (_setupWelcomeRefresh.running) { _setupWelcomeRefresh.again = true; return; }
    _setupWelcomeRefresh.running = true;
    RS.invoke('ratspeak_handover').catch(function() { return null; }).then(function(handover) {
        _setupWelcomeRefresh.running = false;
        if (handover) showSetupWelcome(handover, !setupHostless);
        if (_setupWelcomeRefresh.again) {
            _setupWelcomeRefresh.again = false;
            refreshSetupWelcome();
        }
    });
}

function bringRatspeakData() {
    return RS.invoke('bring_ratspeak_data').catch(function() {
        if (typeof showToast === 'function') showToast('Couldn’t open Ratspeak. Open it to bring your identities.', 'toast-error', 5000);
    });
}

function startWithNewIdentity() {
    chooseSetupFresh('bring');
    setupAgreement.welcome = 'setup-step-1';
    transitionStep(document.getElementById('setup-step-bring'), document.getElementById('setup-step-1'));
}

// Ratspeak is installed and has never attached to this host.
function offerRatspeakAfterStart() {
    return Promise.all([
        RS.invoke('ratspeak_handover').catch(function() { return null; }),
        RS.invoke('host_clients').catch(function() { return null; })
    ]).then(function(replies) {
        var installed = !!replies[0] && replies[0].ratspeak_installed === true;
        var clients = Array.isArray(replies[1]) ? replies[1] : null;
        var seen = !clients || clients.some(function(client) { return client && client.kind === 'messenger'; });
        if (!installed || seen) return reloadToAppLanding();
        var step = document.getElementById('setup-step-on');
        if (!step) return reloadToAppLanding();
        step.innerHTML = '<h1 class="solo-title" tabindex="-1">Ratspeak Core is on</h1>' +
            '<p class="solo-lead">Open Ratspeak to start messaging. Ratspeak Core keeps it connected in the background.</p>' +
            '<div class="solo-actions">' + setupOpenRatspeakButton('setup-on-open', 'ui-btn--primary') +
            '<button type="button" class="ui-link" id="setup-on-later">Not now</button></div>';
        transitionStep(visibleSetupStep(), step);
    });
}

var RATSPEAK_GET_URL = 'https://ratspeak.org/download.html#desktop';

// Desktop: each app is its own download, and this one cannot see whether Ratspeak is installed. A Ratspeak
// already attached needs nothing; one installed but closed connects by itself once opened.
function offerRatspeakDownload() {
    return RS.invoke('host_clients').catch(function() { return null; }).then(function(clients) {
        var seen = !Array.isArray(clients) || clients.some(function(client) { return client && client.kind === 'messenger'; });
        var step = document.getElementById('setup-step-on');
        if (seen || !step) return reloadToAppLanding();
        var glyph = RS.kit && typeof RS.kit.icon === 'function' ? RS.kit.icon('external') : '';
        step.innerHTML = '<h1 class="solo-title" tabindex="-1">Ratspeak Core is on</h1>' +
            '<p class="solo-lead">To message, get Ratspeak. If you already have it, open it: it connects by itself.</p>' +
            '<div class="solo-actions">' +
            '<button type="button" class="ui-btn ui-btn--primary ui-btn--lg ui-btn--block" id="setup-on-get">' +
            glyph + '<span>Get Ratspeak</span></button>' +
            '<button type="button" class="ui-link" id="setup-on-later">Not now</button></div>';
        transitionStep(visibleSetupStep(), step);
    });
}

function getRatspeakAndLand() {
    return Promise.resolve(RS.openExternalUrl ? RS.openExternalUrl(RATSPEAK_GET_URL) : false).then(function(opened) {
        if (!opened && typeof showToast === 'function') showToast('Couldn’t open ratspeak.org', 'toast-error', 3500);
        return reloadToAppLanding();
    }, function() {
        if (typeof showToast === 'function') showToast('Couldn’t open ratspeak.org', 'toast-error', 3500);
        return reloadToAppLanding();
    });
}

function openRatspeakAndLand() {
    return RS.invoke('open_ratspeak').catch(function() {}).then(reloadToAppLanding);
}

// iOS: this app posts the alerts Ratspeak registers, so it asks for permission once one is registered.
function askAlertPermissionFor(alerts) {
    if (!setupOnIos() || !alerts || !Array.isArray(alerts.apps) || !alerts.apps.length) return;
    RS.invoke('request_alert_permission').catch(function() {});
}

function checkClientAlertPermission() {
    if (!setupOnIos()) return;
    RS.invoke('api_client_alerts').then(askAlertPermissionFor, function() {});
}

function failSetupStart(t) {
    stopSetupStartRun();
    RS.invoke('api_network_ownership').catch(function() { return null; }).then(function(status) {
        var networkError = status && status.error ? String(status.error) : '';
        _setupStartDetail = 'Ratspeak Core couldn’t start.\nStep: ' +
            (t.failed === 'identity' ? _setupStartIdentityLabel : 'Starting the network') +
            '\nStartup stage: error' + (networkError ? '\nNetwork: ' + networkError : '');
        var title = document.getElementById('setup-start-title');
        if (title) title.textContent = 'Ratspeak Core couldn’t start';
        var lead = document.getElementById('setup-start-lead');
        var leadText = setupStartFailureLead(t.failed, networkError);
        if (lead) lead.textContent = leadText;
        var actions = document.getElementById('setup-start-actions');
        if (actions) actions.hidden = false;
        announceSetupProgress('setup-start-alert', 'Ratspeak Core couldn’t start. ' + leadText);
        if (title) title.focus({ preventScroll: true });
    });
}

// Polls the runtime's startup stage. Call only once the stage belongs to this
// start: after api_setup_restart replies, or once an unlock has finished.
function runConnectingProgress() {
    stopSetupStartRun();
    var t = createSetupStartTimeline(_setupStartVisibleAt || Date.now());
    var run = _setupStartRun = { timeline: t, timer: null };
    renderSetupStart(t);

    function schedule(fn, ms) {
        if (_setupStartRun !== run) return;
        clearTimeout(run.timer);
        run.timer = setTimeout(fn, ms);
    }

    function settle() {
        if (_setupStartRun !== run) return;
        var now = Date.now();
        tickSetupStartTimeline(t, now);
        renderSetupStart(t, now);
        if (t.finished) { finishSetupStart(); return; }
        // With all the work in, only the rows' minimum times are left.
        if (t.work.stamp) { schedule(settle, setupStartNextTick(t, now)); return; }
        // A start that never reports opens the app, as before; a stamp still being made finishes in the background.
        if (now - t.activeAt.identity >= SETUP_START_GIVE_UP_MS) { finishSetupStart(); return; }
        schedule(poll, SETUP_START_POLL_MS);
    }

    function poll() {
        if (_setupStartRun !== run) return;
        RS.invoke('api_startup_progress').then(function(data) {
            if (_setupStartRun !== run) return;
            if (data && data.stage === 'hw_locked') {
                // Locked: ask for the passcode or the key's PIN. Unlock
                // re-inits the runtime and reloads the app.
                stopSetupStartRun();
                if (typeof showHwUnlock === 'function') showHwUnlock(data.hw_locked, data.hw_locked_kind);
                return;
            }
            advanceSetupStartTimeline(t, data && data.stage, Date.now(), data && data.stamp && data.stamp.state);
            if (t.failed) { renderSetupStart(t); failSetupStart(t); return; }
            settle();
        }).catch(function() {
            // The core can be between sessions for a moment.
            schedule(poll, 500);
        });
    }

    poll();
}

// The one-time ask goes out before the restart, so the restart cannot drop it.
function restartSetupCore() {
    return requestNotificationPermissionOnce().then(function() {
        return RS.invoke('api_setup_restart').catch(function() {});
    }).then(runConnectingProgress);
}

function resetSetupToStart() {
    needsSetup = true;
    stopSetupStartRun();
    document.body.classList.add('setup-active');
    resetSetupRecoveryStep();
    resetSetupStartScreen();
    document.querySelectorAll('#view-setup .setup-step').forEach(function(step) {
        step.style.display = 'none';
        step.classList.remove('setup-fade-out', 'setup-fade-in');
    });
    var first = document.getElementById('setup-step-1');
    if (first) first.style.display = 'block';
}

// Setup's first step for someone who already has an identity: no Create.
var setupRestorePending = false;
var setupRestoreSaved = null;

// Ratspeak opened this window: hand focus back to it (Android finishes the activity; iOS opens Ratspeak).
function returnToRatspeak() {
    if (typeof hasAndroidBridge === 'function' && hasAndroidBridge()
        && window.RatspeakAndroid && typeof window.RatspeakAndroid.returnToRatspeak === 'function') {
        window.RatspeakAndroid.returnToRatspeak();
        return Promise.resolve();
    }
    var mobile = typeof isTauriMobile === 'function' && isTauriMobile();
    return RS.invoke(mobile ? 'open_ratspeak' : 'hide_window').catch(function() {});
}

function setSetupRestoreCopy(restoring) {
    var title = document.getElementById('setup-welcome-title');
    var lead = document.getElementById('setup-welcome-lead');
    var restore = document.getElementById('setup-import-identity-btn');
    var hardware = document.getElementById('setup-hardware-key-btn');
    if (restoring && !setupRestoreSaved) {
        setupRestoreSaved = {
            title: title && title.textContent,
            lead: lead && lead.textContent,
            restore: restore && restore.textContent
        };
    }
    var saved = setupRestoreSaved || {};
    if (title) title.textContent = restoring ? 'Restore your identity' : saved.title;
    if (lead) lead.textContent = restoring ? 'Choose how to bring your identity to this device.' : saved.lead;
    if (restore) {
        restore.textContent = restoring ? 'Use a backup or recovery phrase' : saved.restore;
        restore.classList.toggle('ui-btn--primary', restoring);
        restore.classList.toggle('ui-btn--lg', restoring);
        restore.classList.toggle('ui-btn--block', restoring);
        restore.classList.toggle('ui-btn--quiet', !restoring);
    }
    if (hardware) hardware.textContent = 'Use a hardware key';
    var back = document.getElementById('setup-restore-back-btn');
    if (back) back.hidden = !restoring;
}

function showSetupRestore() {
    // The route can arrive before the setup check answers.
    if (!needsSetup) {
        setupRestorePending = true;
        return false;
    }
    setupRestorePending = false;
    setupRoutedFromRatspeak = true;
    document.body.classList.add('setup-restore');
    setSetupRestoreCopy(true);
    var create = document.getElementById('setup-generate-btn');
    if (create) create.hidden = true;
    var restore = document.getElementById('setup-import-identity-btn');
    if (restore && typeof restore.focus === 'function') restore.focus();
    return true;
}
window.showSetupRestore = showSetupRestore;

// Restore was opened by mistake: Ratspeak's welcome takes over again.
function leaveSetupRestore() {
    setupRoutedFromRatspeak = false;
    document.body.classList.remove('setup-restore');
    setSetupRestoreCopy(false);
    var create = document.getElementById('setup-generate-btn');
    if (create) create.hidden = false;
    RS.invoke('request_app_route', { args: { app: 'messenger', route: 'welcome', arg: 'back' } })
        .catch(function() {})
        .then(returnToRatspeak);
}
window.leaveSetupRestore = leaveSetupRestore;

function completeSetupAfterIdentityImport() {
    showSetupConnectingStep();
    // The imported identity is already active when setup has no identity.
    // Restart the core so the dashboard opens on the imported session.
    restartSetupCore();
}

window.completeSetupAfterIdentityImport = completeSetupAfterIdentityImport;

function completeSetupAfterHardwareIdentity(result, pin) {
    result = result || {};
    var hash = result.hash || '';
    showSetupConnectingStep();
    if (!hash || !pin) {
        resetSetupToStart();
        if (typeof showToast === 'function') {
            showToast('Hardware setup did not provide an identity. Try setup again.', 'toast-error', 6000);
        }
        return;
    }

    function isPinLockedMessage(message) {
        message = String(message || '').toLowerCase();
        return message.indexOf('pin is locked') >= 0 ||
            message.indexOf('pin locked') >= 0 ||
            message.indexOf('requires puk') >= 0 ||
            message.indexOf('requires both retry counters') >= 0 ||
            message.indexOf('reset the piv application') >= 0;
    }

    function failHardwareUnlock(detail, locked) {
        if ((locked || isPinLockedMessage(detail)) && typeof window.resetHardwarePivWithConfirmation === 'function') {
            resetSetupToStart();
            window.resetHardwarePivWithConfirmation({
                title: 'Reset security key?',
                message: 'The YubiKey PIN is locked. Ratspeak can reset the key’s PIV application and return to setup. This erases the Ratspeak identity keys on this YubiKey, but does not affect passkeys, FIDO sign-ins, OTP, or other non-PIV features.'
            }).then(function(reset) {
                if (!reset) {
                    if (typeof showToast === 'function') showToast(detail, 'toast-error', 7000);
                    window.RS.diag('error', '[setup] Hardware identity unlock failed:', detail);
                    return;
                }
                RS.invoke('hw_remove', { hash: hash }).catch(function() {}).finally(function() {
                    resetSetupToStart();
                    if (typeof showToast === 'function') showToast('Security key reset. Create or restore an identity to continue.', 'toast-success', 7000);
                });
            });
            return;
        }
        resetSetupToStart();
        if (typeof showToast === 'function') showToast(detail, 'toast-error', 7000);
        window.RS.diag('error', '[setup] Hardware identity unlock failed:', detail);
    }

    // A failed activation also ends with the switch's closing event. It carries
    // this reply's message, so in either order the toast shows it once.
    RS.invoke('hw_activate_and_unlock', { hash: hash, pin: pin }).then(function(res) {
        if (res && res.ok) {
            // The unlock has already loaded the identity; the stage is final.
            requestNotificationPermissionOnce().then(runConnectingProgress);
            return;
        }
        var detail = (res && res.error) ? res.error : 'Could not unlock the hardware identity.';
        failHardwareUnlock(detail, !!(res && res.locked));
    }).catch(function(err) {
        var detail = (err && err.message) ? err.message : 'Could not unlock the hardware identity.';
        failHardwareUnlock(detail, false);
    });
}

window.completeSetupAfterHardwareIdentity = completeSetupAfterHardwareIdentity;

function startSetupCreate(fromEl) {
    var generateBtn = document.getElementById('setup-generate-btn');
    setupCreatingHere = true;
    if (generateBtn) generateBtn.disabled = true;
    var genStep = document.getElementById('setup-step-generating');
    transitionStep(fromEl || document.getElementById('setup-step-1'), genStep);

    var backendPromise = RS.invoke('api_setup_complete', { args: { display_name: '' } })
        .then(function(data) {
            data = data || {};
            if (data.ok === false) {
                throw new Error(data.error || 'Failed to create identity');
            }
            return data;
        });

    runGenerateProgress(backendPromise)
        .then(function(data) {
            renderSetupAddress(data.lxmf_hash || data.identity_hash || '');
            setupRecoveryIdentity = data.identity_hash || '';
            showSetupRecoveryStep(data.mnemonic || '', genStep);
        })
        .catch(function(err) {
            setupCreatingHere = false;
            transitionStep(genStep, document.getElementById('setup-step-1'));
            if (generateBtn) generateBtn.disabled = false;
            var detail = err ? (err.message || String(err)) : 'Unknown error';
            window.RS.diag('error', '[setup] Create identity failed:', detail);
            if (typeof showToast === 'function') {
                showToast('Could not complete the request: ' + detail, 'toast-error', 5000);
            }
        });
}

function initSetupTooltips() {
    if (RS.ui && typeof RS.ui.bindHelpPopovers === 'function') {
        RS.ui.bindHelpPopovers(document.getElementById('view-setup'));
    }
}

function setSetupButtonBusy(button, label) {
    if (!button) return;
    button.disabled = !!label;
    button.setAttribute('aria-busy', label ? 'true' : 'false');
    if (label) {
        button.dataset.idleLabel = button.dataset.idleLabel || button.textContent;
        button.innerHTML = '<span class="ui-spin" aria-hidden="true"></span>' + escapeHtml(label);
    } else if (button.dataset.idleLabel) {
        button.textContent = button.dataset.idleLabel;
    }
}

document.addEventListener('DOMContentLoaded', function() {

    initSetupTooltips();

    var generateBtn = document.getElementById('setup-generate-btn');
    if (generateBtn) {
        generateBtn.addEventListener('click', function() { chooseSetupPath('create'); });
    }

    var readyBtn = document.getElementById('setup-ready-btn');
    if (readyBtn) readyBtn.addEventListener('click', function() { chooseSetupPath('handover'); });

    // The hand-off cards are drawn when shown; their buttons answer here.
    var setupView = document.getElementById('view-setup');
    if (setupView) {
        setupView.addEventListener('click', function(e) {
            var button = e.target && e.target.closest ? e.target.closest('button') : null;
            if (!button) return;
            if (button.id === 'setup-arrived-save') {
                holdSetupAgreementRoute({ view: 'identity', action: button.getAttribute('data-arrived-action') });
                reloadToAppLanding();
            } else if (button.id === 'setup-arrived-open' || button.id === 'setup-on-open') {
                openRatspeakAndLand();
            } else if (button.id === 'setup-on-get') {
                getRatspeakAndLand();
            } else if (button.id === 'setup-arrived-later' || button.id === 'setup-on-later') {
                reloadToAppLanding();
            } else if (button.id === 'setup-bring-open') {
                bringRatspeakData();
            } else if (button.id === 'setup-bring-new') {
                startWithNewIdentity();
            } else if (button.id === 'setup-older-go') {
                goToOlderRatspeak(button);
            } else if (button.id === 'setup-older-fresh') {
                startFreshBesideRatspeak();
            }
        });
    }

    var alertsOnBtn = document.getElementById('setup-alerts-on-btn');
    if (alertsOnBtn) alertsOnBtn.addEventListener('click', function() { answerSetupAlerts(true); });
    var alertsLater = document.getElementById('setup-alerts-later');
    if (alertsLater) alertsLater.addEventListener('click', function() { answerSetupAlerts(false); });

    var vpnOnBtn = document.getElementById('setup-vpn-on-btn');
    if (vpnOnBtn) {
        vpnOnBtn.addEventListener('click', function() {
            startSetupHost(setupAgreement.lastPath || 'create');
        });
    }

    // Escape is Back on the first run's agreement; an open document keeps its own Escape.
    document.addEventListener('keydown', function(e) {
        if (e.key !== 'Escape' || e.defaultPrevented) return;
        var step = document.getElementById('setup-step-agreement');
        var back = step && step.style.display !== 'none' && step.querySelector('[data-agreement-back]');
        if (!back || document.querySelector('.ui-modal.open, #hw-modal-overlay:not([hidden])')) return;
        e.preventDefault();
        back.click();
    });

    var setupMnemonicCover = document.getElementById('setup-mnemonic-cover');
    if (setupMnemonicCover) {
        setupMnemonicCover.addEventListener('click', function() {
            if (!setupRecoveryMnemonic) return;
            renderSetupPhrase(setupRecoveryWords(setupRecoveryMnemonic));
            // The cover button is gone; keep keyboard focus in the step.
            var copy = document.getElementById('setup-mnemonic-copy-btn');
            if (copy && RS.ui && typeof RS.ui.prefersKeyboardFocus === 'function' && RS.ui.prefersKeyboardFocus()) {
                copy.focus({ preventScroll: true });
            }
        });
    }

    var setupMnemonicCopy = document.getElementById('setup-mnemonic-copy-btn');
    if (setupMnemonicCopy) {
        setupMnemonicCopy.addEventListener('click', function() {
            if (!setupRecoveryMnemonic) return;
            RS.copySecret(setupRecoveryMnemonic).then(function(ok) {
                if (ok) {
                    if (typeof showSecretCopiedToast === 'function') {
                        showSecretCopiedToast('Recovery phrase');
                    }
                } else if (typeof showToast === 'function') {
                    showToast('Could not copy the recovery phrase', 'toast-error', 2000);
                }
            });
        });
    }

    var setupMnemonicConfirm = document.getElementById('setup-mnemonic-confirm');
    if (setupMnemonicConfirm) {
        setupMnemonicConfirm.addEventListener('change', function() {
            var continueBtn = document.getElementById('setup-mnemonic-continue-btn');
            if (continueBtn) continueBtn.disabled = !setupMnemonicConfirm.checked;
        });
    }

    var setupMnemonicContinue = document.getElementById('setup-mnemonic-continue-btn');
    if (setupMnemonicContinue) {
        setupMnemonicContinue.addEventListener('click', function() {
            if (setupMnemonicContinue.disabled) return;
            RS.recoveryPhrase.note(setupRecoveryIdentity, 'saved');
            showSetupIdentityStep(document.getElementById('setup-step-backup'));
        });
    }

    var restoreBack = document.getElementById('setup-restore-back-btn');
    if (restoreBack) restoreBack.addEventListener('click', leaveSetupRestore);
    var importBtn = document.getElementById('setup-import-identity-btn');
    if (importBtn) {
        importBtn.addEventListener('click', function() { chooseSetupPath('restore'); });
    }

    var hardwareKeyBtn = document.getElementById('setup-hardware-key-btn');
    if (hardwareKeyBtn) {
        // Hardware (YubiKey/PIV) identities are desktop-only for now — the
        // `hardware` feature + hw_* commands are gated off on mobile.
        // Mobile needs the wrapped-session model (tap to unlock a software
        // session via on-card ECDH).
        if ((typeof supportsHardwareIdentities === 'function') && !supportsHardwareIdentities()) {
            hardwareKeyBtn.style.display = 'none';
        }
        hardwareKeyBtn.addEventListener('click', function() { chooseSetupPath('hardware'); });
    }

    var finishBtn = document.getElementById('setup-finish-btn');
    if (finishBtn) {
        finishBtn.addEventListener('click', function() {
            dismissSetupKeyboard();
            var displayName = document.getElementById('setup-display-name').value.trim();
            setSetupButtonBusy(finishBtn, 'Starting…');

            RS.invoke('api_setup_complete', { args: { display_name: displayName || '' } })
            .then(function() {
                showSetupConnectingStep(true);
                restartSetupCore();
            })
            .catch(function() {
                setSetupButtonBusy(finishBtn, null);
                if (typeof showToast === 'function') {
                    showToast('Could not complete setup', 'toast-error', 5000);
                }
            });
        });
    }

    var setupNameInput = document.getElementById('setup-display-name');
    if (setupNameInput && finishBtn) {
        setupNameInput.addEventListener('keydown', function(e) {
            if (e.key === 'Enter' && !e.isComposing) {
                e.preventDefault();
                if (!finishBtn.disabled) finishBtn.click();
            }
        });
    }

    var retryBtn = document.getElementById('setup-retry-btn');
    if (retryBtn) {
        retryBtn.addEventListener('click', function() {
            resetSetupStartScreen();
            _setupStartVisibleAt = Date.now();
            var title = document.getElementById('setup-start-title');
            if (title && !isMobile()) title.focus({ preventScroll: true });
            RS.invoke('api_setup_restart').catch(function() {}).then(runConnectingProgress);
        });
    }

    var stampContinue = document.getElementById('setup-stamp-continue');
    if (stampContinue) stampContinue.addEventListener('click', finishSetupStart);

    var copyDetailsBtn = document.getElementById('setup-copy-details-btn');
    if (copyDetailsBtn) {
        copyDetailsBtn.addEventListener('click', function() {
            if (!_setupStartDetail) return;
            Promise.resolve(RS.copyText(_setupStartDetail)).then(function(ok) {
                if (!ok) {
                    if (typeof showToast === 'function') showToast('Could not copy details', 'toast-error', 3000);
                    return;
                }
                copyDetailsBtn.textContent = 'Copied';
                clearTimeout(copyDetailsBtn._rsCopiedTimer);
                copyDetailsBtn._rsCopiedTimer = setTimeout(function() {
                    copyDetailsBtn.textContent = 'Copy details';
                }, 2000);
            });
        });
    }
});

RS.listen('host_state', setupHostChanged);
document.addEventListener('visibilitychange', function() { if (!document.hidden) refreshSetupWelcome(); });
document.addEventListener('rs-window-resumed', refreshSetupWelcome);
document.addEventListener('rs-ratspeak-changed', refreshSetupWelcome);
RS.listen('client_alerts_changed', askAlertPermissionFor);
// The documents load after this script; the check waits for every script.
if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', beginSetupCheck);
else beginSetupCheck();
