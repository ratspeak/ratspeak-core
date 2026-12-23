package org.ratspeak.core.client

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import java.io.File
import org.json.JSONObject

/**
 * The first-run agreement accepted in the other app, so the documents both
 * show are not asked for twice. Rust calls [elsewhere] by name.
 */
object RatspeakAgreement {
    const val METHOD = "agreement"
    const val KEY_ACCEPTED = "accepted"

    /** What this app's window saved (`ratspeak_shell::agreement`), or null. */
    fun accepted(dataDir: File): String? = try {
        JSONObject(File(dataDir, RatspeakCore.PREFERENCES_FILE).readText())
            .optJSONObject(RatspeakCore.AGREEMENT_PREFERENCE)
            ?.takeIf { it.optJSONObject(RatspeakCore.AGREEMENT_DOCUMENTS) != null }
            ?.toString()
    } catch (_: Exception) {
        null
    }

    /** The other app's, only from a trusted signer. Blocking; never the main thread. */
    @JvmStatic
    fun elsewhere(context: Context): String? = try {
        val other = if (context.packageName == RatspeakCore.PACKAGE) RatspeakCore.MESSENGER_PACKAGE else RatspeakCore.PACKAGE
        if (!RatspeakCore.trustedSigner(context, other)) {
            null
        } else {
            context.contentResolver.call(Uri.parse("content://$other.agreement"), METHOD, null, null)
                ?.getString(KEY_ACCEPTED)
        }
    } catch (_: Exception) {
        null
    }
}

/** Answers [RatspeakAgreement.elsewhere] in the other app. Trusted signers only. */
class RatspeakAgreementProvider : ContentProvider() {
    override fun onCreate(): Boolean = true

    override fun call(method: String, arg: String?, extras: Bundle?): Bundle? {
        if (method != RatspeakAgreement.METHOD) return null
        val context = context ?: return null
        val caller = callingPackage ?: throw SecurityException("no caller")
        if (!RatspeakCore.trustedSigner(context, caller)) throw SecurityException("untrusted caller")
        return Bundle().apply {
            putString(RatspeakAgreement.KEY_ACCEPTED, RatspeakAgreement.accepted(context.dataDir))
        }
    }

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null

    override fun getType(uri: Uri): String? = null

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(uri: Uri, values: ContentValues?, selection: String?, selectionArgs: Array<out String>?): Int = 0
}
