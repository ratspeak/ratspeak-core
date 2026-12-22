// Ratspeak's welcome tour, step 1 of 2: connect via internet. Ratspeak
// hands this step to Ratspeak Core and takes the tour back after it.
(function() {
    'use strict';

    var STILL_CONNECTING_MS = 15000;
    var DEFAULT_PORT = 4242;
    var state = { open: false, pending: null, connected: null, slowTimer: null, poll: null, dialog: null };

    function el(id) { return document.getElementById(id); }
    function kit() { return window.RS && RS.kit; }
    function icon(name) { return kit() ? RS.kit.icon(name) : ''; }

    function officialServers() {
        return (typeof PUBLIC_TCP_SERVERS !== 'undefined' ? PUBLIC_TCP_SERVERS : []).filter(function(server) {
            return server.group === 'official';
        });
    }

    // Where Ratspeak Core can be found from now on, said once, per system.
    function homeLine() {
        var lead = 'This is Ratspeak Core. It keeps you connected, and ';
        if (typeof isAndroid === 'function' && isAndroid()) return lead + 'you can open it from Ratspeak’s Settings.';
        // An iPhone's user agent says "like Mac OS X".
        if (typeof isIOS === 'function' && isIOS()) return lead + 'you’ll find it on your Home Screen.';
        var ua = navigator.userAgent || '';
        if (/Mac OS X|Macintosh/.test(ua)) return lead + 'you’ll find it in the menu bar.';
        if (/Windows/.test(ua)) return lead + 'you’ll find it in the notification area of the taskbar.';
        return lead + 'you can open it from your apps.';
    }

    // `host`, `host:port`, `[v6]:port`, with an optional scheme and path.
    function parseAddress(raw) {
        var text = String(raw || '').trim();
        if (!text) return { error: 'Enter a server address.' };
        text = text.replace(/^[a-z][a-z0-9+.-]*:\/\//i, '').replace(/[/?#].*$/, '');
        var host = text;
        var port = DEFAULT_PORT;
        var v6 = /^\[([^\]]+)\](?::(.*))?$/.exec(text);
        if (v6) {
            host = v6[1];
            if (v6[2] !== undefined) port = v6[2];
        } else if ((text.match(/:/g) || []).length === 1) {
            host = text.slice(0, text.indexOf(':'));
            port = text.slice(text.indexOf(':') + 1);
        }
        if (port !== DEFAULT_PORT) {
            if (!/^\d{1,5}$/.test(String(port)) || +port < 1 || +port > 65535) {
                return { error: 'The port must be a number from 1 to 65535.' };
            }
            port = +port;
        }
        if (!host || !/^[a-z0-9.:_-]+$/i.test(host) || /^[.:-]|[.-]$/.test(host)) {
            return { error: 'That isn’t a server address.' };
        }
        return { host: host.toLowerCase(), port: port };
    }

    function serverFor(host, port) {
        var servers = officialServers();
        for (var i = 0; i < servers.length; i++) {
            if (typeof _publicServerMatchesEndpoint === 'function'
                && _publicServerMatchesEndpoint(servers[i], host, port)) return servers[i];
        }
        return null;
    }

    function liveMatch(target) {
        var ifaces = window._hubInterfacesData || window._cachedConfigIfaces || {};
        var clients = Array.isArray(ifaces.tcp_client) ? ifaces.tcp_client : [];
        for (var i = 0; i < clients.length; i++) {
            var iface = clients[i] || {};
            var same = target.server
                ? (typeof _publicServerMatchesEndpoint === 'function'
                    && _publicServerMatchesEndpoint(target.server, iface.target_host, iface.target_port))
                : (String(iface.target_host || '').toLowerCase() === target.host
                    && (parseInt(iface.target_port, 10) || DEFAULT_PORT) === target.port);
            if (!same) continue;
            var live = typeof getInterfaceLiveStatus === 'function' ? getInterfaceLiveStatus(iface.name || '') : null;
            return { iface: iface, online: !!(live && live.online !== false) };
        }
        return null;
    }

    // The live region speaks every state; the rows already show it, so only the slow line is visible.
    function setStatus(text, visible) {
        var status = el('connect-tour-status');
        if (status) status.textContent = text || '';
        var note = el('connect-tour-note');
        if (note) {
            note.textContent = visible ? text : '';
            note.hidden = !visible;
        }
    }

    function setError(text) {
        var error = el('connect-tour-error');
        if (!error) return;
        error.textContent = text || '';
        error.hidden = !text;
    }

    function targetLabel(target) {
        return target.server ? target.server.name : target.host + ':' + target.port;
    }

    function serverMark(server) {
        return '<span class="net-mark is-gem public-server-card--' + escapeHtml(server.tone || '') + '" aria-hidden="true">' + icon('gem') + '</span>';
    }

    function renderServers() {
        var list = el('connect-tour-servers');
        if (!list) return;
        var engaged = !!(state.pending || state.connected);
        var toggle = el('connect-tour-other-toggle');
        if (toggle) toggle.hidden = engaged;
        if (engaged) {
            var other = el('connect-tour-other');
            if (other) other.hidden = true;
            if (toggle) toggle.setAttribute('aria-expanded', 'false');
        }
        var done = el('connect-tour-done');
        if (done) done.setAttribute('aria-disabled', engaged ? 'false' : 'true');
        list.innerHTML = '';
        officialServers().forEach(function(server) {
            var pending = !!(state.pending && state.pending.server === server);
            var connected = !!(state.connected && state.connected.server === server);
            var busy = !!(state.pending || state.connected) && !pending && !connected;
            var row = document.createElement('button');
            row.type = 'button';
            row.className = 'ui-row connect-tour-server' + (pending ? ' is-pending' : '') + (connected ? ' is-connected' : '');
            row.setAttribute('aria-disabled', (busy || pending || connected) ? 'true' : 'false');
            row.setAttribute('aria-label', (connected ? 'Connected to ' : pending ? 'Connecting to ' : 'Connect to ') + server.name);
            var trail = connected
                ? '<span class="net-joined">' + icon('check') + 'Joined</span>'
                : pending
                    ? '<span class="ui-status"><span class="ui-spin" aria-hidden="true"></span>Joining…</span>'
                    : '<span class="ui-btn ui-btn--sm" aria-hidden="true">Join</span>';
            row.innerHTML = serverMark(server) +
                '<span class="ui-row-main"><span class="ui-row-top"><span class="ui-row-title">' + escapeHtml(server.name) + '</span></span></span>' +
                trail;
            row.addEventListener('click', function() {
                if (row.getAttribute('aria-disabled') === 'true') return;
                join(server);
            });
            list.appendChild(row);
        });
    }

    function settle() {
        var target = state.pending || state.connected;
        if (!target) return;
        var match = liveMatch(target);
        if (state.pending && match && match.online) {
            state.connected = state.pending;
            state.pending = null;
            clearTimeout(state.slowTimer);
            setStatus('Connected to ' + targetLabel(state.connected) + '.');
            renderServers();
        }
    }

    // A server with stricter rules says so before the first join, as Network's list does.
    function join(server) {
        var notice = server.joinNotice;
        var asked = notice && typeof rsConfirm === 'function' && !liveMatch({ server: server })
            ? rsConfirm({ title: 'Join ' + server.name + '?', message: notice.message, points: notice.points, note: notice.note, confirmText: 'Join' })
            : Promise.resolve(true);
        return Promise.resolve(asked).then(function(ok) {
            if (ok) connect({ server: server, host: server.host, port: server.port, name: server.name });
        });
    }

    function connect(target) {
        if (state.pending || state.connected) return;
        var existing = liveMatch(target);
        setError('');
        if (existing && existing.online) {
            state.connected = target;
            setStatus('Connected to ' + targetLabel(target) + '.');
            renderServers();
            return;
        }
        state.pending = target;
        setStatus('Connecting to ' + targetLabel(target) + '…');
        renderServers();
        clearTimeout(state.slowTimer);
        state.slowTimer = setTimeout(function() {
            if (state.pending) setStatus('Still connecting. You can go back to Ratspeak while it keeps trying.', true);
        }, STILL_CONNECTING_MS);
        var call = existing && existing.iface && existing.iface.name
            ? RS.invoke('resume_interface', { args: { name: existing.iface.name, iface_type: 'tcp_client' } })
            : RS.invoke('add_tcp_connection', { args: {
                host: target.host, port: target.port, name: target.name,
                ifac_enabled: false, ifac_network_name: '', ifac_passphrase: ''
            } });
        call.then(function() {
            if (typeof refreshConfigInterfaces === 'function') refreshConfigInterfaces();
        }).catch(function(err) {
            clearTimeout(state.slowTimer);
            state.pending = null;
            setStatus('');
            setError((err && err.message) || 'Couldn’t connect. Try another server.');
            renderServers();
        });
    }

    function connectAddress() {
        var parsed = parseAddress(el('connect-tour-address') && el('connect-tour-address').value);
        if (parsed.error) {
            setError(parsed.error);
            return;
        }
        var server = serverFor(parsed.host, parsed.port);
        if (server) { join(server); return; }
        connect({ host: parsed.host, port: parsed.port, name: parsed.host + ':' + parsed.port });
    }

    function toggleOther(force) {
        var toggle = el('connect-tour-other-toggle');
        var other = el('connect-tour-other');
        if (!toggle || !other) return;
        var show = typeof force === 'boolean' ? force : other.hidden;
        other.hidden = !show;
        toggle.setAttribute('aria-expanded', show ? 'true' : 'false');
        if (show && el('connect-tour-address') && !isTouchDevice()) el('connect-tour-address').focus();
        if (!show && typeof force !== 'boolean') toggle.focus();
    }

    // Back to Ratspeak, which carries the tour on (announce) or ends it (skipped).
    function finish(skipped) {
        if (!state.open) return;
        var arg = (!skipped && (state.pending || state.connected)) ? 'announce' : 'skipped';
        close();
        RS.invoke('request_app_route', { args: { app: 'messenger', route: 'tour', arg: arg } })
            .catch(function() {})
            .then(function() {
                if (typeof hasAndroidBridge === 'function' && hasAndroidBridge()
                    && typeof window.RatspeakAndroid.returnToRatspeak === 'function') {
                    window.RatspeakAndroid.returnToRatspeak();
                    return;
                }
                var mobile = typeof isTauriMobile === 'function' && isTauriMobile();
                return RS.invoke(mobile ? 'open_ratspeak' : 'hide_window').catch(function() {});
            });
    }

    function close() {
        state.open = false;
        clearTimeout(state.slowTimer);
        clearInterval(state.poll);
        var dialog = state.dialog;
        state.dialog = null;
        if (dialog && dialog.isOpen()) dialog.close();
    }

    function bodyHtml() {
        return '<p class="connect-tour-home" id="connect-tour-home"></p>' +
            '<p class="connect-tour-lede">Pick a server to reach people anywhere. You can change it later.</p>' +
            '<p class="ui-caption">Run by Ratspeak</p>' +
            '<div class="connect-tour-servers" id="connect-tour-servers"></div>' +
            '<button type="button" class="ui-link connect-tour-other-toggle" id="connect-tour-other-toggle" aria-expanded="false" aria-controls="connect-tour-other">Use another server</button>' +
            '<div class="connect-tour-other" id="connect-tour-other" hidden>' +
                '<div class="ui-field"><label class="ui-label" for="connect-tour-address">Server address</label>' +
                    '<input type="text" id="connect-tour-address" class="ui-input ui-input--mono" inputmode="url" autocapitalize="none" autocorrect="off" spellcheck="false" placeholder="host:port" aria-describedby="connect-tour-address-hint">' +
                    '<p class="ui-help" id="connect-tour-address-hint">For example, 192.0.2.10:4242. Leave out the port to use 4242.</p></div>' +
                '<button type="button" class="ui-btn" id="connect-tour-address-btn">Connect</button>' +
            '</div>' +
            '<p class="ui-error" id="connect-tour-error" role="alert" hidden></p>' +
            '<p class="ui-help connect-tour-note" id="connect-tour-note" hidden></p>' +
            '<p class="ui-sr" id="connect-tour-status" role="status" aria-live="polite"></p>';
    }

    function bind() {
        var skip = el('connect-tour-skip');
        if (skip) skip.addEventListener('click', function() { finish(true); });
        var done = el('connect-tour-done');
        if (done) done.addEventListener('click', function() {
            if (done.getAttribute('aria-disabled') === 'true') return;
            finish(false);
        });
        var toggle = el('connect-tour-other-toggle');
        if (toggle) toggle.addEventListener('click', function() { toggleOther(); });
        var go = el('connect-tour-address-btn');
        if (go) go.addEventListener('click', connectAddress);
        var input = el('connect-tour-address');
        if (input) input.addEventListener('keydown', function(e) {
            if (e.key === 'Enter') { e.preventDefault(); connectAddress(); }
            if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); toggleOther(false); }
        });
    }

    // Close, Esc, the scrim, and a swipe down all end the step the way Skip tour does.
    function open() {
        if (state.open || !kit()) return;
        state.pending = null;
        state.connected = null;
        // A replay shows a server that is already connected as connected.
        officialServers().some(function(server) {
            var match = liveMatch({ server: server });
            if (match && match.online) state.connected = { server: server, host: server.host, port: server.port, name: server.name };
            return !!state.connected;
        });
        state.dialog = RS.kit.dialog({
            head: '<div class="connect-tour-heading"><p class="ui-caption connect-tour-counter">1 of 2</p>' +
                '<h2 class="ui-dialog-title" id="connect-tour-title" tabindex="-1">Connect via internet</h2></div>',
            size: 'md',
            className: 'connect-tour',
            body: bodyHtml(),
            foot: '<button type="button" class="ui-btn ui-btn--quiet" id="connect-tour-skip">Skip tour</button>' +
                '<button type="button" class="ui-btn ui-btn--primary" id="connect-tour-done" aria-disabled="true">Back to Ratspeak</button>',
            focus: '#connect-tour-title',
            onClose: function() { finish(true); }
        });
        state.open = true;
        bind();
        setError('');
        setStatus(state.connected ? 'Connected to ' + targetLabel(state.connected) + '.' : '');
        var home = el('connect-tour-home');
        if (home) home.textContent = homeLine();
        toggleOther(false);
        renderServers();
        clearInterval(state.poll);
        state.poll = setInterval(settle, 1000);
    }

    window.RS = window.RS || {};
    RS.connectTour = { open: open, finish: finish, parseAddress: parseAddress, homeLine: homeLine };
})();
