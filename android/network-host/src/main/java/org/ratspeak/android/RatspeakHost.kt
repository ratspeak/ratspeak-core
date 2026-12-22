package org.ratspeak.android

import android.os.Looper
import android.os.ParcelFileDescriptor
import java.util.concurrent.CopyOnWriteArraySet
import org.ratspeak.core.client.RatspeakCore

/**
 * `libratspeak_host.so`: the host itself, run only in `:network`. The full
 * host and the offline one (storage alone while Ratspeak Core is off, for
 * [RatspeakOfflineService]) share one native slot, so the profile has one
 * writer; each reports to its own listeners.
 */
object RatspeakHost {
    const val STARTING = RatspeakCore.STARTING
    const val SERVING = RatspeakCore.SERVING
    const val FAILED = RatspeakCore.FAILED
    const val STOPPED = RatspeakCore.STOPPED

    const val REASON_PROFILE_BUSY = "profile_busy"
    const val REASON_NEWER_SCHEMA = "newer_schema"
    const val REASON_STORAGE = "storage"
    const val REASON_MISSING_NATIVE = "missing_native"
    /** Ratspeak from before Ratspeak Core holds the profile and cannot hand it over. */
    const val REASON_UPDATE_MESSENGER = "update_messenger"
    /** This phone lost what opens the profile: a recovery phrase does. */
    const val REASON_KEY_LOST = "key_lost"
    /** Its passcode was not typed since the phone started. */
    const val REASON_PASSCODE_NEEDED = "passcode_needed"
    /** The Keystore did not answer; a later start may work. */
    const val REASON_KEYSTORE_UNAVAILABLE = "keystore_unavailable"
    /** Moving the profile from Ratspeak failed; the next start tries again. */
    const val REASON_HANDOVER = "handover"
    /** STARTING while Ratspeak's profile moves here, which can take minutes. */
    const val REASON_MOVING = "moving"
    /** STOPPED by a client's stop request, not this service's own. */
    const val REASON_CLIENT_STOP = "client_stop"

    fun interface Listener {
        fun onHostState(state: Int, reason: String?)
    }

    @Volatile var state = STOPPED
        private set
    @Volatile var failure: String? = null
        private set
    private val listeners = CopyOnWriteArraySet<Listener>()
    @Volatile var offlineState = STOPPED
        private set
    @Volatile var offlineFailure: String? = null
        private set
    private val offlineListeners = CopyOnWriteArraySet<Listener>()
    @Volatile private var loaded = false

    /** False when the library is missing or broken; nothing can run then. */
    @Synchronized
    fun load(): Boolean {
        if (loaded) return true
        loaded = try {
            System.loadLibrary("ratspeak_host")
            true
        } catch (_: UnsatisfiedLinkError) {
            false
        } catch (_: SecurityException) {
            false
        }
        return loaded
    }

    fun addListener(listener: Listener) {
        listeners.add(listener)
    }

    fun removeListener(listener: Listener) {
        listeners.remove(listener)
    }

    fun addOfflineListener(listener: Listener) {
        offlineListeners.add(listener)
    }

    fun removeOfflineListener(listener: Listener) {
        offlineListeners.remove(listener)
    }

    /** The offline host; returns at once and does nothing while any host runs. */
    fun startOffline(dataDir: String, version: String) {
        if (!load()) {
            publishOffline(FAILED, REASON_MISSING_NATIVE)
            return
        }
        nativeStartOffline(dataDir, version)
    }

    /** Blocks until the offline host has stopped; a full host is left alone. */
    fun stopOffline() {
        if (loaded) nativeStopOffline()
    }

    /** Whether the offline host could serve `root`, as `{ok, reason}` JSON; null without the library. */
    fun offlineProbe(root: java.io.File, agreed: Boolean): String? =
        if (load()) nativeOfflineProbe(root.absolutePath, agreed) else null

    /** Returns at once; the outcome arrives through [Listener]. An offline host is stopped first. */
    fun start(dataDir: String, version: String) {
        if (!load()) {
            publish(FAILED, REASON_MISSING_NATIVE)
            return
        }
        nativeStart(dataDir, version)
    }

    /** Blocks until the host has stopped, within five seconds. */
    fun stop() {
        if (loaded) nativeStop()
    }

    /** No host ran: say why. Main thread. */
    fun fail(reason: String) {
        publish(FAILED, reason)
    }

    /** What the host keeps at the top of its data root, from the host itself; null without the library. */
    fun profileEntries(): List<String>? = if (load()) nativeProfileEntries().toList() else null

    /** The profile at `root` holds an identity's key; false without the library. */
    fun hasIdentity(root: java.io.File): Boolean = load() && nativeHasIdentity(root.absolutePath)

    /**
     * What the profile at `root` holds, as JSON (`handover_check::Summary`), or
     * `{"error": reason}`; `integrity` also runs SQLite's full check.
     */
    fun profileSummary(root: java.io.File, integrity: Boolean): String? =
        if (load()) nativeProfileSummary(root.absolutePath, integrity) else null

    /** The served profile keeps everything a checked copy held (its summary JSON). */
    fun keeps(root: java.io.File, copy: String): Boolean = load() && nativeKeeps(root.absolutePath, copy)

    /**
     * Serves one end of a socket pair as a `kind` client. Takes the
     * descriptor in every case; false when no host serves.
     */
    fun adopt(fd: Int, kind: String): Boolean {
        if (loaded) return nativeAdopt(fd, kind)
        ParcelFileDescriptor.adoptFd(fd).close()
        return false
    }

    internal fun publish(state: Int, reason: String?) {
        check(Looper.myLooper() == Looper.getMainLooper())
        this.state = state
        failure = if (state == FAILED) reason ?: REASON_STORAGE else null
        val detail = if (state == FAILED) failure else reason
        listeners.forEach { it.onHostState(state, detail) }
    }

    internal fun publishOffline(state: Int, reason: String?) {
        check(Looper.myLooper() == Looper.getMainLooper())
        offlineState = state
        offlineFailure = if (state == FAILED) reason ?: REASON_STORAGE else null
        val detail = if (state == STOPPED) reason else offlineFailure
        offlineListeners.forEach { it.onHostState(state, detail) }
    }

    private external fun nativeStart(dataDir: String, version: String)
    private external fun nativeStop()
    private external fun nativeStartOffline(dataDir: String, version: String)
    private external fun nativeStopOffline()
    private external fun nativeOfflineProbe(root: String, agreed: Boolean): String?
    private external fun nativeAdopt(fd: Int, kind: String): Boolean
    private external fun nativeProfileEntries(): Array<String>
    private external fun nativeHasIdentity(root: String): Boolean
    private external fun nativeProfileSummary(root: String, integrity: Boolean): String?
    private external fun nativeKeeps(root: String, copy: String): Boolean
}
