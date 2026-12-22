package org.ratspeak.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import org.ratspeak.android.RatspeakHostPolicy.Handover
import org.ratspeak.android.RatspeakHostPolicy.MessengerProfile
import org.ratspeak.android.RatspeakHostPolicy.Resident

class RatspeakHostPolicyTest {
    @Test
    fun theOfflineHostStartsOnlyAgreedAndWhileNoHostRuns() {
        val idle = listOf(RatspeakHost.STOPPED, RatspeakHost.FAILED)
        val running = listOf(RatspeakHost.STARTING, RatspeakHost.SERVING)
        for (full in idle) for (offline in idle) {
            assertTrue("$full $offline", RatspeakHostPolicy.startsOffline(full, offline, agreed = true))
            assertFalse(RatspeakHostPolicy.startsOffline(full, offline, agreed = false))
        }
        // A full host already serving is left alone; one offline host at most.
        for (full in running) assertFalse(RatspeakHostPolicy.startsOffline(full, RatspeakHost.STOPPED, agreed = true))
        for (offline in running) assertFalse(RatspeakHostPolicy.startsOffline(RatspeakHost.STOPPED, offline, agreed = true))
    }

    @Test
    fun theOfflineVerdictSaysRunningWhileTheFullHostRuns() {
        val ok = true to "ok"
        assertEquals(ok, RatspeakHostPolicy.offlineVerdict(RatspeakHost.STOPPED, ok))
        assertEquals(false to "schema", RatspeakHostPolicy.offlineVerdict(RatspeakHost.FAILED, false to "schema"))
        assertEquals(false to "running", RatspeakHostPolicy.offlineVerdict(RatspeakHost.SERVING, ok))
        assertEquals(false to "running", RatspeakHostPolicy.offlineVerdict(RatspeakHost.STARTING, ok))
        assertEquals(false to "storage", RatspeakHostPolicy.offlineVerdict(RatspeakHost.STOPPED, null))
    }

    @Test
    fun aStopHoldsUntilAStart() {
        for (action in listOf(
            RatspeakService.ACTION_START_UI,
            RatspeakService.ACTION_USB_ATTACHED,
            RatspeakService.ACTION_BOOT,
            null,
        )) {
            assertEquals(
                action.toString(),
                RatspeakHostPolicy.Start.HOLD_STOPPED,
                RatspeakHostPolicy.startPlan(action, stopped = true, startAtBoot = true, agreed = true),
            )
        }
        assertEquals(
            RatspeakHostPolicy.Start.RUN,
            RatspeakHostPolicy.startPlan(RatspeakService.ACTION_START, stopped = true, startAtBoot = false, agreed = true),
        )
    }

    @Test
    fun nothingStartsTheHostBeforeCoresOwnAgreement() {
        for (action in listOf(
            RatspeakService.ACTION_START,
            RatspeakService.ACTION_START_UI,
            RatspeakService.ACTION_USB_ATTACHED,
            RatspeakService.ACTION_BOOT,
            null,
        )) {
            for (stopped in listOf(true, false)) {
                for (startAtBoot in listOf(true, false)) {
                    assertEquals(
                        "$action stopped=$stopped boot=$startAtBoot",
                        RatspeakHostPolicy.Start.HOLD_SETUP,
                        RatspeakHostPolicy.startPlan(action, stopped, startAtBoot, agreed = false),
                    )
                }
            }
        }
    }

    @Test
    fun noProfileIsTakenOrAskedForBeforeCoresOwnAgreement() {
        val unasked: () -> MessengerProfile = { fail("Ratspeak was asked, which claims its profile"); MessengerProfile.ABSENT }
        for (staged in listOf(true, false)) {
            for (own in listOf(true, false)) {
                assertEquals(Handover.HOLD_SETUP, RatspeakHostPolicy.handoverPlan(false, staged, own, own, unasked))
                assertFalse(RatspeakHostPolicy.importPlan(false, staged, own, unasked))
            }
        }
    }

    @Test
    fun bootFollowsTheSettingAndEverythingElseRuns() {
        assertEquals(
            RatspeakHostPolicy.Start.HOLD_STOPPED,
            RatspeakHostPolicy.startPlan(RatspeakService.ACTION_BOOT, stopped = false, startAtBoot = false, agreed = true),
        )
        assertEquals(
            RatspeakHostPolicy.Start.RUN,
            RatspeakHostPolicy.startPlan(RatspeakService.ACTION_BOOT, stopped = false, startAtBoot = true, agreed = true),
        )
        for (action in listOf(RatspeakService.ACTION_START_UI, RatspeakService.ACTION_USB_ATTACHED, null)) {
            assertEquals(
                RatspeakHostPolicy.Start.RUN,
                RatspeakHostPolicy.startPlan(action, stopped = false, startAtBoot = false, agreed = true),
            )
        }
    }

    @Test
    fun anIntentCanOnlyStartTheNetwork() {
        for (action in listOf(RatspeakService.ACTION_STOP, RatspeakService.ACTION_RESTART)) {
            assertEquals(RatspeakService.ACTION_START_UI, RatspeakHostPolicy.intentAction(action))
        }
        for (action in listOf(
            RatspeakService.ACTION_START_UI,
            RatspeakService.ACTION_START,
            RatspeakService.ACTION_BOOT,
            RatspeakService.ACTION_USB_ATTACHED,
            null,
        )) {
            assertEquals(action, RatspeakHostPolicy.intentAction(action))
        }
    }

    @Test
    fun eachCallerGetsItsOwnKind() {
        assertEquals("network_app", RatspeakHostPolicy.clientKind(ownUid = true, callerPackages = null))
        assertEquals(
            "network_app",
            RatspeakHostPolicy.clientKind(ownUid = true, callerPackages = arrayOf("org.ratspeak.android")),
        )
        assertEquals(
            "messenger",
            RatspeakHostPolicy.clientKind(ownUid = false, callerPackages = arrayOf("org.ratspeak.android")),
        )
        assertEquals(
            "browser",
            RatspeakHostPolicy.clientKind(ownUid = false, callerPackages = arrayOf("org.ratspeak.browser")),
        )
        assertEquals("browser", RatspeakHostPolicy.clientKind(ownUid = false, callerPackages = null))
    }

    @Test
    fun residentsAreSameSignerServicesBoundOnceInOrder() {
        val alerts = Resident("org.ratspeak.android", "org.ratspeak.android.RatspeakAlertService")
        val browser = Resident("org.ratspeak.browser", "org.ratspeak.browser.Alerts")
        val stranger = Resident("com.example.mimic", "com.example.mimic.RatspeakAlertService")
        assertEquals(
            listOf(alerts, browser),
            RatspeakHostPolicy.residentTargets(listOf(browser, stranger, alerts, browser), emptySet()) {
                it != "com.example.mimic"
            },
        )
        assertEquals(
            emptyList<Resident>(),
            RatspeakHostPolicy.residentTargets(listOf(stranger), emptySet()) { false },
        )
    }

    @Test
    fun anAppInstalledWhileServingIsBoundBesideTheOthers() {
        val alerts = Resident("org.ratspeak.android", "org.ratspeak.android.RatspeakAlertService")
        val browser = Resident("org.ratspeak.browser", "org.ratspeak.browser.Alerts")
        assertEquals(
            listOf(alerts),
            RatspeakHostPolicy.residentTargets(listOf(browser, alerts), setOf(browser)) { true },
        )
        assertEquals(
            emptyList<Resident>(),
            RatspeakHostPolicy.residentTargets(listOf(alerts), setOf(alerts)) { true },
        )
    }

    @Test
    fun aHandoverWithNoIdentityHereTakesTheWholeProfileAndNeverHidesIt() {
        val unasked: () -> MessengerProfile = { fail("Ratspeak was asked"); MessengerProfile.ABSENT }
        assertEquals(Handover.FINISH_MOVE, RatspeakHostPolicy.handoverPlan(agreed = true, staged = true, ownIdentity = false, freshStart = false, unasked))
        val expected = mapOf(
            MessengerProfile.ABSENT to Handover.RUN,
            MessengerProfile.NONE to Handover.RUN,
            MessengerProfile.HANDED_OVER to Handover.RUN,
            MessengerProfile.OLD to Handover.BLOCK,
            MessengerProfile.HOLDING to Handover.PULL,
            MessengerProfile.BUSY to Handover.RETRY,
            MessengerProfile.UNREACHABLE to Handover.RETRY,
        )
        for ((messenger, plan) in expected) {
            assertEquals(messenger.name, plan, RatspeakHostPolicy.handoverPlan(true, false, false, false) { messenger })
        }
    }

    @Test
    fun anOlderRatspeakBlocksTheFirstStartUntilThePersonChoosesToStartFresh() {
        assertEquals(Handover.BLOCK, RatspeakHostPolicy.handoverPlan(true, false, false, freshStart = false) { MessengerProfile.OLD })
        assertEquals(Handover.RUN, RatspeakHostPolicy.handoverPlan(true, false, false, freshStart = true) { MessengerProfile.OLD })
        // The choice is about 1.x only: a profile Ratspeak holds is still taken whole, never hidden.
        assertEquals(Handover.PULL, RatspeakHostPolicy.handoverPlan(true, false, false, freshStart = true) { MessengerProfile.HOLDING })
        assertEquals(
            Handover.HOLD_SETUP,
            RatspeakHostPolicy.handoverPlan(false, false, false, freshStart = true) { fail("asked"); MessengerProfile.OLD },
        )
    }

    @Test
    fun aTrustedRatspeakBelowTwoIsOlderAndItsUpdateComesFromWhereItCame() {
        val below = RatspeakHostPolicy.MESSENGER_TWO_VERSION_CODE - 1
        assertEquals(RatspeakHostPolicy.OLDER_FROM_PLAY, RatspeakHostPolicy.olderMessenger(1_000_076L, true, "com.android.vending"))
        assertEquals(RatspeakHostPolicy.OLDER_ELSEWHERE, RatspeakHostPolicy.olderMessenger(below, true, null))
        assertEquals(RatspeakHostPolicy.OLDER_ELSEWHERE, RatspeakHostPolicy.olderMessenger(1_000_075L, true, "com.google.android.packageinstaller"))
        assertEquals(RatspeakHostPolicy.OLDER_NONE, RatspeakHostPolicy.olderMessenger(2_000_000L, true, "com.android.vending"))
        assertEquals("another signer's", RatspeakHostPolicy.OLDER_NONE, RatspeakHostPolicy.olderMessenger(1_000_076L, false, null))
        assertEquals("not installed", RatspeakHostPolicy.OLDER_NONE, RatspeakHostPolicy.olderMessenger(null, true, null))
    }

    @Test
    fun anIdentityHereRunsAndRatspeaksProfileIsStagedBesideItNeverDropped() {
        val unasked: () -> MessengerProfile = { fail("Ratspeak was asked"); MessengerProfile.ABSENT }
        // A stage beside identities waits for the host's import; it is never moved over them.
        assertEquals(Handover.RUN, RatspeakHostPolicy.handoverPlan(agreed = true, staged = true, ownIdentity = true, freshStart = false, unasked))
        assertEquals(Handover.RUN, RatspeakHostPolicy.handoverPlan(agreed = true, staged = false, ownIdentity = true, freshStart = false, unasked))
        assertTrue(RatspeakHostPolicy.importPlan(agreed = true, staged = false, ownIdentity = true) { MessengerProfile.HOLDING })
        for (other in MessengerProfile.values().filter { it != MessengerProfile.HOLDING }) {
            assertFalse(other.name, RatspeakHostPolicy.importPlan(agreed = true, staged = false, ownIdentity = true) { other })
        }
        assertFalse(RatspeakHostPolicy.importPlan(agreed = true, staged = true, ownIdentity = true, unasked))
        // With no identity here the start takes it whole instead.
        assertFalse(RatspeakHostPolicy.importPlan(agreed = true, staged = false, ownIdentity = false, unasked))
    }

    @Test
    fun ratspeaksStatesMapAndAnythingElseIsUnreachable() {
        assertEquals(MessengerProfile.NONE, RatspeakHostPolicy.messengerProfile(0))
        assertEquals(MessengerProfile.HOLDING, RatspeakHostPolicy.messengerProfile(1))
        assertEquals(MessengerProfile.HANDED_OVER, RatspeakHostPolicy.messengerProfile(2))
        assertEquals(MessengerProfile.BUSY, RatspeakHostPolicy.messengerProfile(3))
        assertEquals(MessengerProfile.UNREACHABLE, RatspeakHostPolicy.messengerProfile(7))
    }

    @Test
    fun theCardNamesEachFailure() {
        assertEquals(
            "Another copy of Ratspeak is using your data",
            RatspeakHostPolicy.cardText(RatspeakHost.FAILED, RatspeakHost.REASON_PROFILE_BUSY),
        )
        assertEquals(
            "Ratspeak Core is incomplete. Reinstall it",
            RatspeakHostPolicy.failureText(RatspeakHost.REASON_MISSING_NATIVE),
        )
        assertEquals("Update Ratspeak first", RatspeakHostPolicy.failureText(RatspeakHost.REASON_UPDATE_MESSENGER))
        assertEquals("Open Ratspeak Core and enter your recovery phrase", RatspeakHostPolicy.failureText(RatspeakHost.REASON_KEY_LOST))
        assertEquals(
            "Not enough space to move your data. Free up space, then open Ratspeak Core",
            RatspeakHostPolicy.failureText("no_space:1500000000"),
        )
        assertEquals(
            "Your data wasn't changed. Open Ratspeak Core to try again",
            RatspeakHostPolicy.failureText("adoption_failed"),
        )
        assertEquals("Keeping Ratspeak connected", RatspeakHostPolicy.cardText(RatspeakHost.SERVING, null))
        assertEquals("Starting Ratspeak Core…", RatspeakHostPolicy.cardText(RatspeakHost.STARTING, null))
    }

    @Test
    fun aFailedMovesDetailHasItsStepAndCountsButNoAbsolutePath() {
        val dataDir = "/data/user/0/org.ratspeak.core"
        val step = RatspeakHostPolicy.HandoverStep().apply {
            stage = "copy"
            handover = 2
            files = 4731
            folders = 40
        }
        val error = java.io.IOException("cannot create $dataDir/.handover-incoming/.ratspeak/x and /storage/emulated/0/y")
        assertEquals(
            "stage=copy kind=IOException handover=2 files=4731 folders=40 core=1.0.1/1 messenger=2.0.1/2: " +
                "cannot create .handover-incoming/.ratspeak/x and <path>",
            RatspeakHostPolicy.handoverDetail(step, error, dataDir, "core=1.0.1/1 messenger=2.0.1/2"),
        )
    }

    @Test
    fun aDetailNamesFoldersButNoAttachmentLocationOrFullHash() {
        val dataDir = "/data/user/0/org.ratspeak.core"
        val hash = "0123456789abcdef0123456789abcdef"
        for ((raw, scrubbed) in listOf(
            "$dataDir/.handover-incoming/.ratspeak/identities/$hash/files/1700-ab12_My Photo.jpg (No space left on device)" to
                ".handover-incoming/.ratspeak/identities/01234567/files/<file> (No space left on device)",
            "cannot open /storage/emulated/0/My Files/x y.txt" to "cannot open <path>",
            "C:\\Users\\Ada Lovelace\\x.db: access denied" to "<path>: access denied",
            "open \"/a b/c\" failed" to "open \"<path>\" failed",
            "size 1/2 of a/b" to "size 1/2 of a/b",
        )) {
            assertEquals(raw, scrubbed, RatspeakHostPolicy.scrubPaths(raw, dataDir))
        }
    }

    @Test
    fun anotherAppReadsAStopOnlyWhileItHoldsAndNoHostRuns() {
        assertTrue(RatspeakHostPolicy.stoppedForApps(true, RatspeakHost.STOPPED))
        assertTrue(RatspeakHostPolicy.stoppedForApps(true, RatspeakHost.FAILED))
        assertFalse(RatspeakHostPolicy.stoppedForApps(true, RatspeakHost.STARTING))
        assertFalse(RatspeakHostPolicy.stoppedForApps(true, RatspeakHost.SERVING))
        assertFalse(RatspeakHostPolicy.stoppedForApps(false, RatspeakHost.STOPPED))
    }
}
