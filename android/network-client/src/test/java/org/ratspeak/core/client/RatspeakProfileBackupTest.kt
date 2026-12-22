package org.ratspeak.core.client

import android.app.backup.BackupAgent
import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class RatspeakProfileBackupTest {
    private val hash = "0123456789abcdef0123456789abcdef"

    @Test
    fun onlyAnEncryptedBackupOrADirectTransferCarriesClearSecrets() {
        assertFalse(RatspeakProfileBackup.carriesClearSecrets(0))
        assertTrue(RatspeakProfileBackup.carriesClearSecrets(BackupAgent.FLAG_CLIENT_SIDE_ENCRYPTION_ENABLED))
        assertTrue(RatspeakProfileBackup.carriesClearSecrets(BackupAgent.FLAG_DEVICE_TO_DEVICE_TRANSFER))
        assertTrue(RatspeakProfileBackup.carriesClearSecrets(BackupAgent.FLAG_CLIENT_SIDE_ENCRYPTION_ENABLED or 8))
        assertFalse(RatspeakProfileBackup.carriesClearSecrets(4 or 8))
    }

    @Test
    fun clearSecretsAreTheKeysAndPhrasesTheHostKeepsUnsealed() {
        for (path in listOf(
            ".ratspeak/identities/$hash/identity",
            ".ratspeak/identities/$hash/identity.seed",
            ".ratspeak/identities/$hash/identity.tmp-412-0",
            ".ratspeak/identities/$hash/identity.seed.tmp-412-3",
            ".ratspeak/identities/$hash.namespace-retired/identity",
            ".ratspeak/identity",
            ".ratspeak/identity.tmp-9-1",
            ".ratspeak/backups/before-2/identities/$hash/identity",
            ".ratspeak/backups/before-2/identities/$hash/identity.seed",
            ".ratspeak/backups/before-2.partial/identities/$hash/identity",
            ".ratspeak/backups/before-2.partial/identities/$hash/identity.seed",
            ".ratspeak/backups/before-2/identities/$hash.namespace-retired/identity",
            ".ratspeak/backups/before-2/identity",
            // A channel hub's key lies in the clear too, so backups leave it out.
            ".ratspeak/channel_hub/hub_identity_$hash",
            ".ratspeak/channel_hub/hub_identity_$hash.tmp-412-7",
            ".ratspeak/device.key",
        )) assertTrue(path, RatspeakProfileBackup.isClearSecret(path))
        for (path in listOf(
            null,
            ".ratspeak/identities/$hash/identity.enc",
            ".ratspeak/identities/$hash/identity.enc.tmp-412-0",
            ".ratspeak/identities/$hash/identity.enc.candidate-0f",
            ".ratspeak/identities/$hash/identity.hwid",
            ".ratspeak/identities/$hash/files/identity",
            ".ratspeak/identities/identity",
            ".ratspeak/ratspeak.db",
            ".ratspeak/profile.key",
            ".ratspeak/backups/before-2/ratspeak.db",
            ".ratspeak/backups/before-2/identities/$hash/identity.enc",
            ".ratspeak/backups/before-2/identities/$hash/identity.hwid",
            ".ratspeak/channel_hub/hub_registry.db",
            ".ratspeak/channel_hub/$hash/hub_identity_$hash",
            "channel_hub/hub_identity_$hash",
            ".handover-incoming/.ratspeak/identities/$hash/identity",
            "identities/$hash/identity",
            "files/identity",
        )) assertFalse(path.toString(), RatspeakProfileBackup.isClearSecret(path))
    }

    @Test
    fun theWalkSkipsLinksExcludesAndClearSecretsUnlessAllowed() {
        val data = Files.createTempDirectory("backup").toFile().canonicalFile
        try {
            fun file(path: String) = File(data, path).apply { parentFile!!.mkdirs(); writeText("x") }
            file(".ratspeak/ratspeak.db")
            file(".ratspeak/identities/$hash/identity")
            file(".ratspeak/identities/$hash/identity.seed")
            file(".ratspeak/identities/$hash/identity.enc")
            file(".ratspeak/identity")
            file(".ratspeak/channel_hub/hub_identity_$hash")
            file("shared_prefs/shared_instance_credentials.xml")
            file("shared_prefs/settings.xml")
            file("cache/big")
            file(".handover-incoming/.ratspeak/ratspeak.db")
            Files.createSymbolicLink(File(data, "outside").toPath(), Files.createTempDirectory("elsewhere"))
            val skip = listOf("cache", ".handover-incoming", "shared_prefs/shared_instance_credentials.xml")
                .map { File(data, it).canonicalPath }.toSet()

            fun walked(clear: Boolean) = RatspeakProfileBackup.files(data, data, skip, clear)
                .map { it.canonicalPath.removePrefix(data.path).removePrefix("/") }.toSet()

            val always = setOf(
                "", ".ratspeak", ".ratspeak/ratspeak.db", ".ratspeak/identities", ".ratspeak/identities/$hash",
                ".ratspeak/identities/$hash/identity.enc", ".ratspeak/channel_hub", "shared_prefs", "shared_prefs/settings.xml",
            )
            val clear = setOf(
                ".ratspeak/identity", ".ratspeak/identities/$hash/identity", ".ratspeak/identities/$hash/identity.seed",
                ".ratspeak/channel_hub/hub_identity_$hash",
            )
            assertEquals(always, walked(clear = false))
            assertEquals(always + clear, walked(clear = true))
        } finally {
            data.deleteRecursively()
        }
    }

    @Test
    fun aSealedKeyGoesInEveryBackupAndARestoredSecretInNoWalk() {
        val data = Files.createTempDirectory("backup").toFile().canonicalFile
        try {
            fun file(path: String, text: String) = File(data, path).apply { parentFile!!.mkdirs(); writeText(text) }
            file(".ratspeak/identities/$hash/identity", "RSSEAL1\nsealed")
            file(".ratspeak/identities/$hash/identity.seed", "RSSEAL2\nsealed")
            file(".ratspeak/channel_hub/hub_identity_$hash", "RSSEAL")
            file(".ratspeak/profile.key", "{}")
            file(".ratspeak/device.key", "x")
            file(".ratspeak/device.restored", "x")

            fun walked(clear: Boolean) = RatspeakProfileBackup.files(data, data, emptySet(), clear)
                .filter { it.isFile }.map { it.name }.toSet()

            assertEquals(setOf("identity", "profile.key"), walked(clear = false))
            assertEquals(
                setOf("identity", "identity.seed", "hub_identity_$hash", "profile.key", "device.key"),
                walked(clear = true),
            )
        } finally {
            data.deleteRecursively()
        }
    }

    @Test
    fun anEncryptedProfileIsNamedByItsKeyFileOrTheCopy() {
        val data = Files.createTempDirectory("profile").toFile()
        try {
            val dir = File(data, ".ratspeak").apply { mkdirs() }
            assertFalse(RatspeakProfileSecrets.encrypted(data))
            assertEquals(null, RatspeakProfileSecrets.profileId(data))
            File(dir, "profile.key.copy").writeText("{\n  \"version\": 1,\n  \"profile\": \"$hash\",\n  \"identities\": {}\n}")
            assertTrue(RatspeakProfileSecrets.encrypted(data))
            assertEquals(hash, RatspeakProfileSecrets.profileId(data))
            File(dir, "profile.key").writeText("damaged")
            assertEquals(hash, RatspeakProfileSecrets.profileId(data))
        } finally {
            data.deleteRecursively()
        }
    }

    @Test
    fun adoptionsCopyNeverCarriesClearKeysUnencryptedEvenUnexcluded() {
        val data = Files.createTempDirectory("backup").toFile().canonicalFile
        try {
            fun file(path: String) = File(data, path).apply { parentFile!!.mkdirs(); writeText("x") }
            val copy = ".ratspeak/backups/before-2"
            file("$copy/ratspeak.db")
            file("$copy/identities/$hash/identity")
            file("$copy/identities/$hash/identity.seed")
            file("$copy/identities/$hash/identity.enc")
            file(".ratspeak/backups/before-2.partial/identities/$hash/identity")

            fun walked(skip: Set<String>, clear: Boolean) = RatspeakProfileBackup.files(data, data, skip, clear)
                .map { it.canonicalPath.removePrefix(data.path).removePrefix("/") }.toSet()

            val unexcluded = walked(emptySet(), clear = false)
            assertTrue(unexcluded.none { it.endsWith("/identity") || it.endsWith("/identity.seed") })
            assertTrue("$copy/identities/$hash/identity.enc" in unexcluded)
            assertTrue("$copy/identities/$hash/identity" in walked(emptySet(), clear = true))

            val excluded = setOf(File(data, ".ratspeak/backups").canonicalPath)
            for (clear in listOf(false, true)) {
                assertEquals(setOf("", ".ratspeak"), walked(excluded, clear))
            }
        } finally {
            data.deleteRecursively()
        }
    }
}
