package org.ratspeak.core.client

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.pm.PackageManager
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.hardware.fingerprint.FingerprintManager
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import java.math.BigInteger
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.PrivateKey
import java.security.Signature
import java.security.interfaces.ECPublicKey
import java.security.spec.ECGenParameterSpec
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/**
 * A fingerprint or face as proof for the app's lock (ratspeak-shell's
 * `biometry`): this app's Keystore key signs the host's challenge, once per
 * match, and ends when a finger or face is enrolled. Called off the main thread.
 */
object RatspeakBiometry {
    private const val ALIAS = "ratspeak.applock.v1"
    private const val COORDINATE_BYTES = 32
    private const val PROMPT_MINUTES = 5L

    @Volatile private var covered = false
    private var watching = false

    /** `fingerprint`, `face`, or `none` without a strong one enrolled. */
    @JvmStatic
    fun kind(context: Context): String = when {
        !ready(context) -> "none"
        context.packageManager.hasSystemFeature(PackageManager.FEATURE_FINGERPRINT) -> "fingerprint"
        else -> "face"
    }

    @Suppress("DEPRECATION")
    private fun ready(context: Context): Boolean = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.R ->
            context.getSystemService(BiometricManager::class.java)
                ?.canAuthenticate(BiometricManager.Authenticators.BIOMETRIC_STRONG) == BiometricManager.BIOMETRIC_SUCCESS
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q ->
            context.getSystemService(BiometricManager::class.java)?.canAuthenticate() == BiometricManager.BIOMETRIC_SUCCESS
        else -> context.getSystemService(FingerprintManager::class.java)?.hasEnrolledFingerprints() == true
    }

    private fun keystore(): KeyStore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    /** This app's public point in hex; null before [enroll]. */
    @JvmStatic
    fun key(@Suppress("UNUSED_PARAMETER") context: Context): String? =
        (keystore().getCertificate(ALIAS)?.publicKey as? ECPublicKey)?.let(::point)

    @JvmStatic
    fun forget(@Suppress("UNUSED_PARAMETER") context: Context): String {
        keystore().deleteEntry(ALIAS)
        return "yes"
    }

    /** A new key; its public point in hex. */
    @JvmStatic
    fun enroll(@Suppress("UNUSED_PARAMETER") context: Context): String {
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_SIGN)
            .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
            .setDigests(KeyProperties.DIGEST_SHA256)
            .setUserAuthenticationRequired(true)
            .setInvalidatedByBiometricEnrollment(true)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            spec.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)
        }
        val generator = KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, "AndroidKeyStore")
        generator.initialize(spec.build())
        return point(generator.generateKeyPair().public as ECPublicKey)
    }

    private fun point(key: ECPublicKey): String = "04" + hex(coordinate(key.w.affineX)) + hex(coordinate(key.w.affineY))

    private fun coordinate(value: BigInteger): ByteArray {
        val bytes = value.toByteArray().dropWhile { it == 0.toByte() }.toByteArray()
        return ByteArray(COORDINATE_BYTES - bytes.size) + bytes
    }

    private fun hex(bytes: ByteArray): String = bytes.joinToString("") { "%02x".format(it) }

    /** `<key>:<signature>` in hex, `cancelled`, `changed`, or `unavailable`. */
    @JvmStatic
    fun sign(context: Context, proof: ByteArray): String {
        val store = keystore()
        val key = store.getKey(ALIAS, null) as? PrivateKey ?: return "changed"
        val public = store.getCertificate(ALIAS)?.publicKey as? ECPublicKey ?: return "changed"
        val signature = Signature.getInstance("SHA256withECDSA")
        try {
            signature.initSign(key)
        } catch (_: KeyPermanentlyInvalidatedException) {
            return "changed"
        }
        val done = CountDownLatch(1)
        var answer = "unavailable"
        val callback = object : BiometricPrompt.AuthenticationCallback() {
            override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                answer = runCatching {
                    val signed = requireNotNull(result.cryptoObject?.signature)
                    signed.update(proof)
                    point(public) + ":" + hex(signed.sign())
                }.getOrDefault("unavailable")
                done.countDown()
            }

            override fun onAuthenticationError(code: Int, message: CharSequence?) {
                if (code == BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED || code == BiometricPrompt.BIOMETRIC_ERROR_CANCELED) {
                    answer = "cancelled"
                }
                done.countDown()
            }
        }
        val prompt = BiometricPrompt.Builder(context)
            .setTitle("Unlock Ratspeak")
            .setNegativeButton("Use passcode", context.mainExecutor) { _, _ ->
                answer = "cancelled"
                done.countDown()
            }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) prompt.setConfirmationRequired(false)
        val cancel = CancellationSignal()
        context.mainExecutor.execute {
            prompt.build().authenticate(BiometricPrompt.CryptoObject(signature), cancel, context.mainExecutor, callback)
        }
        if (!done.await(PROMPT_MINUTES, TimeUnit.MINUTES)) cancel.cancel()
        return answer
    }

    /** Recents shows a plain card, not the app; Android 13 and later. Screenshots still work. */
    @JvmStatic
    fun coverInSwitcher(context: Context, on: Boolean) {
        covered = on
        synchronized(this) {
            if (watching || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
            val app = context.applicationContext as? Application ?: return
            app.registerActivityLifecycleCallbacks(Watch)
            watching = true
        }
    }

    private object Watch : Application.ActivityLifecycleCallbacks {
        override fun onActivityPaused(activity: Activity) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) activity.setRecentsScreenshotEnabled(!covered)
        }
        override fun onActivityCreated(activity: Activity, state: Bundle?) = Unit
        override fun onActivityStarted(activity: Activity) = Unit
        override fun onActivityResumed(activity: Activity) = Unit
        override fun onActivityStopped(activity: Activity) = Unit
        override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) = Unit
        override fun onActivityDestroyed(activity: Activity) = Unit
    }
}
