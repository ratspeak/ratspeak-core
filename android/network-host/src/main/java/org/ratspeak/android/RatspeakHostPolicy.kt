package org.ratspeak.android

import org.ratspeak.core.client.IRatspeakProfileHandover
import org.ratspeak.core.client.RatspeakCore

/** The network service's decisions, kept free of Android types for tests. */
object RatspeakHostPolicy {
    enum class Start { RUN, HOLD_STOPPED, HOLD_SETUP }

    /**
     * Nothing starts the host before Ratspeak Core's own agreement is
     * accepted, not even a Start: no app, intent, boot or radio puts it on the
     * network or lets it take a profile first. Then a user's Stop holds until
     * a Start in any app; a window, a plugged-in radio, a sticky restart or
     * boot never overrides it. Boot also needs the start-at-boot setting.
     */
    fun startPlan(action: String?, stopped: Boolean, startAtBoot: Boolean, agreed: Boolean): Start = when {
        !agreed -> Start.HOLD_SETUP
        action == RatspeakService.ACTION_START -> Start.RUN
        stopped -> Start.HOLD_STOPPED
        action == RatspeakService.ACTION_BOOT && !startAtBoot -> Start.HOLD_STOPPED
        else -> Start.RUN
    }

    /**
     * What a start intent may ask. The service is exported and an intent
     * names no sender, so intents only ever start the network; stopping and
     * restarting go through the signer-checked binder.
     */
    fun intentAction(action: String?): String? = when (action) {
        RatspeakService.ACTION_STOP, RatspeakService.ACTION_RESTART -> RatspeakService.ACTION_START_UI
        else -> action
    }

    /**
     * The client kind a trusted caller's connection may use: this package's
     * windows are the network app, Ratspeak's processes the messenger, and any
     * other app signed with the network's key a browser.
     */
    fun clientKind(ownUid: Boolean, callerPackages: Array<String>?): String = when {
        ownUid -> "network_app"
        callerPackages.orEmpty().contains(RatspeakCore.MESSENGER_PACKAGE) -> "messenger"
        else -> "browser"
    }

    /**
     * The offline host starts for a binding only once Ratspeak Core is agreed
     * to and while no host runs: a full host already serving leaves it alone,
     * and one offline host is all there is.
     */
    fun startsOffline(fullState: Int, offlineState: Int, agreed: Boolean): Boolean =
        agreed && fullState.idle() && offlineState.idle()

    /** The person's Stop as another app reads it: the marker stands and no host runs. */
    fun stoppedForApps(marker: Boolean, fullState: Int): Boolean = marker && fullState.idle()

    /** The probe's verdict for another app, unless the full host already runs. */
    fun offlineVerdict(fullState: Int, probe: Pair<Boolean, String>?): Pair<Boolean, String> = when {
        !fullState.idle() -> false to "running"
        probe == null -> false to "storage"
        else -> probe
    }

    private fun Int.idle() = this != RatspeakHost.STARTING && this != RatspeakHost.SERVING

    data class Resident(val packageName: String, val className: String)

    /**
     * The resident-client services to bind: trusted signers only, each once, in a
     * stable order, and none already bound, so an app installed while the
     * network serves is bound beside the rest.
     */
    fun residentTargets(
        found: List<Resident>,
        bound: Set<Resident>,
        trustedSigner: (String) -> Boolean,
    ): List<Resident> =
        found.distinct()
            .filter { it !in bound && trustedSigner(it.packageName) }
            .sortedWith(compareBy(Resident::packageName, Resident::className))

    /** What Ratspeak can say about the profile it holds. */
    enum class MessengerProfile { ABSENT, OLD, NONE, HOLDING, BUSY, HANDED_OVER, UNREACHABLE }

    fun messengerProfile(state: Int): MessengerProfile = when (state) {
        IRatspeakProfileHandover.STATE_NONE -> MessengerProfile.NONE
        IRatspeakProfileHandover.STATE_HOLDING -> MessengerProfile.HOLDING
        IRatspeakProfileHandover.STATE_BUSY -> MessengerProfile.BUSY
        IRatspeakProfileHandover.STATE_HANDED_OVER -> MessengerProfile.HANDED_OVER
        else -> MessengerProfile.UNREACHABLE
    }

    enum class Handover { RUN, PULL, FINISH_MOVE, BLOCK, RETRY, HOLD_SETUP }

    /**
     * Before a host start, with no identity here: a staged profile finishes
     * moving whole, Ratspeak's is pulled when it holds one, and one from before
     * Ratspeak Core (no handover) blocks the start, since a fresh profile would
     * hide the user's, unless the person chose to start fresh: once Ratspeak
     * is updated its profile is offered beside theirs ([importPlan]). With an
     * identity here the host runs, and a stage waits for its import. Before
     * Ratspeak Core's agreement nothing is pulled or moved, and Ratspeak is
     * never asked (asking claims). `messenger` is asked only when needed.
     */
    fun handoverPlan(
        agreed: Boolean,
        staged: Boolean,
        ownIdentity: Boolean,
        freshStart: Boolean,
        messenger: () -> MessengerProfile,
    ): Handover = when {
        !agreed -> Handover.HOLD_SETUP
        ownIdentity -> Handover.RUN
        staged -> Handover.FINISH_MOVE
        else -> when (messenger()) {
            MessengerProfile.ABSENT, MessengerProfile.NONE, MessengerProfile.HANDED_OVER -> Handover.RUN
            MessengerProfile.OLD -> if (freshStart) Handover.RUN else Handover.BLOCK
            MessengerProfile.HOLDING -> Handover.PULL
            MessengerProfile.BUSY, MessengerProfile.UNREACHABLE -> Handover.RETRY
        }
    }

    /**
     * While this host serves its own identities: Ratspeak's profile, if it
     * holds one, is pulled and staged for the import sheet, never left behind
     * unseen. Nothing is asked while a stage already waits, or before
     * Ratspeak Core's agreement.
     */
    fun importPlan(
        agreed: Boolean,
        staged: Boolean,
        ownIdentity: Boolean,
        messenger: () -> MessengerProfile,
    ): Boolean = agreed && !staged && ownIdentity && messenger() == MessengerProfile.HOLDING

    /** Ratspeak 2.0's first versionCode; below it is 1.x, which publishes nothing Ratspeak Core can read. */
    const val MESSENGER_TWO_VERSION_CODE = 2_000_000L
    const val PLAY_STORE = "com.android.vending"

    /** What Ratspeak Core's first run says of an installed Ratspeak older than 2.0. */
    const val OLDER_NONE = 0
    const val OLDER_FROM_PLAY = 1
    const val OLDER_ELSEWHERE = 2

    /**
     * A trusted Ratspeak below 2.0 may hold identities that only its update
     * can bring here; where it came from decides where its update is.
     */
    fun olderMessenger(versionCode: Long?, trusted: Boolean, installer: String?): Int = when {
        versionCode == null || !trusted || versionCode >= MESSENGER_TWO_VERSION_CODE -> OLDER_NONE
        installer == PLAY_STORE -> OLDER_FROM_PLAY
        else -> OLDER_ELSEWHERE
    }

    /** Why the last start failed, beside the profile (`ratspeak_ipc::owner::FAILURE_RECORD_FILE`). */
    const val FAILURE_RECORD = ".ratspeak-host.failure"

    /** How far a move got, for its failure's detail. */
    class HandoverStep {
        var stage = "plan"
        var handover = 0
        var files = 0
        var folders = 0
    }

    /**
     * A failed move's detail for the log and Copy details: its step, the
     * error's kind and message, counts and versions, with the data folder cut
     * to relative paths and any other absolute path hidden.
     */
    fun handoverDetail(step: HandoverStep, error: Throwable, dataDir: String, versions: String): String {
        val message = scrubPaths(error.message.orEmpty(), dataDir)
        return ("stage=${step.stage} kind=${error.javaClass.simpleName} handover=${step.handover} " +
            "files=${step.files} folders=${step.folders} $versions: $message").take(600)
    }

    /**
     * `text` with the data folder cut away, any other absolute path hidden,
     * no attachment's name, and identity hashes cut to 8 digits: the rules
     * the host's own detail follows.
     */
    fun scrubPaths(text: String, dataDir: String): String {
        val relative = if (dataDir.isEmpty()) text else text.replace("$dataDir/", "").replace(dataDir, ".")
        val out = StringBuilder()
        var at = 0
        while (at < relative.length) {
            when {
                relative.startsWith("/files/", at) -> {
                    out.append("/files/<file>")
                    at = pathEnd(relative, at + "/files/".length)
                }
                absoluteAt(relative, at) -> {
                    out.append("<path>")
                    at = pathEnd(relative, at)
                }
                else -> out.append(relative[at++])
            }
        }
        return HASH_RUN.replace(out) { it.value.take(8) }
    }

    private val HASH_RUN = Regex("[0-9a-fA-F]{32,}")

    private fun absoluteAt(text: String, at: Int): Boolean {
        val before = text.getOrNull(at - 1)
        if (before != null && !before.isWhitespace() && before !in "\"'([=") return false
        val rest = text.substring(at)
        return rest.startsWith("/") || rest.startsWith("\\\\") ||
            (rest.length >= 3 && rest[0].isLetter() && rest[1] == ':' && (rest[2] == '\\' || rest[2] == '/'))
    }

    /** Where a path from `at` ends, spaces and all: a closing quote or bracket, " (", ": ", or the end. */
    private fun pathEnd(text: String, at: Int): Int {
        for (index in at until text.length) {
            if (text[index] in "\"')]" || text.startsWith(" (", index) || text.startsWith(": ", index)) return index
        }
        return text.length
    }

    /** How long a start waits for Ratspeak's own host to let the profile go. */
    const val BUSY_WAIT_MS = 15_000L

    /** What the service card says. */
    fun cardText(state: Int, reason: String?): String = when (state) {
        RatspeakHost.SERVING -> "Keeping Ratspeak connected"
        RatspeakHost.FAILED -> failureText(reason)
        else -> "Starting Ratspeak Core…"
    }

    fun failureText(reason: String?): String = when (RatspeakCore.failureReason(reason)) {
        RatspeakHost.REASON_PROFILE_BUSY -> "Another copy of Ratspeak is using your data"
        RatspeakHost.REASON_NEWER_SCHEMA -> "Your data is from a newer Ratspeak Core. Update to open it"
        RatspeakHost.REASON_MISSING_NATIVE -> "Ratspeak Core is incomplete. Reinstall it"
        RatspeakHost.REASON_UPDATE_MESSENGER -> "Update Ratspeak first"
        RatspeakHost.REASON_KEY_LOST -> "Open Ratspeak Core and enter your recovery phrase"
        RatspeakHost.REASON_PASSCODE_NEEDED -> "Open Ratspeak Core and enter your passcode"
        RatspeakHost.REASON_KEYSTORE_UNAVAILABLE -> "This phone's secure storage did not answer. Open Ratspeak Core to try again"
        RatspeakHost.REASON_HANDOVER -> "Could not move your data from Ratspeak. Open Ratspeak Core to try again"
        RatspeakCore.REASON_NO_SPACE -> "Not enough space to move your data. Free up space, then open Ratspeak Core"
        RatspeakCore.REASON_ADOPTION_FAILED -> "Your data wasn't changed. Open Ratspeak Core to try again"
        else -> "Ratspeak Core could not start"
    }
}
