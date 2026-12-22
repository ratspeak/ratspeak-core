// Drives the post-connect summary toast (new paths / announces).
var connectionWatcher = null;

var _initialConnectDone = false;

function showConnectionSummary() {
    if (!connectionWatcher) return;
    connectionWatcher.shown = true;
    connectionWatcher = null;
}

var RNS_CONFIG_NOTICE_KEY = 'ratspeak_rns_config_notice_seen';

// The host repeats the notice for its whole run; show it once, until dismissed.
function _showRnsConfigNoticeOnce(text) {
    try {
        if (localStorage.getItem(RNS_CONFIG_NOTICE_KEY) === text) return false;
    } catch (_) {}
    if (typeof rsAlert !== 'function') return false;
    rsAlert({ title: 'Connections moved', message: text, confirmText: 'OK' }).then(function() {
        try { localStorage.setItem(RNS_CONFIG_NOTICE_KEY, text); } catch (_) {}
    });
    return true;
}

// One-shot bootstrap; subsequent updates arrive via push events.
function _rsBootstrapOnLoad() {
    if (typeof loadIdentities === 'function') loadIdentities();
    // Race-free check for a locked protected identity at boot (the
    // hardware_locked event can fire before this listener attaches). The host
    // refuses a locked identity's data; unlocking reloads the page.
    RS.invoke('api_startup_progress').then(function(data) {
        var locked = !!(data && data.stage === 'hw_locked');
        if (locked && typeof showHwUnlock === 'function') {
            showHwUnlock(data.hw_locked, data.hw_locked_kind);
        }
        if (data && data.storage_warning && typeof showToast === 'function') {
            showToast(data.storage_warning, 'toast-warning', 5000);
        }
        if (data && data.profile_lock_warning && typeof showToast === 'function') {
            showToast(data.profile_lock_warning, 'toast-warning', 5000);
        }
        if (data && data.rns_config_notice) _showRnsConfigNoticeOnce(data.rns_config_notice);
        if (!locked) {
            _rsLoadIdentityViews();
            RS.appLock.arrived();
        }
    }).catch(function() { _rsLoadIdentityViews(); });
}

// The active identity's announces and peers.
function _rsLoadIdentityViews() {
    RS.invoke('api_announces').then(function(data) {
        if (Array.isArray(data)) announceCache = data;
    }).catch(function() {});
    if (typeof PeersCache !== 'undefined' && PeersCache && typeof PeersCache.init === 'function') {
        PeersCache.init().catch(function() {});
        if (typeof PeersCache.refreshPathIndex === 'function') PeersCache.refreshPathIndex();
    }
}

if (document.readyState === 'complete' || document.readyState === 'interactive') {
    _rsBootstrapOnLoad();
} else {
    document.addEventListener('DOMContentLoaded', _rsBootstrapOnLoad);
}

RS.listen('stats_update', function(data) {
    if (!data || typeof data !== 'object') return;
    lastStats = data;
    var ifaces = (data.interface_stats && Array.isArray(data.interface_stats.interfaces)) ? data.interface_stats.interfaces : null;
    if (ifaces) {
        _anyInterfaceOnline = ifaces.some(function(i) { return i && i.online === true; });
        if (_anyInterfaceOnline && typeof scheduleFirstRunTooltip === 'function') {
            scheduleFirstRunTooltip(600);
        }
    }
    if (typeof PeersCache !== 'undefined' && PeersCache) PeersCache.syncPathIndex(data.path_index_revision);
    // The one renderer owns rows, dots and the map.
    renderStats(data);

    if (document.getElementById('node-modal').classList.contains('open')) {
        if (typeof updateHubModalStatusDots === 'function') updateHubModalStatusDots();
    }

});

// Single batched event per poll keeps WebView JNI global refs flat.
RS.listen('peers_updated', function(payload) {
    if (typeof PeersCache === 'undefined' || !PeersCache) return;
    var rows = (payload && Array.isArray(payload.peers)) ? payload.peers : null;
    if (rows) PeersCache.applyBatch(rows);
});
RS.listen('peer_removed', function(payload) {
    if (typeof PeersCache !== 'undefined' && PeersCache) {
        var hash = (payload && typeof payload === 'object') ? payload.hash : payload;
        PeersCache.applyRemoved(hash);
    }
});
// The pruner removes peers a batch per event, so the list re-renders once per batch.
RS.listen('peers_removed', function(payload) {
    if (typeof PeersCache === 'undefined' || !PeersCache) return;
    if (payload && Array.isArray(payload.hashes)) PeersCache.applyRemovedBatch(payload.hashes);
});

// Route changes between polls; the stats that follow carry the revision.
RS.listen('path_index_delta', function(delta) {
    if (typeof PeersCache !== 'undefined' && PeersCache) PeersCache.applyPathIndexDelta(delta);
});

function _renderPathCacheCleared() {
    if (typeof PeersCache !== 'undefined' && PeersCache) PeersCache.clearPathIndex();
    if (typeof lastStats !== 'undefined' && lastStats && typeof lastStats === 'object') {
        lastStats.path_table = [];
        lastStats.path_table_total = 0;
        lastStats.path_table_truncated = false;
        if (typeof renderStats === 'function') renderStats(lastStats);
    }
}

// keepOnFailure: the peers still exist (a bulk delete changed only their
// flags), so a failed reload must not empty the list.
function _reloadPeersAfterCacheClear(keepOnFailure) {
    if (typeof PeersCache === 'undefined' || !PeersCache) return;
    if (typeof RS === 'undefined' || typeof RS.invoke !== 'function') {
        if (!keepOnFailure && typeof PeersCache.clear === 'function') PeersCache.clear();
        return;
    }
    RS.invoke('api_get_peers_snapshot').then(function(rows) {
        if (typeof PeersCache.replace === 'function') {
            PeersCache.replace(rows);
        } else {
            PeersCache.clear();
            if (typeof PeersCache.init === 'function') PeersCache.init().catch(function() {});
        }
    }).catch(function() {
        if (!keepOnFailure && typeof PeersCache.clear === 'function') PeersCache.clear();
    });
}

RS.listen('paths_cleared', function() {
    _renderPathCacheCleared();
});

RS.listen('announces_cleared', function() {
    if (typeof announceCache !== 'undefined') announceCache = [];
    _reloadPeersAfterCacheClear();
});

function _remapOpStatus(step) {
    return step || '';
}

RS.listen('node_operation_status', function(data) {
    if (!data || typeof data !== 'object') return;
    var displayStep = _remapOpStatus(data.step);
    var prefixMap = {
        'add_lora': 'Adding LoRa to',
        'update_lora': 'Updating LoRa on',
        'remove_lora': 'Removing LoRa from',
        'enable_auto': 'Enabling Local Network on',
        'disable_auto': 'Disabling Local Network on',
        'add_tcp': 'Connecting',
        'update_tcp': 'Updating',
        'remove_tcp': 'Disconnecting',
        'add_server': 'Starting server on',
        'update_server': 'Updating server on',
        'remove_server': 'Stopping server on',
        'add_backbone': 'Connecting',
        'update_backbone': 'Updating',
        'remove_backbone': 'Disconnecting',
        'add_backbone_server': 'Starting Backbone server on',
        'update_backbone_server': 'Updating Backbone server on',
        'remove_backbone_server': 'Stopping Backbone server on',
        'pause_interface': 'Pausing',
        'resume_interface': 'Resuming',
        'transport': 'Updating',
        'enable_ble_peer': 'Enabling Bluetooth Peer on',
        'disable_ble_peer': 'Disabling Bluetooth Peer on',
    };
    var prefix = prefixMap[data.operation] || data.operation;
    var nodeName = data.node ? friendlyNode(data.node) : '?';

    if (data.done && data.operation === 'transport') {
        var seg = document.getElementById('transport-mode-seg');
        if (seg) seg.querySelectorAll('[role="radio"]').forEach(function(btn) { btn.disabled = false; });
    }

    var progressDialog = window._activeProgressDialog;
    var progressHandling = progressDialog && progressDialog.isOpen() &&
        (!progressDialog.operation || progressDialog.operation === data.operation);
    // A connection dialog waiting on this operation shows its result itself.
    var dialogResult = typeof connectionDialogOperation === 'function' ? connectionDialogOperation(data) : false;
    // A server save that restarts the network reports its own refusal.
    var commitReports = !!(RS.networkSettings && RS.networkSettings.busy) && /^(add|update)_(backbone_)?server$/.test(data.operation);

    if (progressHandling) {
        if (data.done) {
            if (data.error) {
                var detail = (typeof data.error === 'string') ? data.error : '';
                progressDialog.error(detail ? (displayStep + ': ' + detail) : displayStep);
            } else {
                progressDialog.success(displayStep);
            }
            window._activeProgressDialog = null;
        } else {
            progressDialog.update(displayStep);
        }
    }

    if (data.done && !progressHandling) {
        // Successful lifecycle changes are reflected by the connection row.
        // Only a failure needs to interrupt the user.
        if (data.error && !dialogResult && !commitReports) showToast(displayStep, 'toast-error', 5000);

        if (data.operation === 'add_lora' && !data.error) {
            closeRnodeModal();
        }
        if (data.operation === 'resume_interface' && data.error && typeof clearConnectPublicPending === 'function') {
            clearConnectPublicPending();
        }
    }
    if (data.done && progressHandling) {
        if (data.operation === 'add_lora' && !data.error) {
            closeRnodeModal();
        }
    }

    var hubModalVisible = document.getElementById('node-modal').classList.contains('open');
    var modalStatus = document.getElementById('modal-op-status');
    if (hubModalVisible && modalStatus) {
        if (data.done) {
            modalStatus.textContent = displayStep;
            modalStatus.className = 'modal-op-status ' + (data.error ? 'error' : 'success');
            document.querySelectorAll('#node-modal .danger-btn-sm').forEach(function(btn) {
                btn.disabled = false;
            });
            setTimeout(function() {
                if (typeof loadHubInterfaces === 'function') loadHubInterfaces();
                modalStatus.style.display = 'none';
                if (typeof loadSettingsInterfacesWithRetry === 'function') loadSettingsInterfacesWithRetry(3);
                if (typeof renderMergedConnections === 'function') renderMergedConnections();
            }, 2000);
        } else {
            modalStatus.style.display = 'block';
            modalStatus.textContent = displayStep;
            modalStatus.className = 'modal-op-status active';
        }
    }

    var networkView2 = document.getElementById('view-network');
    var settingsOpStatus = document.getElementById('settings-op-status');
    if (networkView2 && networkView2.classList.contains('active') && settingsOpStatus && !progressHandling) {
        if (data.done) {
            settingsOpStatus.textContent = displayStep;
            settingsOpStatus.className = 'settings-op-status ' + (data.error ? 'error' : 'success');
            document.querySelectorAll('#panel-settings-connections .danger-btn-sm').forEach(function(btn) {
                btn.disabled = false;
            });
            // Delay + retry rides out hub-restart timing.
            setTimeout(function() {
                if (typeof loadSettingsInterfacesWithRetry === 'function') loadSettingsInterfacesWithRetry(3);
                if (typeof renderMergedConnections === 'function') renderMergedConnections();
                settingsOpStatus.style.display = 'none';
                settingsOpStatus.className = 'settings-op-status';
            }, 2000);
        } else {
            settingsOpStatus.style.display = 'block';
            settingsOpStatus.textContent = displayStep;
            settingsOpStatus.className = 'settings-op-status active';
        }
    }
    if (data.done && progressHandling) {
        setTimeout(function() {
            if (typeof loadSettingsInterfacesWithRetry === 'function') loadSettingsInterfacesWithRetry(3);
            if (typeof renderMergedConnections === 'function') renderMergedConnections();
        }, 2000);
    }

    if (dialogResult === 'added') {
        connectionWatcher = {
            startTime: Date.now(),
            initialPathCount: lastStats && lastStats.path_table ? lastStats.path_table.length : 0,
            initialAnnounceCount: typeof announceCache !== 'undefined' ? announceCache.length : 0,
            shown: false,
        };
        setTimeout(function() {
            if (connectionWatcher && !connectionWatcher.shown) {
                showConnectionSummary();
            }
        }, 10000);
    }

});

RS.listen('hub_interfaces_update', function(data) {
    window._hubInterfacesCached = true;
    // Public server matching and duplicate detection use the full payload.
    if (typeof applyNetworkInterfacePayload === 'function') {
        applyNetworkInterfacePayload(data, { render: isViewActive('network') });
    } else {
        window._hubInterfacesData = data || null;
    }
    window._autoEnabled = !!(data && data.auto && data.auto.some(function(entry) {
        var enabled = entry && entry.enabled;
        if (enabled === undefined || enabled === null) enabled = entry && entry.interface_enabled;
        if (enabled === undefined || enabled === null) return true;
        return !/^(false|no|0|off)$/i.test(String(enabled).trim());
    }));
    if (typeof updateFirstRunInterfaceHintGate === 'function') {
        updateFirstRunInterfaceHintGate(data);
    }
    if (typeof updateAutoToggle === 'function') updateAutoToggle();
    if (isViewActive('network')) {
        if (typeof applyNetworkInterfacePayload !== 'function' && typeof renderMergedConnections === 'function') {
            renderMergedConnections();
        }
    } else {
        markViewDirty('network');
    }
    if (isViewActive('settings') && typeof loadSettingsInterfaces === 'function') {
        loadSettingsInterfaces();
    }
});

RS.listen('ble_peer_status_update', function(data) {
    window._blePeerEnabled = !!(data && data.enabled);
    if (data && data.paused !== undefined) window._blePeerPaused = !!data.paused;
    if (data && data.expires_at !== undefined) window._blePeerExpiresAt = data.expires_at;
    if (data && data.duration !== undefined) window._blePeerDuration = data.duration;
    // After enabling, re-poll the probe-backed status so an adapter-off /
    // permission-denied condition surfaces as a clear state instead of the UI
    // sitting on "Scanning…". The per-peer event stream only carries on/starting.
    if (window._blePeerEnabled && typeof window.refreshBlePeerStatus === 'function') {
        setTimeout(function() { window.refreshBlePeerStatus(); }, 2500);
    }
    if (typeof updateBlePeerToggle === 'function') updateBlePeerToggle();
    // Drop per-peer cache on disable so section reverts to "No active peers".
    if (!window._blePeerEnabled) {
        window._blePeers = {};
        window._blePeersByIdentity = {};
        window._bleOrphanIdentities = [];
        window._blePeerState = null;
        window._blePeerCount = 0;
        // Re-enable should start clean; PeripheralUnavailable re-arms on recurrence.
        window._blePeerPeripheralUnavailable = null;
        if (typeof _renderConnectionsFromCache === 'function') _renderConnectionsFromCache();
    }
    if (typeof _refreshBlePeerSectionState === 'function') _refreshBlePeerSectionState();
});

function _bleRerender() {
    if (typeof _renderConnectionsFromCache === 'function') _renderConnectionsFromCache();
    if (typeof _refreshBlePeerSectionState === 'function') _refreshBlePeerSectionState();
}

// Re-render BLE rows when an announce lands after the row is on screen,
// so display_name picks up the now-cached identity.
if (typeof PeersCache !== 'undefined' && PeersCache && typeof PeersCache.subscribe === 'function') {
    PeersCache.subscribe(function() {
        if (!window._blePeers) return;
        for (var addr in window._blePeers) {
            var p = window._blePeers[addr];
            if (p && p.connected) {
                _bleRerender();
                return;
            }
        }
    });
}

// Counts only signed-identity-verified peers. A live GATT connection is not
// message-ready until its announce has authenticated the Reticulum identity.
function _bleConnectedPeerCount() {
    if (typeof window._bleVisiblePeersFromCache === 'function') {
        return window._bleVisiblePeersFromCache().length;
    }
    if (!window._blePeers) return 0;
    var seenIdentities = {};
    var addrs = Object.keys(window._blePeers);
    for (var i = 0; i < addrs.length; i++) {
        var p = window._blePeers[addrs[i]];
        if (!p || !p.connected || p.routable !== true) continue;
        if (p.identity_hash) {
            seenIdentities[p.identity_hash] = true;
        }
    }
    return Object.keys(seenIdentities).length;
}
window._bleConnectedPeerCount = _bleConnectedPeerCount;

// States: off | starting | on | permission_needed | bluetooth_off |
// unavailable | central_only. Fully-blocked explicit overrides win over
// 'central_only'; peripheral-failed beats backend 'on'/'starting'.
function _deriveBlePeerState() {
    var explicit = window._blePeerState;
    var blockedExplicit = explicit === 'off' || explicit === 'unavailable' ||
                          explicit === 'permission_needed' || explicit === 'bluetooth_off';
    if (explicit && explicit !== 'auto' && blockedExplicit) return explicit;
    if (window._blePeerPeripheralUnavailable && window._blePeerEnabled) return 'central_only';
    if (explicit && explicit !== 'auto') return explicit;
    var enabled = !!window._blePeerEnabled;
    var available = window._blePeerAvailable;
    var peerCount = _bleConnectedPeerCount();
    if (available === false) {
        return window._blePeerPermissionHint ? 'permission_needed' : 'unavailable';
    }
    if (!enabled) return 'off';
    return peerCount > 0 ? 'on' : 'starting';
}

// The Bluetooth Peer card reads its state from these caches; redraw Network.
function _refreshBlePeerSectionState() {
    if (RS.networkView) {
        if (window._blePeerEnabled) RS.networkView.bleStarting = false;
        RS.networkView.render();
    }
}
window._refreshBlePeerSectionState = _refreshBlePeerSectionState;

RS.listen('ble_peer_discovered', function(data) {
    if (!data || !data.address) return;
    window._blePeers = window._blePeers || {};
    var existing = window._blePeers[data.address];
    if (existing) {
        existing.rssi = data.rssi;
        if (data.protocol === 'Ratspeak') existing.protocol = 'Ratspeak';
    }
    // Section is active-only; cache discovery so protocol/rssi promote instantly.
    if (!existing) {
        window._blePeers[data.address] = {
            address: data.address,
            rssi: data.rssi,
            protocol: data.protocol || 'Ratspeak',
            connected: false,
        };
    }
});

// On disconnect we stash the identity for ORPHAN_IDENTITY_TTL_MS so a fresh
// reconnect under a different BLE address (iOS RPA rotation) can adopt it
// instantly instead of waiting for the next announce.
window._bleOrphanIdentities = window._bleOrphanIdentities || [];
var ORPHAN_IDENTITY_TTL_MS = 30000;

function _pruneBleOrphanIdentities() {
    var now = Date.now();
    var src = window._bleOrphanIdentities || [];
    window._bleOrphanIdentities = src.filter(function(o) {
        return o && o.expires_at && o.expires_at > now;
    });
}

RS.listen('ble_peer_connected', function(data) {
    if (!data || !data.address) return;
    window._blePeers = window._blePeers || {};
    _pruneBleOrphanIdentities();
    var prior = window._blePeers[data.address] || {};
    var identity = data.identity_hash || '';
    var provisionalIdentity = data.provisional_identity_hash ||
        prior.provisional_identity_hash || '';
    // Adopt the orphan identity only when exactly one is alive (avoids
    // mis-attribution when multiple peers rotate inside the TTL window).
    if (!identity && !provisionalIdentity && window._bleOrphanIdentities.length === 1) {
        provisionalIdentity = window._bleOrphanIdentities[0].identity_hash;
        window._bleOrphanIdentities = [];
    }
    window._blePeers[data.address] = {
        address: data.address,
        identity_hash: identity,
        provisional_identity_hash: provisionalIdentity,
        readiness: identity ? 'routable' : (data.readiness || 'connected'),
        routable: !!identity && data.routable !== false,
        protocol: data.protocol || prior.protocol || 'Ratspeak',
        rssi: prior.rssi,
        connected: true,
        connected_at: prior.connected_at || Date.now(),
    };
    _bleRerender();
});

RS.listen('ble_peer_disconnected', function(data) {
    if (!data || !data.address) return;
    if (window._blePeers && window._blePeers[data.address]) {
        var ident = window._blePeers[data.address].identity_hash;
        delete window._blePeers[data.address];
        // Drop identity from the dedup view when its last address goes.
        if (ident && window._blePeersByIdentity && window._blePeersByIdentity[ident]) {
            delete window._blePeersByIdentity[ident][data.address];
            if (Object.keys(window._blePeersByIdentity[ident]).length === 0) {
                delete window._blePeersByIdentity[ident];
                window._bleOrphanIdentities = window._bleOrphanIdentities || [];
                _pruneBleOrphanIdentities();
                window._bleOrphanIdentities.push({
                    identity_hash: ident,
                    expires_at: Date.now() + ORPHAN_IDENTITY_TTL_MS,
                });
            }
        }
        _bleRerender();
    }
});

RS.listen('ble_peer_rssi', function(data) {
    if (!data || !data.address) return;
    var peer = window._blePeers && window._blePeers[data.address];
    if (peer) peer.rssi = data.rssi;
});

// Fires once per (interface lifetime, peer address) on first signed announce.
// Dedups central + peripheral roles whose BLE addresses differ for the same
// physical device (Apple without bonding).
RS.listen('ble_peer_identity_resolved', function(data) {
    if (!data || !data.address || !data.identity_hash) return;
    window._blePeers = window._blePeers || {};
    var peer = window._blePeers[data.address];
    if (peer) {
        peer.identity_hash = data.identity_hash;
        peer.provisional_identity_hash = '';
        peer.readiness = data.readiness || 'routable';
        peer.routable = data.routable !== false;
    }
    if (!window._blePeersByIdentity) {
        window._blePeersByIdentity = {};
    }
    var set = window._blePeersByIdentity[data.identity_hash];
    if (!set) {
        set = {};
        window._blePeersByIdentity[data.identity_hash] = set;
    }
    set[data.address] = true;
    _bleRerender();
});

RS.listen('ble_peer_peripheral_unavailable', function(data) {
    window._blePeerPeripheralUnavailable = (data && data.reason) || 'Peripheral mode unavailable';
    // The reason is the platform's error (on Windows it names a package format); people get plain words.
    if (typeof showToast === 'function') {
        showToast('Bluetooth Peer connects to nearby devices, but they can’t connect to this one.', 'toast-warning', 5000);
    }
    _bleRerender();
});

// Backend StatusChanged overrides JS-derived state; peer_count only used if
// it exceeds the local count (survives startup races).
RS.listen('ble_peer_status_changed', function(data) {
    if (!data) return;
    window._blePeerState = data.state;
    if (typeof data.peer_count === 'number') window._blePeerCount = data.peer_count;
    _bleRerender();
});

// Whether an announce's destination stamp is still being made; a queued announce waits for it.
window._announceStamp = window._announceStamp || null;
RS.listen('announce_stamp', function(data) {
    if (data && data.state) window._announceStamp = data;
});
RS.invoke('api_startup_progress').then(function(data) {
    if (data && data.stamp && !window._announceStamp) window._announceStamp = data.stamp;
}).catch(function() {});
// The delivery announce left the device: an Announce held for its stamp shows as sent now.
RS.listen('announce_sent', function(data) {
    var at = data && data.at ? data.at * 1000 : Date.now();
    if (RS.networkView && typeof RS.networkView.onAnnounceSent === 'function') RS.networkView.onAnnounceSent(at);
});

// AutoInterface JoinFailed; surface the runtime failure on the matching row.
RS.listen('auto_unavailable', function(data) {
    if (!data) return;
    window._autoUnavailable = {
        interface: data.interface || '',
        nic: data.nic || '',
        reason: data.reason || '',
        platform: data.platform || '',
        at: Date.now()
    };
    if (window._bleDiag) window.RS.diag('log', '[auto_unavailable]', data);
    // Re-render so pill appears immediately (don't wait for next stats_update).
    if (typeof refreshConnectionsList === 'function') {
        try { refreshConnectionsList(); } catch (_) {}
    }
});

// Multicast echo gained/lost per NIC. Windows-only one-shot toast points
// at the Public-profile firewall fix; other platforms only stash state.
window._autoCarrier = window._autoCarrier || {};
window._autoFirewallToastShown = false;
RS.listen('auto_carrier_state', function(data) {
    if (!data || !data.nic) return;
    var key = (data.interface || '') + ':' + data.nic;
    var prev = window._autoCarrier[key];
    var recoveredUnavailable = !!data.ok && !!window._autoUnavailable &&
        window._autoUnavailable.interface === (data.interface || '') &&
        window._autoUnavailable.nic === data.nic;
    if (recoveredUnavailable) window._autoUnavailable = null;
    window._autoCarrier[key] = {
        ok: !!data.ok,
        reason: data.reason || '',
        platform: data.platform || '',
        at: Date.now()
    };
    if (window._bleDiag) window.RS.diag('log', '[auto_carrier_state]', data);
    if (data.platform === 'windows' && !data.ok && !window._autoFirewallToastShown) {
        var prevWasOk = prev && prev.ok === true;
        var firstSinceSpawn = !prev;
        if (prevWasOk || firstSinceSpawn) {
            if (typeof showToast === 'function') {
                showToast(
                    'Local Network is blocked on ' + data.nic +
                    '. Set the active Wi-Fi network to Private in Windows Settings.',
                    'toast-warning',
                    12000
                );
                window._autoFirewallToastShown = true;
            }
        }
    }
    if (recoveredUnavailable && typeof refreshConnectionsList === 'function') {
        try { refreshConnectionsList(); } catch (_) {}
    }
});

// Linux only: BlueZ has no native passkey UI. attempt_id dedupes BlueZ SMP
// retries, dismisses stale modals on attempt bump, and auto-closes via
// ble_rnode_pairing_finished. Apple/Windows show OS dialogs themselves.
window._bleRnodePromptOpen = null;   // { attemptId, sheet, silent }
window._bleRnodeLatestAttempt = 0;   // monotonic latest attempt_id we'll honor

function _bleRnodeDismissModal(record) {
    if (!record) return;
    record.silent = true;
    if (record.sheet && typeof record.sheet._ratspeakDismiss === 'function') {
        try { record.sheet._ratspeakDismiss(); } catch (_) {}
    }
}

// rsPrompt mounts the kit dialog synchronously; the newest one is its sheet.
function _lastPromptSheet() {
    var dialogs = document.querySelectorAll('.ui-modal.open .ui-dialog');
    return dialogs.length ? dialogs[dialogs.length - 1] : null;
}

function _numericPinInput(sheet) {
    var input = sheet && sheet.querySelector('.ui-input');
    if (!input) return;
    input.setAttribute('inputmode', 'numeric');
    input.setAttribute('autocomplete', 'one-time-code');
    input.maxLength = 6;
}

// Also reopened by a tapped Pair with RNode alert (applyAppRoute).
function _promptBleRnodePasskey(data) {
    var device = (data && data.device) || 'RNode';
    var attemptId = (data && typeof data.attempt_id === 'number') ? data.attempt_id : 0;

    // Stale prompt from torn-down attempt; latest-attempt gate guards stacked modals.
    if (attemptId && attemptId < window._bleRnodeLatestAttempt) {
        return;
    }
    if (attemptId > window._bleRnodeLatestAttempt) {
        window._bleRnodeLatestAttempt = attemptId;
    }

    if (window._bleRnodePromptOpen) {
        if (window._bleRnodePromptOpen.attemptId === attemptId) {
            // BlueZ retry of the same attempt — keep existing modal.
            return;
        }
        // Older attempt's modal still up; backend already aborted, just dismiss.
        _bleRnodeDismissModal(window._bleRnodePromptOpen);
        window._bleRnodePromptOpen = null;
    }

    var record = { attemptId: attemptId, sheet: null, silent: false };
    window._bleRnodePromptOpen = record;

    rsPrompt({
        title: 'Pair with ' + device,
        message: 'Enter the 6-digit PIN shown on ' + device + '. No PIN showing? ' +
            'Cancel, put the RNode in pairing mode, and add it again.',
        confirmText: 'Pair',
        cancelText: 'Cancel',
        placeholder: '000000'
    }).then(function(value) {
        var wasCurrent = (window._bleRnodePromptOpen === record);
        if (wasCurrent) window._bleRnodePromptOpen = null;
        // Silent dismiss (pairing_finished / newer attempt) skips cancel/submit.
        if (record.silent) return;
        if (value === null || value === undefined || value === '') {
            if (wasCurrent) RS.invoke('cancel_ble_rnode_pairing').catch(function() {});
            return;
        }
        var digits = String(value).replace(/\D+/g, '');
        var passkey = parseInt(digits, 10);
        if (digits.length !== 6 || isNaN(passkey)) {
            // A typo keeps the pairing: ask again.
            showToast('Enter the 6-digit PIN shown on ' + device + '.', 'toast-warning', 4000);
            if (wasCurrent) _promptBleRnodePasskey(data);
            return;
        }
        RS.invoke('submit_ble_rnode_passkey', { passkey: passkey }).catch(function(err) {
            var msg = (err && err.message) || 'Couldn’t pair. Try again.';
            showToast(msg, 'toast-error', 4000);
        });
    });

    record.sheet = _lastPromptSheet();
    if (record.sheet) {
        record.sheet.setAttribute('data-ble-pair-attempt', String(attemptId));
        _numericPinInput(record.sheet);
    }
}
RS.listen('ble_rnode_passkey_prompt', _promptBleRnodePasskey);

// Tail of linux_trigger_pairing; auto-closes modal bound to the attempt.
RS.listen('ble_rnode_pairing_finished', function(data) {
    var attemptId = (data && typeof data.attempt_id === 'number') ? data.attempt_id : 0;
    var status = (data && data.status) || '';
    if (window._bleDiag) {
        window.RS.diag('log', '[ble_rnode_pairing_finished]', attemptId, status);
    }
    if (!window._bleRnodePromptOpen) return;
    if (window._bleRnodePromptOpen.attemptId !== attemptId) return;
    var record = window._bleRnodePromptOpen;
    window._bleRnodePromptOpen = null;
    _bleRnodeDismissModal(record);
});

// Android BLE connect phases for the add/edit dialog. Retry phases are left
// out so they never overwrite the explained waiting reason.
var _BLE_RNODE_PHASES = {
    finding: 'Looking for the RNode nearby...',
    bonding: 'Pairing... Enter the PIN shown on the RNode.',
    pairing_settle: 'Paired. Reconnecting securely...',
    mtu: 'Negotiating link...',
    discovering: 'Discovering services...',
    subscribing: 'Enabling notifications...',
};
// Android: the network service reports native results as host events.
RS.listen('ble_connect_progress', function(data) {
    if (typeof window._onBleConnectProgress === 'function') window._onBleConnectProgress(data);
});
RS.listen('android_usb_permission', function(data) {
    if (typeof window._onUsbPermissionResult === 'function') window._onUsbPermissionResult(data);
});
RS.listen('android_usb_selector_permission', function(data) {
    if (typeof window._onUsbSelectorPermissionResult === 'function') {
        window._onUsbSelectorPermissionResult(data);
    }
});

window._onBleConnectProgress = function(progress) {
    var pd = window._activeProgressDialog;
    var message = progress && _BLE_RNODE_PHASES[progress.phase];
    // Any later phase means the bond resolved without the prompt.
    if (progress && progress.phase !== 'bonding') _dismissBleRnodePinPrompt();
    if (message && pd && pd.bleRnode && pd.isOpen()) pd.update(message);
};

// Android: Ratspeak, not Android's classic PIN dialog, asks for the RNode PIN.
window._bleRnodePinPrompt = null;

function _dismissBleRnodePinPrompt() {
    var record = window._bleRnodePinPrompt;
    if (!record) return;
    window._bleRnodePinPrompt = null;
    _bleRnodeDismissModal(record);
}

// The network service asks only while this window is on screen.
RS.listen('ble_rnode_pin_request', function(data) { _promptBleRnodePin(data); });

function _promptBleRnodePin(data) {
    var operation = data && data.activity_operation;
    var generation = data && data.native_generation;
    if (typeof operation !== 'string' || typeof generation !== 'string') return;
    _dismissBleRnodePinPrompt();
    var record = { sheet: null, silent: false };
    window._bleRnodePinPrompt = record;

    rsPrompt({
        title: 'Pair with RNode',
        message: 'Enter the 6-digit PIN shown on the RNode.',
        confirmText: 'Pair',
        cancelText: 'Cancel',
        placeholder: '000000'
    }).then(function(value) {
        if (window._bleRnodePinPrompt === record) window._bleRnodePinPrompt = null;
        if (record.silent) return;
        var pd = window._activeProgressDialog;
        if (value === null || value === undefined) {
            if (pd && pd.bleRnode && typeof pd.cancelBleConnect === 'function') {
                pd.cancelBleConnect();
                pd.close();
                window._activeProgressDialog = null;
            }
            return;
        }
        var digits = String(value).replace(/\D+/g, '');
        if (digits.length !== 6) {
            showToast('Enter the 6-digit PIN shown on the RNode.', 'toast-warning', 4000);
            _promptBleRnodePin(data);
            return;
        }
        RS.invoke('submit_ble_rnode_pin', {
            activityOperation: operation,
            nativeGeneration: generation,
            pin: digits
        }).then(function(result) {
            if (!result || result.ok !== true) {
                showToast('Android did not take the PIN. Put the RNode in pairing mode and try again.',
                    'toast-error', 6000);
                return;
            }
            var current = window._activeProgressDialog;
            if (current && current.bleRnode && current.isOpen()) current.update('Checking the PIN...');
        }).catch(function(err) {
            showToast((err && err.message) || 'Could not submit the PIN', 'toast-error', 4000);
        });
    });

    record.sheet = _lastPromptSheet();
    _numericPinInput(record.sheet);
}

// Android hardware lifecycle is owned by Rust + the application-scoped native
// supervisor. The WebView observes closed product state only.
RS.listen('mobile_hardware_state', function(data) {
    data = data || {};
    if (typeof applyMobileHardwareState === 'function') applyMobileHardwareState(data);
    if (data.kind === 'usb_rnode') {
        var usbProgress = window._activeProgressDialog;
        if (data.state === 'detached') {
            showToast('USB RNode disconnected. Reconnect it, then resume the interface.', 'toast-warning', 5000);
        } else if (data.state === 'permission_needed') {
            showToast('USB permission is required to reconnect the RNode.', 'toast-warning', 5000);
        } else if (data.state === 'permission_granted' && usbProgress && usbProgress.isOpen()) {
            usbProgress.update('USB permission granted. Reconnecting...');
        }
        return;
    }
    if (data.kind !== 'ble_rnode') return;
    if (data.state === 'failed' || data.state === 'disabled') _dismissBleRnodePinPrompt();
    var messages = {
        waiting_for_radio: 'Waiting for radio...',
        reconnecting: 'Waiting for radio...',
        connecting: 'Connecting to RNode...',
        initializing: 'Initializing RNode...',
        connected: 'RNode connected',
        disabled: 'RNode disconnected',
        conflict: 'Only one Bluetooth RNode can be active on Android.',
    };
    var message = messages[data.state];
    var waiting = {
        not_reachable: 'Radio not found. Check that it is on, charged, and not connected elsewhere. Retrying...',
        link_lost: 'The RNode connection dropped during setup. Retrying...',
        service_missing: 'The device did not offer the RNode Bluetooth service. Retrying...',
        bluetooth_off: 'Turn on Bluetooth to reconnect the RNode.',
        permission_needed: 'Bluetooth permission is required to use the RNode.',
        radio_unresponsive: 'The RNode connected but did not answer. Reconnecting...',
    };
    if (data.state === 'waiting_for_radio' && waiting[data.reason]) message = waiting[data.reason];
    if (data.state === 'initializing' && data.reason === 'link_limited') {
        message = 'Initializing RNode... This phone kept the Bluetooth link small, which some RNodes cannot use.';
    }
    var pd = window._activeProgressDialog;
    if (data.state === 'failed') {
        var failures = {
            bluetooth_off: 'Turn on Bluetooth to reconnect the RNode.',
            permission_needed: 'Bluetooth permission is required to use the RNode.',
            pairing_required: 'Put the RNode in pairing mode, then retry.',
            bond_timeout: 'Pairing timed out. Put the RNode in pairing mode, then retry.',
            pin_rejected: 'The PIN did not match. Put the RNode in pairing mode, then retry.',
            pairing_window_closed: 'Pairing ran out of time before the PIN was entered. Put the RNode in pairing mode again, then retry.',
            stale_bond: 'Remove the saved Android pairing, then pair the RNode again.',
            bridge_unavailable: 'The Bluetooth RNode service is unavailable.',
            radio_disconnected: 'The RNode disconnected. Ratspeak will keep trying.',
            connect_failed: 'The RNode could not connect.',
            rejected_tx_power: 'The RNode does not support this TX power. Edit the interface.',
            rejected_frequency: 'The RNode does not support this frequency. Edit the interface.',
            rejected_bandwidth: 'The RNode does not support this bandwidth. Edit the interface.',
            rejected_radio_state: 'The RNode could not start its radio with these settings.',
            rejected_settings: 'The RNode did not accept these radio settings. Edit the interface.',
            unsupported_firmware: 'The RNode firmware is too old. Update it, then retry.',
        };
        message = failures[data.reason] || failures.connect_failed;
        if (pd && pd.isOpen()) pd.error(message);
        else showToast(message, 'toast-error', 5000);
        return;
    }
    if (pd && pd.isOpen() && message) pd.update(message);
});

RS.listen('identity_reset', function(data) {
    try {
        localStorage.removeItem('ratspeak_identity_hash');
        localStorage.removeItem('ratspeak_identity_name');
        for (var i = localStorage.length - 1; i >= 0; i--) {
            var k = localStorage.key(i);
            if (k && k.indexOf('ratspeak_identity_') === 0) {
                localStorage.removeItem(k);
            }
        }
    } catch (_) {}
    // Drop cached peers immediately so pre-reset rows don't flash before reload.
    if (typeof PeersCache !== 'undefined' && PeersCache && typeof PeersCache.clear === 'function') {
        PeersCache.clear();
    }
    waitForServerAndReload(20, '/');
});

RS.listen('system_status', function(data) {
    if (!data || typeof data !== 'object') return;
    if (data.status === 'ready') {
        _initialConnectDone = true;
        if (typeof loadIdentities === 'function') loadIdentities();
        return;
    }
    if (!_initialConnectDone) _initialConnectDone = true;
});

RS.listen('identity_error', function(data) {
    var msg = (data && data.error) ? data.error : 'Could not update the identity';
    var toastClass = (data && data.degraded) ? 'toast-error' : 'toast-warning';
    var duration = (data && data.degraded) ? 12000 : 6000;
    showToast(msg, toastClass, duration);

    var switchBtns = document.querySelectorAll('.identity-switch-btn');
    switchBtns.forEach(function(btn) {
        btn.textContent = 'Select';
        btn.disabled = false;
    });
});

// A database write failed; the core sends each operation once per session.
RS.listen('storage_error', function(data) {
    if (!data || !data.details) return;
    var details = String(data.details);
    showToast(String(data.message || "Ratspeak couldn't save some changes."), 'toast-error', 5000, function() {
        Promise.resolve(RS.copyText(details)).then(function(copied) {
            if (copied) showCopyConfirmationToast('Details');
            else showToast('Could not copy details', 'toast-error', 3000);
        });
    }, 'Copy details');
});

