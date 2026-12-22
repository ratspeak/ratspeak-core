package org.ratspeak.core.client

import android.app.backup.BackupAgent
import android.app.backup.BackupDataInput
import android.app.backup.BackupDataOutput
import android.app.backup.FullBackupDataOutput
import android.content.Context
import android.os.ParcelFileDescriptor
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.attribute.BasicFileAttributes

/**
 * Backs up an app that keeps a Ratspeak profile as Auto Backup would, under
 * the app's XML rules, with one more: what lies in the clear goes only into a
 * backup encrypted end to end with the screen lock or a direct phone-to-phone
 * transfer. That is what opens an encrypted profile, which such a copy brings
 * along ([RatspeakProfileBackup.RESTORED_SECRET]), and in a profile not
 * encrypted yet the key and recovery phrase of an identity without a PIN and a
 * channel hub's key. Sealed files always go: restored without the secret, the
 * profile opens with a recovery phrase.
 * Restores are Auto Backup's, under the same XML rules.
 */
abstract class RatspeakProfileBackupAgent : BackupAgent() {
    /** The XML rules' excludes, as paths under the data directory. */
    protected abstract val excluded: List<String>

    override fun onBackup(oldState: ParcelFileDescriptor?, data: BackupDataOutput?, newState: ParcelFileDescriptor?) = Unit

    override fun onRestore(data: BackupDataInput?, appVersionCode: Int, newState: ParcelFileDescriptor?) = Unit

    override fun onFullBackup(data: FullBackupDataOutput) {
        val deviceProtected = createDeviceProtectedStorageContext()
        val skip = excluded.map { File(dataDir, it).canonicalPath }.toSet() +
            systemExcludes(this) + systemExcludes(deviceProtected)
        val clearSecrets = RatspeakProfileBackup.carriesClearSecrets(data.transportFlags)
        for (root in listOfNotNull(dataDir, deviceProtected.dataDir, getExternalFilesDir(null))) {
            RatspeakProfileBackup.files(root, dataDir, skip, clearSecrets).forEach { fullBackupFile(it, data) }
        }
        if (clearSecrets) sendProfileSecret(data)
    }

    /** The backup reads files only, so the secret is one while it is read. */
    private fun sendProfileSecret(data: FullBackupDataOutput) {
        val (_, secret) = try {
            RatspeakProfileSecrets.current(this)
        } catch (_: Exception) {
            null
        } ?: return
        val file = File(dataDir, RatspeakProfileBackup.RESTORED_SECRET)
        try {
            file.writeBytes(secret)
            fullBackupFile(file, data)
        } finally {
            secret.fill(0)
            file.delete()
        }
    }

    private fun systemExcludes(context: Context) =
        listOf(context.cacheDir, context.codeCacheDir, context.noBackupFilesDir).map { it.canonicalPath }
}

object RatspeakProfileBackup {
    private const val KEY = "identity"
    private const val PHRASE = "identity.seed"
    private const val HUB_KEY = "hub_identity_"
    /** `ratspeak_vault::seal`'s first bytes in every file sealed under the profile's key. */
    private val SEALED = "RSSEAL1\n".toByteArray(Charsets.US_ASCII)
    /** Where a protected backup carries what opens the profile; the host moves it to the Keystore (`profile_key`). */
    const val RESTORED_SECRET = ".ratspeak/device.restored"
    /** A debug build's own keystore, a plain file. */
    private const val FILE_KEYSTORE = ".ratspeak/device.key"

    /** A backup encrypted end to end, or a direct transfer, may carry what lies in the clear. */
    fun carriesClearSecrets(transportFlags: Int): Boolean =
        transportFlags and (BackupAgent.FLAG_CLIENT_SIDE_ENCRYPTION_ENABLED or BackupAgent.FLAG_DEVICE_TO_DEVICE_TRANSFER) != 0

    /**
     * Where a key or phrase lies in the clear unless the host sealed it
     * ([isSealed]), by its path under the data directory: each identity's (`.ratspeak/identities/<hash>/`, a removal's
     * retired copy too), the oldest profiles' own key (`.ratspeak/identity`)
     * and any copy of them under `.ratspeak/backups/` (adoption's before-2 copy),
     * with the host's temporary files for them (`<name>.tmp-…`); and each
     * channel hub's key (`.ratspeak/channel_hub/hub_identity_<hash>`, its
     * temporary files too); and a debug build's file keystore.
     */
    fun isClearSecret(relative: String?): Boolean {
        if (relative == FILE_KEYSTORE) return true
        val parts = relative?.split('/') ?: return false
        val name = parts.last()
        if (parts.size == 3 && parts[0] == ".ratspeak" && parts[1] == "channel_hub") return name.startsWith(HUB_KEY)
        val clear = listOf(KEY, PHRASE).any { name == it || name.startsWith("$it.tmp-") }
        return clear && parts[0] == ".ratspeak" &&
            (parts.size == 2 || (parts.size == 4 && parts[1] == "identities") || (parts.size > 2 && parts[1] == "backups"))
    }

    /** Encrypted under the profile's key; a file that cannot be read is not. */
    fun isSealed(file: File): Boolean = try {
        file.inputStream().use { input -> SEALED.all { it.toInt() == input.read() } }
    } catch (e: IOException) {
        false
    }

    /**
     * What goes from `root`, as Auto Backup walks it: regular files and
     * directories, never links, nothing under `skip` (canonical paths), and
     * no clear secret under `dataDir` unless `clearSecrets`. A secret left by
     * a restore never goes: the agent sends the Keystore's own.
     */
    fun files(root: File, dataDir: File, skip: Set<String>, clearSecrets: Boolean): Sequence<File> = sequence {
        val base = dataDir.canonicalPath
        val queue = ArrayDeque(listOf(root))
        while (queue.isNotEmpty()) {
            val file = queue.removeFirst()
            val (path, directory) = try {
                val attributes = Files.readAttributes(file.toPath(), BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
                if (!attributes.isRegularFile && !attributes.isDirectory) continue
                file.canonicalPath to attributes.isDirectory
            } catch (e: IOException) {
                continue
            }
            if (path in skip) continue
            val relative = path.takeIf { it.startsWith("$base/") }?.substring(base.length + 1)
            if (relative == RESTORED_SECRET) continue
            if (!clearSecrets && isClearSecret(relative) && (directory || !isSealed(file))) continue
            if (directory) file.listFiles()?.sortedBy { it.name }?.let { queue.addAll(it) }
            yield(file)
        }
    }
}
