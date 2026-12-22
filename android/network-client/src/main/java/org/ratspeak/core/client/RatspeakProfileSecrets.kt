package org.ratspeak.core.client

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * The secret that opens an encrypted profile on this device, sealed by a
 * Keystore key that never leaves it. Not in any backup: a restored profile
 * opens with a recovery phrase. Only the host that holds the profile's owner
 * lock calls this (ratspeak-vault), so no two processes write one file.
 */
object RatspeakProfileSecrets {
    private const val ALIAS = "ratspeak.profile.v1"
    private const val DIRECTORY = "profile-secrets"
    private const val IV_BYTES = 12
    private const val TAG_BITS = 128
    private val ID = Regex("^[A-Za-z0-9-]{1,64}$")

    private fun store(): KeyStore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    private fun newKey(): SecretKey =
        KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply {
            // Usable while the device is locked: messages arrive then too.
            init(KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setRandomizedEncryptionRequired(true)
                .build())
        }.generateKey()

    private fun file(context: Context, id: String): File {
        require(ID.matches(id))
        return File(File(context.noBackupFilesDir, DIRECTORY), id)
    }

    @JvmStatic
    @Synchronized
    fun write(context: Context, id: String, secret: ByteArray) {
        try {
            val target = file(context, id)
            val key = store().getKey(ALIAS, null) as? SecretKey ?: newKey()
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, key)
            cipher.updateAAD(id.toByteArray(Charsets.UTF_8))
            val sealed = cipher.iv + cipher.doFinal(secret)
            check(target.parentFile!!.isDirectory || target.parentFile!!.mkdirs())
            val atomic = AtomicFile(target)
            val out = atomic.startWrite()
            try {
                out.write(sealed)
                atomic.finishWrite(out)
            } catch (error: Exception) {
                atomic.failWrite(out)
                throw error
            }
        } finally {
            secret.fill(0)
        }
    }

    /** Null when this device has no secret for the profile, or lost the key that sealed it. */
    @JvmStatic
    @Synchronized
    fun read(context: Context, id: String): ByteArray? {
        val target = file(context, id)
        if (!target.isFile) return null
        val key = store().getKey(ALIAS, null) as? SecretKey ?: return null
        val sealed = AtomicFile(target).readFully()
        if (sealed.size <= IV_BYTES) return null
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_BITS, sealed, 0, IV_BYTES))
        cipher.updateAAD(id.toByteArray(Charsets.UTF_8))
        return try {
            cipher.doFinal(sealed, IV_BYTES, sealed.size - IV_BYTES)
        } catch (_: AEADBadTagException) {
            null
        }
    }

    @JvmStatic
    @Synchronized
    fun delete(context: Context, id: String) {
        val target = file(context, id)
        AtomicFile(target).delete()
        check(!target.exists())
    }
}
