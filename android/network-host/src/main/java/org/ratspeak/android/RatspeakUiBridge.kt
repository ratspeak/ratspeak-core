package org.ratspeak.android

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.provider.Settings
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.core.net.toUri

/**
 * What Ratspeak Core's window asks of Android itself: permission states
 * and the system settings screens. Nothing here touches the host.
 */
@SuppressLint("StaticFieldLeak") // The application context only.
object RatspeakUiBridge {
    private const val SECRET_CLEAR_MS = 60_000L
    @Volatile private var context: Context? = null

    @JvmStatic
    fun initialize(context: Context) {
        this.context = context.applicationContext
        RatspeakClipboard.initialize(context.applicationContext)
    }

    /**
     * The window is on screen from its activity's onStart to its onStop; a
     * dialog over it pauses it but leaves it seen. Tells the window's library
     * (its host link), which the harness has none of.
     */
    @JvmStatic
    fun windowStarted() {
        runCatching { nativeWindowVisible(true) }
    }

    @JvmStatic
    fun windowStopped() {
        runCatching { nativeWindowVisible(false) }
    }

    /** A file picker or camera this window opens is not leaving the app, for the lock's sake. */
    @JvmStatic
    fun windowPicking(picking: Boolean) {
        runCatching { nativePicking(picking) }
    }

    @JvmStatic
    private external fun nativeWindowVisible(visible: Boolean)

    @JvmStatic
    private external fun nativePicking(picking: Boolean)

    /**
     * The window's process holds no session (the network runs in `:network`),
     * so it ends with its activity: here, on the main thread after the
     * activity's teardown. Left to the runtime, the last window's close exits
     * from its own thread, and the process's exit handlers then run under the
     * VM's live threads and abort it. Each window's run loop keeps that exit
     * from happening first.
     */
    @JvmStatic
    fun windowDestroyed(activity: Activity) {
        if (activity.isChangingConfigurations) return
        Process.killProcess(Process.myPid())
    }

    @JvmStatic
    fun notificationAuthorizationStatus(): String {
        val context = context ?: return "unavailable"
        val permissionRequired = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU
        val permissionGranted = !permissionRequired || ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        val manager = context.getSystemService(NotificationManager::class.java)
        val channelEnabled = manager?.getNotificationChannel(RatspeakService.NETWORK_CHANNEL_ID)?.importance !=
            NotificationManager.IMPORTANCE_NONE
        return RatspeakMobilePolicy.notificationAuthorizationState(
            permissionRequired,
            permissionGranted,
            NotificationManagerCompat.from(context).areNotificationsEnabled(),
            channelEnabled,
        )
    }

    @JvmStatic
    fun openNotificationSettings(): Boolean {
        val context = context ?: return false
        return startSettings(
            Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                .putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName),
        ) || openAppPermissionSettings()
    }

    /** Where a stale RNode pairing is forgotten; user action only. */
    @JvmStatic
    fun openBluetoothSettings(): Boolean = startSettings(Intent(Settings.ACTION_BLUETOOTH_SETTINGS))

    /** The only grant path once Android stops showing the permission prompt. */
    @JvmStatic
    fun openAppPermissionSettings(): Boolean {
        val context = context ?: return false
        return startSettings(
            Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
                data = "package:${context.packageName}".toUri()
            },
        )
    }

    @JvmStatic
    fun batteryOptimizationStatus(): String {
        val context = context ?: return "unavailable"
        val manager = context.getSystemService(PowerManager::class.java) ?: return "unavailable"
        return RatspeakMobilePolicy.batteryOptimizationState(
            manager.isIgnoringBatteryOptimizations(context.packageName),
        )
    }

    /** The system-managed allowlist, from an explicit user action only. */
    @JvmStatic
    fun requestBatteryOptimizationExemption(): Boolean =
        startSettings(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))

    /**
     * Copies a secret and has the network service clear it after a minute,
     * since this window's process may be gone by then.
     */
    @JvmStatic
    fun copySecret(text: String): Boolean {
        val context = context ?: return false
        if (!RatspeakClipboard.copy(context, text)) return false
        RatspeakHostClient.scheduleSecretClear(
            RatspeakClipboard.lastCopiedAt(),
            SystemClock.elapsedRealtime() + SECRET_CLEAR_MS,
        )
        return true
    }

    @JvmStatic
    fun clearSecret() {
        val context = context ?: return
        RatspeakClipboard.clear(context)
    }

    private fun startSettings(intent: Intent): Boolean {
        val context = context ?: return false
        return try {
            context.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
            true
        } catch (_: Throwable) {
            false
        }
    }
}
