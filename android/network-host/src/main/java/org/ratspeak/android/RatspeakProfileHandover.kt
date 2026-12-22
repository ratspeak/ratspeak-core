package org.ratspeak.android

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.IBinder
import android.os.ParcelFileDescriptor
import android.os.RemoteException
import android.os.StatFs
import android.util.Log as AndroidLog
import java.io.File
import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONObject
import org.ratspeak.core.client.IRatspeakProfileHandover
import org.ratspeak.core.client.RatspeakCore
import org.ratspeak.core.client.RatspeakHandoverManifest
import org.ratspeak.core.client.RatspeakProfileSecrets

/**
 * Moves Ratspeak's profile here: one owner at a time. With no identity
 * here it is pulled before this host's first start and moved in whole; beside
 * identities of this app's own it is pulled while the host serves and staged
 * for the import sheet. Either way the pulled copy is checked before it is
 * sealed, and Ratspeak deletes its copy only once the profile this host serves
 * keeps everything the copy held. Blocking; runs on the service's worker
 * thread, never the main one.
 */
internal object RatspeakProfileHandover {
    private const val TAG = "RatspeakHandover"
    private const val BIND_WAIT_SECONDS = 10L
    private const val BUSY_POLL_MS = 1_000L
    /** Paths per release call, well inside one Binder transaction. */
    private const val RELEASE_CHUNK = 500

    sealed class Outcome {
        object Ready : Outcome()
        object UpdateMessenger : Outcome()
        object Failed : Outcome()
        /** Ratspeak's data is from a newer build; it stays with Ratspeak. */
        object Newer : Outcome()
        /** Only a recovery phrase opens Ratspeak's data, which stays there: it cannot join identities here. */
        object Locked : Outcome()
        data class NoSpace(val shortBy: Long) : Outcome()
        /** Ratspeak Core's agreement is not accepted: nothing moved, and the host holds. */
        object Setup : Outcome()

        /** The service's failure reason, or null to start the host. */
        fun reason(): String? = when (this) {
            Ready -> null
            Setup -> RatspeakCore.REASON_SETUP
            UpdateMessenger -> RatspeakHost.REASON_UPDATE_MESSENGER
            Failed -> RatspeakHost.REASON_HANDOVER
            Newer -> RatspeakHost.REASON_NEWER_SCHEMA
            Locked -> RatspeakHost.REASON_KEY_LOST
            is NoSpace -> RatspeakCore.noSpace(shortBy)
        }
    }

    /** One pull at a time: a start's and a serving host's never overlap. */
    private val lock = Any()
    /** Where the move is, for a failure's detail; guarded by [lock]. */
    private var step = RatspeakHostPolicy.HandoverStep()

    /**
     * Before a start. `moving` hears, from the worker thread, once the
     * profile is on its way here.
     */
    fun prepare(context: Context, moving: () -> Unit = {}): Outcome = synchronized(lock) {
        // Without the host library the start itself reports it.
        val entries = RatspeakHost.profileEntries() ?: return Outcome.Ready
        val staging = RatspeakProfileStaging(context.dataDir)
        step = RatspeakHostPolicy.HandoverStep()
        File(context.dataDir, RatspeakHostPolicy.FAILURE_RECORD).delete()
        try {
            val agreed = RatspeakCore.agreementAccepted(context.dataDir)
            val own = RatspeakHost.hasIdentity(context.dataDir)
            val fresh = RatspeakMessenger.freshStartChosen(context)
            when (RatspeakHostPolicy.handoverPlan(agreed, staging.staged(), own, fresh) { messengerProfile(context, moving) }) {
                RatspeakHostPolicy.Handover.HOLD_SETUP -> Outcome.Setup
                RatspeakHostPolicy.Handover.RUN -> Outcome.Ready
                RatspeakHostPolicy.Handover.BLOCK -> Outcome.UpdateMessenger
                RatspeakHostPolicy.Handover.RETRY -> {
                    recordFailure(context, IOException("Ratspeak did not answer, or stayed busy"))
                    Outcome.Failed
                }
                RatspeakHostPolicy.Handover.FINISH_MOVE -> {
                    moving()
                    finish(context, staging, entries)
                    Outcome.Ready
                }
                RatspeakHostPolicy.Handover.PULL -> {
                    moving()
                    val refused = pull(context, staging, entries)
                    if (refused == null) finish(context, staging, entries)
                    refused ?: Outcome.Ready
                }
            }
        } catch (error: Exception) {
            staging.discard()
            recordFailure(context, error)
            Outcome.Failed
        }
    }

    /** What failed, where, and with what counts: logged in every build, and kept for Copy details. */
    private fun recordFailure(context: Context, error: Exception) {
        val versions = "core=${versionName(context, context.packageName)} " +
            "messenger=${versionName(context, RatspeakCore.MESSENGER_PACKAGE)}"
        val detail = RatspeakHostPolicy.handoverDetail(step, error, context.dataDir.absolutePath, versions)
        AndroidLog.w(TAG, "handover_failed $detail")
        try {
            val record = JSONObject().put("reason", RatspeakHost.REASON_HANDOVER).put("detail", detail).toString()
            val partial = File(context.dataDir, "${RatspeakHostPolicy.FAILURE_RECORD}.partial")
            partial.writeText(record)
            if (!partial.renameTo(File(context.dataDir, RatspeakHostPolicy.FAILURE_RECORD))) partial.delete()
        } catch (_: Exception) {
        }
    }

    private fun versionName(context: Context, packageName: String): String = try {
        context.packageManager.getPackageInfo(packageName, 0).let { "${it.versionName}/${it.longVersionCode}" }
    } catch (_: Exception) {
        "none"
    }

    /**
     * Once this host serves: Ratspeak's copy goes if the served profile keeps
     * everything it held, and a profile Ratspeak still holds beside this
     * app's identities is staged for the import sheet. True when one was.
     */
    fun afterServing(context: Context): Boolean {
        releaseIfDue(context)
        val entries = RatspeakHost.profileEntries() ?: return false
        synchronized(lock) {
            val stage = RatspeakProfileStaging(context.dataDir)
            return try {
                val wanted = RatspeakHostPolicy.importPlan(
                    RatspeakCore.agreementAccepted(context.dataDir),
                    stage.staged(),
                    RatspeakHost.hasIdentity(context.dataDir),
                ) { messengerProfile(context) }
                if (!wanted) return false
                // Asked again each time this host serves; Ratspeak's copy stays whole meanwhile.
                pull(context, stage, entries)?.let { refused ->
                    AndroidLog.w(TAG, "import_pull_refused ${refused.reason()}")
                    return false
                }
                stage.keepForImport()
                true
            } catch (error: Exception) {
                stage.discard()
                AndroidLog.w(TAG, "import_pull_failed ${error.javaClass.simpleName}")
                false
            }
        }
    }

    private fun releaseIfDue(context: Context) {
        val staging = RatspeakProfileStaging(context.dataDir)
        val due = staging.dueRelease() ?: return
        if (!RatspeakHost.keeps(context.dataDir, due.counts)) {
            // Never delete Ratspeak's copy of something this host does not hold.
            AndroidLog.w(TAG, "release_held")
            return
        }
        if (!RatspeakCore.trustedSigner(context, RatspeakCore.MESSENGER_PACKAGE)) {
            staging.released()
            return
        }
        try {
            withHandover(context) { remote ->
                for (chunk in due.paths.chunked(RELEASE_CHUNK)) remote.release(chunk.toTypedArray())
            }
            staging.released()
        } catch (error: Exception) {
            // Kept for the next time this host serves.
            AndroidLog.w(TAG, "release_failed ${error.javaClass.simpleName}")
        }
    }

    private fun messengerProfile(context: Context, moving: () -> Unit = {}): RatspeakHostPolicy.MessengerProfile {
        // Another signer's package is not ours to take data from or trust.
        if (!RatspeakCore.trustedSigner(context, RatspeakCore.MESSENGER_PACKAGE)) {
            return RatspeakHostPolicy.MessengerProfile.ABSENT
        }
        try {
            context.packageManager.getServiceInfo(RatspeakCore.handover(), 0)
        } catch (_: PackageManager.NameNotFoundException) {
            return RatspeakHostPolicy.MessengerProfile.OLD
        }
        // Asking claims the profile: Ratspeak's own host stops and never starts on it again.
        val deadline = System.currentTimeMillis() + RatspeakHostPolicy.BUSY_WAIT_MS
        while (true) {
            val answer = try {
                RatspeakHostPolicy.messengerProfile(withHandover(context) { it.state() })
            } catch (_: Exception) {
                RatspeakHostPolicy.MessengerProfile.UNREACHABLE
            }
            if (answer != RatspeakHostPolicy.MessengerProfile.BUSY || System.currentTimeMillis() >= deadline) {
                return answer
            }
            // Ratspeak holds a profile and lets it go in a moment: the move has begun.
            moving()
            Thread.sleep(BUSY_POLL_MS)
        }
    }

    /** Pulls, checks and seals a copy; null once sealed, else why not (nothing outside staging changed). */
    private fun pull(context: Context, staging: RatspeakProfileStaging, entries: List<String>): Outcome? =
        withHandover(context) { remote ->
            staging.begin()
            step.stage = "list"
            val version = speaks(remote)
            step.handover = version
            val found = listing(entries, version, { entry ->
                val pipe = remote.manifest(entry) ?: throw IOException("Ratspeak sent no listing")
                RatspeakHandoverManifest.read(pipe)
            }) { entry ->
                try {
                    remote.list(entry).orEmpty()
                } catch (error: RemoteException) {
                    AndroidLog.w(TAG, "handover_list_overflow ${error.javaClass.simpleName}")
                    null
                }
            }
            if (found == null) {
                staging.discard()
                return@withHandover Outcome.UpdateMessenger
            }
            val listed = found.filterNot { it.folder }.map { it.path }
            val folders = found.filter { it.folder }.map { it.path }
            val pulled = listed.filter(RatspeakProfileStaging::pulls)
            step.files = pulled.size
            step.folders = folders.size
            var bytes = 0L
            for (path in pulled) {
                val file = remote.open(path) ?: throw IOException("Ratspeak could not open a file")
                file.use { bytes += it.statSize.coerceAtLeast(0L) }
            }
            val shortBy = RatspeakProfileStaging.shortBy(bytes, StatFs(context.dataDir.path).availableBytes)
            if (shortBy > 0) {
                staging.discard()
                return@withHandover Outcome.NoSpace(shortBy)
            }
            step.stage = "copy"
            for (folder in folders.filter(RatspeakProfileStaging::pulls)) staging.folder(folder)
            for (path in pulled) {
                val file = remote.open(path) ?: throw IOException("Ratspeak could not open a file")
                ParcelFileDescriptor.AutoCloseInputStream(file).use { staging.stage(path, it) }
            }
            if (version >= RatspeakHandoverManifest.SECRETS_FROM) {
                step.stage = "secrets"
                val secrets = remote.profileSecrets()
                for (id in secrets?.keySet().orEmpty()) {
                    secrets?.getByteArray(id)?.let { RatspeakProfileSecrets.write(context, id, it) }
                }
            }
            // The copy opens, passes SQLite's check, and is from a build this one reads.
            step.stage = "check"
            val summary = RatspeakHost.profileSummary(staging.root, integrity = true)
                ?: throw IOException("the copy could not be read")
            val checked = JSONObject(summary)
            when (checked.optString("error")) {
                // One Ratspeak could not open either moves whole, for its recovery phrase to open here.
                "" -> if (checked.optString("locked").isNotEmpty() && RatspeakHost.hasIdentity(context.dataDir)) {
                    staging.discard()
                    return@withHandover Outcome.Locked
                }
                RatspeakHost.REASON_NEWER_SCHEMA -> {
                    staging.discard()
                    return@withHandover Outcome.Newer
                }
                else -> throw IOException("the copy is damaged")
            }
            step.stage = "seal"
            val plain = remote.credentials()
            val sealed = plain?.keySet().orEmpty().mapNotNull { id ->
                plain?.getByteArray(id)?.let { secret -> id to RatspeakSharedSecrets.seal(id, secret) }
            }.toMap()
            // Everything listed is released once served, the skipped cache too.
            staging.seal(listed, sealed, summary)
            null
        }

    /**
     * Everything Ratspeak lists under `entries`: streamed from hand-over 2,
     * else in one reply per entry (`oneReply`), whose overflow (null) only
     * Ratspeak's update fixes. A path outside its entry refuses the listing.
     */
    internal fun listing(
        entries: List<String>,
        version: Int,
        streamed: (String) -> List<RatspeakHandoverManifest.Entry>,
        oneReply: (String) -> Array<out String>?,
    ): List<RatspeakHandoverManifest.Entry>? {
        val found = mutableListOf<RatspeakHandoverManifest.Entry>()
        for (entry in entries) {
            val listed = if (version >= RatspeakHandoverManifest.STREAMED_FROM) {
                streamed(entry)
            } else {
                oneReply(entry)?.map { RatspeakHandoverManifest.Entry(it, folder = false) } ?: return null
            }
            for (item in listed) {
                if (!RatspeakProfileStaging.safeRelative(item.path, entry)) throw IOException("refused a listed path")
                found += item
            }
        }
        return found
    }

    /** The hand-over Ratspeak speaks: 1 for Ratspeak 2.0.0, which answers 0 or fails the question. */
    private fun speaks(remote: IRatspeakProfileHandover): Int = try {
        remote.handoverVersion().coerceAtLeast(1)
    } catch (_: RemoteException) {
        1
    }

    private fun finish(context: Context, staging: RatspeakProfileStaging, entries: List<String>) {
        step.stage = "finish"
        staging.finish(entries) { sealed ->
            sealed.forEach { (id, value) -> RatspeakSharedSecrets.installSealed(context, id, value) }
        }
    }

    /** What Ratspeak holds, asked without claiming it. Blocking. */
    fun peek(context: Context): Int = withHandover(context) { it.peek() }

    /** Binds Ratspeak's handover service for one call, after checking its signer. */
    private fun <T> withHandover(context: Context, call: (IRatspeakProfileHandover) -> T): T {
        val binder = AtomicReference<IBinder?>()
        val ready = CountDownLatch(1)
        val connection = object : ServiceConnection {
            override fun onServiceConnected(name: ComponentName, service: IBinder) {
                binder.set(service)
                ready.countDown()
            }

            override fun onServiceDisconnected(name: ComponentName) {
                binder.set(null)
            }

            override fun onBindingDied(name: ComponentName) {
                ready.countDown()
            }

            override fun onNullBinding(name: ComponentName) {
                ready.countDown()
            }
        }
        val intent = Intent().setComponent(RatspeakCore.handover())
        try {
            if (!context.bindService(intent, connection, Context.BIND_AUTO_CREATE)) {
                throw IOException("Ratspeak's handover service is unavailable")
            }
            if (!ready.await(BIND_WAIT_SECONDS, TimeUnit.SECONDS)) throw IOException("Ratspeak did not answer")
            val service = binder.get() ?: throw IOException("Ratspeak's handover service went away")
            return call(IRatspeakProfileHandover.Stub.asInterface(service))
        } finally {
            runCatching { context.unbindService(connection) }
        }
    }
}
