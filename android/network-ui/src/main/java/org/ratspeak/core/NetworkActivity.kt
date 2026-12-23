package org.ratspeak.core

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothManager
import android.bluetooth.le.BluetoothLeScanner
import android.bluetooth.le.ScanCallback
import android.bluetooth.le.ScanResult
import android.bluetooth.le.ScanSettings
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PatternMatcher
import android.provider.OpenableColumns
import android.util.Base64
import android.view.HapticFeedbackConstants
import android.webkit.JavascriptInterface
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import androidx.core.graphics.Insets
import androidx.core.graphics.toColorInt
import androidx.core.net.toUri
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONArray
import org.json.JSONObject
import org.ratspeak.android.BleUuids
import org.ratspeak.android.Log
import org.ratspeak.android.RatspeakHostClient
import org.ratspeak.android.RatspeakService
import org.ratspeak.android.RatspeakUiBridge
import org.ratspeak.core.client.RatspeakCore
import java.io.ByteArrayOutputStream

/**
 * Ratspeak Core's window, in `:netui`: its own launcher and task. The
 * network itself runs in `:network`; this window starts it unless the user
 * stopped it, and reaches it over the host's socket like any app.
 */
class NetworkActivity : TauriActivity() {
    companion object {
        private const val BLE_PERMISSION_REQUEST_CODE = 1001
        private const val NOTIFICATION_PERMISSION_REQUEST_CODE = 1002
        private const val MAX_IDENTITY_IMPORT_BYTES = 1024 * 1024
    }

    private var webViewRef: WebView? = null
    private var appBackCallback: OnBackPressedCallback? = null
    private val handler = Handler(Looper.getMainLooper())
    // Read by the page through the bridge, off the main thread.
    @Volatile private var pendingTop = 0
    @Volatile private var pendingBottom = 0
    private var injectedTop = -1
    private var injectedBottom = -1
    private var pendingIdentityExport: PendingIdentityExport? = null
    private val blePermission = BlePermissionGate()

    // Ratspeak installed, updated or removed: the first run reads it again, so an open welcome follows it.
    private val ratspeakChanged = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            webViewRef?.evaluateJavascript(
                "document.dispatchEvent(new CustomEvent('rs-ratspeak-changed'));",
                null,
            )
        }
    }

    private data class PendingIdentityExport(val fileName: String, val bytes: ByteArray)

    private val identityBackupDocumentLauncher: ActivityResultLauncher<Intent> =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            handleIdentityBackupDocumentResult(result.resultCode, result.data)
        }

    private val identityImportDocumentLauncher: ActivityResultLauncher<Intent> =
        registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
            handleIdentityImportDocumentResult(result.resultCode, result.data)
        }

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        webViewRef = webView
        installAppBackNavigation()
        webView.addJavascriptInterface(NetworkBridge(), "RatspeakAndroid")
        injectInsets(force = true)
        // Re-inject to survive the page's own navigation (loading -> dashboard).
        var count = 0
        handler.postDelayed(object : Runnable {
            override fun run() {
                if (count < 5) {
                    injectInsets(force = true)
                    count++
                    handler.postDelayed(this, 2000)
                }
            }
        }, 2000)
        startThemePolling()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        RatspeakUiBridge.initialize(applicationContext)
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)

        val isDarkMode = (resources.configuration.uiMode and
            android.content.res.Configuration.UI_MODE_NIGHT_MASK) ==
            android.content.res.Configuration.UI_MODE_NIGHT_YES
        val bgColor = if (isDarkMode) "#252A34" else "#ECEFF4"
        window.decorView.setBackgroundColor(bgColor.toColorInt())
        setTransparentSystemBars()
        WindowCompat.getInsetsController(window, window.decorView).apply {
            isAppearanceLightStatusBars = !isDarkMode
            isAppearanceLightNavigationBars = !isDarkMode
        }
        ViewCompat.setOnApplyWindowInsetsListener(findViewById(android.R.id.content)) { view, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
            val imeVisible = insets.isVisible(WindowInsetsCompat.Type.ime()) && ime.bottom > 0
            // Padding alone resizes WebView; a passed-on IME inset makes M139+ shrink it twice.
            view.setPadding(bars.left, 0, bars.right, ime.bottom)
            val density = view.resources.displayMetrics.density
            pendingTop = Math.round(bars.top / density)
            // The keyboard covers the navigation bar, so its inset no longer applies.
            pendingBottom = if (imeVisible) 0 else Math.round(bars.bottom / density)
            injectInsets()
            WindowInsetsCompat.Builder(insets)
                .setInsets(WindowInsetsCompat.Type.ime(), Insets.NONE)
                .build()
        }
        val packages = IntentFilter().apply {
            addAction(Intent.ACTION_PACKAGE_ADDED)
            addAction(Intent.ACTION_PACKAGE_REPLACED)
            addAction(Intent.ACTION_PACKAGE_REMOVED)
            addDataScheme("package")
            addDataSchemeSpecificPart(RatspeakCore.MESSENGER_PACKAGE, PatternMatcher.PATTERN_LITERAL)
        }
        ContextCompat.registerReceiver(this, ratspeakChanged, packages, ContextCompat.RECEIVER_NOT_EXPORTED)
        // Before its agreement the window draws the first run without a host; Agree starts it.
        if (RatspeakService.agreed(this)) RatspeakHostClient.open(this) else RatspeakHostClient.attach(this)
    }

    override fun onStart() {
        super.onStart()
        RatspeakUiBridge.windowStarted()
    }

    override fun onStop() {
        RatspeakUiBridge.windowStopped()
        super.onStop()
    }

    @Suppress("OVERRIDE_DEPRECATION", "DEPRECATION")
    override fun startActivityForResult(intent: Intent, requestCode: Int, options: Bundle?) {
        super.startActivityForResult(intent, requestCode, options)
        RatspeakUiBridge.windowPicking(true)
    }

    override fun onResume() {
        super.onResume()
        RatspeakUiBridge.windowPicking(false)
        runBlePermission(blePermission.resumed(bleStatus()))
        webViewRef?.evaluateJavascript(
            "document.dispatchEvent(new CustomEvent('rs-window-resumed'));",
            null,
        )
    }

    override fun onPause() {
        blePermission.paused()
        super.onPause()
    }

    override fun onDestroy() {
        runCatching { unregisterReceiver(ratspeakChanged) }
        stopNativeBleScan()
        handler.removeCallbacksAndMessages(null)
        webViewRef?.removeJavascriptInterface("RatspeakAndroid")
        webViewRef = null
        super.onDestroy()
        RatspeakUiBridge.windowDestroyed(this)
    }


    private fun installAppBackNavigation() {
        if (appBackCallback != null) return
        val callback = object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                dispatchBackToWebView()
            }
        }
        appBackCallback = callback
        onBackPressedDispatcher.addCallback(this, callback)
    }

    private fun dispatchBackToWebView() {
        val webView = webViewRef
        if (webView == null) {
            continueSystemBack()
            return
        }

        webView.evaluateJavascript(
            """
            (function() {
              try {
                return !!(window.RS &&
                  typeof window.RS.handleAndroidBack === 'function' &&
                  window.RS.handleAndroidBack());
              } catch (e) {
                return false;
              }
            })();
            """.trimIndent()
        ) { rawResult ->
            if (rawResult == "true") return@evaluateJavascript
            continueSystemBack()
        }
    }

    private fun continueSystemBack() {
        val callback = appBackCallback
        callback?.isEnabled = false
        try {
            onBackPressedDispatcher.onBackPressed()
        } finally {
            callback?.isEnabled = true
        }
    }

    private fun setTransparentSystemBars() {
        // Both bars transparent; WebView CSS renders the safe areas.
        window.statusBarColor = android.graphics.Color.TRANSPARENT
        window.navigationBarColor = android.graphics.Color.TRANSPARENT
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isNavigationBarContrastEnforced = false
        }
    }

    private fun applySystemBarColorMode(mode: String) {
        if (mode != "light" && mode != "dark") return
        val isLight = mode == "light"
        handler.post {
            WindowCompat.getInsetsController(window, window.decorView).apply {
                isAppearanceLightStatusBars = isLight
                isAppearanceLightNavigationBars = isLight
            }
        }
    }


    // Root --sat/--sab writes restyle the page; setPadding re-dispatches identical insets.
    private fun injectInsets(force: Boolean = false) {
        val webView = webViewRef ?: return
        if (!force && pendingTop == injectedTop && pendingBottom == injectedBottom) return
        injectedTop = pendingTop
        injectedBottom = pendingBottom
        // A document still loading has no root yet; the page's ready edge injects again.
        webView.evaluateJavascript(
            "(function(r){if(!r)return;" +
            "r.style.setProperty('--sat','${pendingTop}px');" +
            "r.style.setProperty('--sab','${pendingBottom}px');})(document.documentElement);",
            null
        )
    }

    /**
     * Poll the WebView's data-theme attribute and update system bar icon colors.
     * Runs every 3s for 30s after page load as an initialization fallback.
     * Later user changes arrive immediately through setColorMode().
     */
    private fun startThemePolling() {
        var pollCount = 0
        val maxPolls = 10
        handler.postDelayed(object : Runnable {
            override fun run() {
                if (pollCount >= maxPolls) return
                pollCount++
                webViewRef?.evaluateJavascript(
                    "(function(){return document.documentElement.getAttribute('data-theme')||''})()"
                ) { value ->
                    // evaluateJavascript returns JSON-quoted string e.g. "\"dark\""
                    val theme = value?.trim()?.removeSurrounding("\"") ?: ""
                    applySystemBarColorMode(theme)
                }
                handler.postDelayed(this, 3000)
            }
        }, 3000)
    }

    // ---- BLE permission helpers ----


    private fun getBlePermissions(): Array<String> {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            arrayOf(
                Manifest.permission.BLUETOOTH_SCAN,
                Manifest.permission.BLUETOOTH_CONNECT,
                Manifest.permission.BLUETOOTH_ADVERTISE
            )
        } else {
            arrayOf(Manifest.permission.ACCESS_FINE_LOCATION)
        }
    }

    private fun hasBlePermissions(): Boolean {
        return getBlePermissions().all {
            ContextCompat.checkSelfPermission(this, it) == PackageManager.PERMISSION_GRANTED
        }
    }

    private fun permissionPrefs() = getSharedPreferences("ratspeak_mobile_permissions", Context.MODE_PRIVATE)

    private fun bleRationale(): Boolean =
        getBlePermissions().any { ActivityCompat.shouldShowRequestPermissionRationale(this, it) }

    private fun bleStatus(): BlePermissionGate.Status = BlePermissionGate.status(
        granted = hasBlePermissions(),
        blocked = permissionPrefs().getBoolean("ble_blocked", false),
        rationale = bleRationale(),
    )

    private fun runBlePermission(action: BlePermissionGate.Action) {
        when (action) {
            BlePermissionGate.Action.NONE -> {}
            BlePermissionGate.Action.GRANTED -> dispatchBlePermission(true, "granted")
            BlePermissionGate.Action.SETTINGS -> dispatchBlePermission(false, "blocked")
            BlePermissionGate.Action.ASK -> ActivityCompat.requestPermissions(
                this,
                getBlePermissions(),
                BLE_PERMISSION_REQUEST_CODE,
            )
        }
    }

    private fun dispatchBlePermission(granted: Boolean, outcome: String) {
        handler.post {
            webViewRef?.evaluateJavascript(
                "if(typeof window._onBlePermissionResult==='function')window._onBlePermissionResult($granted,'$outcome');",
                null
            )
        }
    }


    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == BLE_PERMISSION_REQUEST_CODE) {
            val answered = grantResults.isNotEmpty()
            val granted = answered && grantResults.all {
                it == PackageManager.PERMISSION_GRANTED
            }
            val prefs = permissionPrefs()
            val blocked = BlePermissionGate.blockedAfter(
                answered = answered,
                granted = granted,
                rationale = bleRationale(),
                before = prefs.getBoolean("ble_blocked", false),
            )
            prefs.edit { putBoolean("ble_blocked", blocked) }
            blePermission.answered()
            dispatchBlePermission(granted, if (granted) "granted" else if (blocked) "blocked" else "denied")
        } else if (requestCode == NOTIFICATION_PERMISSION_REQUEST_CODE) {
            val granted = grantResults.isNotEmpty() &&
                grantResults[0] == PackageManager.PERMISSION_GRANTED
            if (granted && RatspeakService.agreed(this)) {
                RatspeakService.start(this, RatspeakService.ACTION_START_UI)
            }
            handler.post {
                webViewRef?.evaluateJavascript(
                    "document.dispatchEvent(new CustomEvent('rs-notification-permission-changed'));",
                    null,
                )
            }
        }
    }

    // ---- Native BLE scanner (modern BluetoothManager API) ----


    private var bleScanner: BluetoothLeScanner? = null
    private var bleScanCallback: ScanCallback? = null

    /** Ends a scan still running; once its permission is revoked, Android has ended it. */
    @SuppressLint("MissingPermission") // Checked below on 12+; older releases need none at run time.
    private fun stopNativeBleScan() {
        val callback = bleScanCallback ?: return
        val scanner = bleScanner
        bleScanCallback = null
        bleScanner = null
        if (scanner == null) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.BLUETOOTH_SCAN) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        try { scanner.stopScan(callback) } catch (_: Exception) {}
    }

    // Nordic UART Service UUID — shared with RatspeakBleGatt + Rust side (see BleUuids.kt).
    private val NUS_SERVICE_UUID = BleUuids.NUS_SERVICE_PARCEL

    @SuppressLint("MissingPermission")
    private fun startNativeBleScan(timeoutMs: Long = 5000) {
        val bluetoothManager = getSystemService(BluetoothManager::class.java)
        if (bluetoothManager == null) {
            sendBleScanResult(error = "Bluetooth service not available on this device")
            return
        }

        val adapter = bluetoothManager.adapter
        if (adapter == null) {
            sendBleScanResult(error = "No Bluetooth adapter found")
            return
        }

        if (!adapter.isEnabled) {
            sendBleScanResult(error = "Bluetooth is turned off. Enable it in system settings.")
            return
        }

        val scanner = adapter.bluetoothLeScanner
        if (scanner == null) {
            sendBleScanResult(error = "Bluetooth scanner unavailable. Try toggling Bluetooth off and on.")
            return
        }

        bleScanner = scanner
        val foundDevices = mutableMapOf<String, ScanResult>() // keyed by address to deduplicate

        val callback = object : ScanCallback() {
            override fun onScanResult(callbackType: Int, result: ScanResult) {
                val address = result.device.address ?: return
                // Keep the result with the strongest RSSI
                val existing = foundDevices[address]
                if (existing == null || (result.rssi > existing.rssi)) {
                    foundDevices[address] = result
                }
            }

            override fun onScanFailed(errorCode: Int) {
                val msg = when (errorCode) {
                    SCAN_FAILED_ALREADY_STARTED -> "Scan already in progress"
                    SCAN_FAILED_APPLICATION_REGISTRATION_FAILED -> "BLE app registration failed"
                    SCAN_FAILED_FEATURE_UNSUPPORTED -> "BLE scan not supported on this device"
                    SCAN_FAILED_INTERNAL_ERROR -> "Internal BLE error"
                    else -> "Scan failed (error $errorCode)"
                }
                sendBleScanResult(error = msg)
            }
        }

        bleScanCallback = callback

        val settings = ScanSettings.Builder()
            .setScanMode(ScanSettings.SCAN_MODE_LOW_LATENCY)
            .setCallbackType(ScanSettings.CALLBACK_TYPE_ALL_MATCHES)
            .build()

        scanner.startScan(null, settings, callback)

        // Stop after timeout and report results
        handler.postDelayed({
            try { scanner.stopScan(callback) } catch (_: Exception) {}
            bleScanCallback = null
            bleScanner = null

            val devices = JSONArray()
            for ((address, result) in foundDevices) {
                val name = result.device.name ?: result.scanRecord?.deviceName ?: ""
                if (name.isEmpty()) continue // Skip unnamed devices

                val serviceUuids = result.scanRecord?.serviceUuids ?: emptyList()
                // NUS is sufficient protocol evidence, including custom-named
                // RNode firmware. Retain the name only as an advertisement
                // fallback when the service list is absent.
                val hasNus = serviceUuids.contains(NUS_SERVICE_UUID)
                val nameMatch = name.startsWith("RNode")
                val isRnode = hasNus || (serviceUuids.isEmpty() && nameMatch)
                if (!isRnode) continue

                val device = JSONObject().apply {
                    put("name", name)
                    put("address", address)
                    put("rssi", result.rssi)
                    put("device_type", "rnode")
                    put("bonded", result.device.bondState == BluetoothDevice.BOND_BONDED)
                }
                devices.put(device)
            }

            sendBleScanResult(devices = devices)
        }, timeoutMs)
    }

    private fun sendBleScanResult(devices: JSONArray? = null, error: String? = null) {
        val json = JSONObject().apply {
            put("devices", devices ?: JSONArray())
            if (error != null) put("error", error)
        }
        handler.post {
            webViewRef?.evaluateJavascript(
                "if(typeof window._onNativeBleScanResult==='function')window._onNativeBleScanResult(${json});",
                null
            )
        }
    }


    private fun sanitizeIdentityBackupFileName(name: String): String {
        val cleaned = sanitizeIdentityDocumentFileName(name)
        return if (cleaned.endsWith(".rsi", ignoreCase = true)) cleaned else "$cleaned.rsi"
    }

    private fun sanitizeIdentityDocumentFileName(name: String): String {
        return name
            .replace(Regex("[\\\\/:*?\"<>|\\u0000-\\u001F]"), "_")
            .trim()
            .ifEmpty { "identity" }
    }

    private fun launchIdentityDocumentSave(fileName: String, bytes: ByteArray, mimeType: String?) {
        handler.post {
            try {
                pendingIdentityExport = PendingIdentityExport(fileName, bytes)
                val intent = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                    addCategory(Intent.CATEGORY_OPENABLE)
                    type = mimeType?.takeIf { it.isNotBlank() } ?: "application/octet-stream"
                    putExtra(Intent.EXTRA_TITLE, fileName)
                }
                identityBackupDocumentLauncher.launch(intent)
            } catch (_: ActivityNotFoundException) {
                pendingIdentityExport = null
                dispatchIdentityExportResult(false, null, "No file picker available on this device")
            } catch (e: Throwable) {
                pendingIdentityExport = null
                dispatchIdentityExportResult(
                    false,
                    null,
                    e.message ?: "Unable to open save picker"
                )
            }
        }
    }

    private fun handleIdentityBackupDocumentResult(resultCode: Int, data: Intent?) {
        val pending = pendingIdentityExport
        pendingIdentityExport = null

        if (resultCode != Activity.RESULT_OK) {
            dispatchIdentityExportResult(false, null, "Export cancelled")
            return
        }

        val uri = data?.data
        if (pending == null || uri == null) {
            dispatchIdentityExportResult(false, null, "No save destination selected")
            return
        }

        Thread({
            try {
                val stream = contentResolver.openOutputStream(uri)
                    ?: throw IllegalStateException("Could not open selected destination")
                stream.use { it.write(pending.bytes) }
                dispatchIdentityExportResult(true, uri.toString(), null)
            } catch (e: Throwable) {
                dispatchIdentityExportResult(
                    false,
                    null,
                    e.message ?: "Failed to write identity backup"
                )
            }
        }, "identity-backup-export").start()
    }

    private fun dispatchIdentityExportResult(success: Boolean, uri: String?, error: String?) {
        val json = JSONObject().apply {
            put("success", success)
            if (uri != null) put("uri", uri)
            if (error != null) put("error", error)
        }
        handler.post {
            webViewRef?.evaluateJavascript(
                "if(typeof window._onAndroidIdentityExportResult==='function')window._onAndroidIdentityExportResult($json);",
                null
            )
        }
    }


    private fun handleIdentityImportDocumentResult(resultCode: Int, data: Intent?) {
        if (resultCode != Activity.RESULT_OK) {
            dispatchIdentityImportResult(false, null, null, null, null, "Import cancelled")
            return
        }

        val uri = data?.data
        if (uri == null) {
            dispatchIdentityImportResult(false, null, null, null, null, "No identity backup selected")
            return
        }

        Thread({
            try {
                val bytes = readIdentityImportBytes(uri)
                val fileName = displayNameForUri(uri) ?: "identity backup"
                val b64 = Base64.encodeToString(bytes, Base64.NO_WRAP)
                dispatchIdentityImportResult(
                    true,
                    fileName,
                    bytes.size,
                    b64,
                    uri.toString(),
                    null
                )
            } catch (e: Throwable) {
                dispatchIdentityImportResult(
                    false,
                    null,
                    null,
                    null,
                    null,
                    e.message ?: "Failed to read identity backup"
                )
            }
        }, "identity-backup-import").start()
    }

    private fun readIdentityImportBytes(uri: Uri): ByteArray {
        val stream = contentResolver.openInputStream(uri)
            ?: throw IllegalStateException("Could not open selected identity backup")
        stream.use { input ->
            val out = ByteArrayOutputStream()
            val buf = ByteArray(8192)
            var total = 0
            while (true) {
                val read = input.read(buf)
                if (read < 0) break
                total += read
                if (total > MAX_IDENTITY_IMPORT_BYTES) {
                    throw IllegalStateException("Identity backup is too large")
                }
                out.write(buf, 0, read)
            }
            return out.toByteArray()
        }
    }

    private fun displayNameForUri(uri: Uri): String? {
        return try {
            contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { cursor ->
                    if (!cursor.moveToFirst()) return@use null
                    val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (idx >= 0) cursor.getString(idx) else null
                }
        } catch (_: Throwable) {
            null
        } ?: uri.lastPathSegment?.substringAfterLast('/')
    }

    private fun dispatchIdentityImportResult(
        success: Boolean,
        fileName: String?,
        fileSize: Int?,
        backupBase64: String?,
        uri: String?,
        error: String?
    ) {
        val json = JSONObject().apply {
            put("success", success)
            if (fileName != null) put("file_name", fileName)
            if (fileSize != null) put("file_size", fileSize)
            if (backupBase64 != null) put("backup_base64", backupBase64)
            if (uri != null) put("uri", uri)
            if (error != null) put("error", error)
        }
        handler.post {
            webViewRef?.evaluateJavascript(
                "if(typeof window._onAndroidIdentityImportResult==='function')window._onAndroidIdentityImportResult($json);",
                null
            )
        }
    }

    /** The network page's `window.RatspeakAndroid`: permissions, settings, the BLE picker, identity files. */
    inner class NetworkBridge {
        /** The system bars' insets in CSS px, "top,bottom": a reload drops the injected ones, so the page asks. */
        @JavascriptInterface
        fun insets(): String = "$pendingTop,$pendingBottom"

        @JavascriptInterface
        fun setColorMode(mode: String) {
            applySystemBarColorMode(mode)
        }

        /** Ratspeak's welcome handed this window a step; closing it returns to Ratspeak. */
        @JavascriptInterface
        fun returnToRatspeak() {
            runOnUiThread { finish() }
        }

        @JavascriptInterface
        fun exportIdentityBackup(fileName: String, backupBase64: String) {
            val safeName = sanitizeIdentityBackupFileName(fileName)
            val bytes = try {
                Base64.decode(backupBase64, Base64.DEFAULT)
            } catch (_: Throwable) {
                dispatchIdentityExportResult(false, null, "Invalid identity backup data")
                return
            }

            // The payload is a JSON envelope, but the public file type is
            // Ratspeak's .rsi backup. Android document providers commonly
            // append ".json" to application/json save targets, producing
            // confusing .rsi.json names.
            launchIdentityDocumentSave(safeName, bytes, "application/octet-stream")
        }

        @JavascriptInterface
        fun saveIdentityDocument(fileName: String, dataBase64: String, mimeType: String) {
            val safeName = sanitizeIdentityDocumentFileName(fileName)
            val bytes = try {
                Base64.decode(dataBase64, Base64.DEFAULT)
            } catch (_: Throwable) {
                dispatchIdentityExportResult(false, null, "Invalid identity export data")
                return
            }

            launchIdentityDocumentSave(safeName, bytes, mimeType)
        }

        /** The page's taps and gestures felt (Settings › Vibration); no permission needed. */
        @JavascriptInterface
        fun haptic(kind: String) {
            val constant = when (kind) {
                "light" -> HapticFeedbackConstants.KEYBOARD_TAP
                "medium" -> HapticFeedbackConstants.VIRTUAL_KEY
                "heavy" -> HapticFeedbackConstants.LONG_PRESS
                "success" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    HapticFeedbackConstants.CONFIRM
                } else {
                    HapticFeedbackConstants.VIRTUAL_KEY
                }
                "warning", "error" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    HapticFeedbackConstants.REJECT
                } else {
                    HapticFeedbackConstants.LONG_PRESS
                }
                else -> HapticFeedbackConstants.CLOCK_TICK
            }
            runOnUiThread { webViewRef?.performHapticFeedback(constant) }
        }

        /** A key or phrase: hidden from clipboard previews, and cleared by the network service after a minute. */
        @JavascriptInterface
        fun copySecret(text: String): Boolean = RatspeakUiBridge.copySecret(text)

        /** Android's share sheet for text, since this WebView has no Web Share. */
        @JavascriptInterface
        fun shareText(title: String, text: String): Boolean {
            val send = Intent(Intent.ACTION_SEND).apply {
                type = "text/plain"
                putExtra(Intent.EXTRA_SUBJECT, title)
                putExtra(Intent.EXTRA_TEXT, text)
            }
            return try {
                runOnUiThread { startActivity(Intent.createChooser(send, title)) }
                true
            } catch (_: Throwable) {
                false
            }
        }

        @JavascriptInterface
        fun openExternalUrl(url: String): Boolean {
            val parsed = try { url.trim().toUri() } catch (_: Throwable) { return false }
            val scheme = parsed.scheme?.lowercase() ?: return false
            if (scheme != "http" && scheme != "https") return false
            val intent = Intent(Intent.ACTION_VIEW, parsed).apply {
                addCategory(Intent.CATEGORY_BROWSABLE)
            }
            return try {
                startActivity(intent)
                true
            } catch (_: Throwable) {
                false
            }
        }

        @JavascriptInterface
        fun openSupportEmail(subject: String, body: String): Boolean {
            val cleanSubject = subject.trim()
            if (cleanSubject.isEmpty() || cleanSubject.length > 180 || body.length > 8_000) {
                return false
            }
            if (cleanSubject.any { it == '\r' || it == '\n' || it == '\u0000' } || body.contains('\u0000')) {
                return false
            }
            val uri = "mailto:mail@ratspeak.org".toUri().buildUpon()
                .appendQueryParameter("subject", cleanSubject)
                .appendQueryParameter("body", body)
                .build()
            val intent = Intent(Intent.ACTION_SENDTO, uri)
            return try {
                startActivity(intent)
                true
            } catch (_: ActivityNotFoundException) {
                false
            } catch (_: Throwable) {
                false
            }
        }

        @JavascriptInterface
        fun importIdentityBackup() {
            handler.post {
                try {
                    val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                        addCategory(Intent.CATEGORY_OPENABLE)
                        // Do not filter by MIME here. Android document providers
                        // report .rsi files as application/json, octet-stream, or
                        // vendor-specific types depending on where they were saved.
                        // The Rust preview/import path validates the bytes.
                        type = "*/*"
                    }
                    identityImportDocumentLauncher.launch(intent)
                } catch (_: ActivityNotFoundException) {
                    dispatchIdentityImportResult(
                        false,
                        null,
                        null,
                        null,
                        null,
                        "No file picker available on this device"
                    )
                } catch (e: Throwable) {
                    dispatchIdentityImportResult(
                        false,
                        null,
                        null,
                        null,
                        null,
                        e.message ?: "Unable to open identity backup picker"
                    )
                }
            }
        }

        @JavascriptInterface
        fun requestBlePermissions() {
            askBlePermission("user")
        }

        /**
         * `user` (someone asked) or `arrival` (this window came to the front
         * with Bluetooth Peer waiting). Answers through
         * `window._onBlePermissionResult(granted, outcome)`: `granted`,
         * `denied` or `blocked` (only Settings can grant it); an arrival the
         * gate declines answers nothing.
         */
        @JavascriptInterface
        fun askBlePermission(kind: String) {
            val asked = if (kind == "arrival") BlePermissionGate.Kind.ARRIVAL else BlePermissionGate.Kind.USER
            handler.post { runBlePermission(blePermission.request(asked, bleStatus())) }
        }

        /** `granted`, `prompt` or `blocked`. */
        @JavascriptInterface
        fun blePermissionStatus(): String = bleStatus().name.lowercase()

        @JavascriptInterface
        fun hasBlePermissions(): Boolean {
            return this@NetworkActivity.hasBlePermissions()
        }

                @JavascriptInterface
        fun notificationAuthorizationStatus(): String {
            val status = RatspeakUiBridge.notificationAuthorizationStatus()
            if (status != "denied" || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) {
                return status
            }
            val asked = getSharedPreferences("ratspeak_mobile_permissions", Context.MODE_PRIVATE)
                .getBoolean("notifications_requested", false)
            return if (asked) "denied" else "prompt"
        }

        @JavascriptInterface
        fun openNotificationSettings(): Boolean {
            return RatspeakUiBridge.openNotificationSettings()
        }

        @JavascriptInterface
        fun openBluetoothSettings(): Boolean {
            return RatspeakUiBridge.openBluetoothSettings()
        }

        @JavascriptInterface
        fun openAppPermissionSettings(): Boolean {
            return RatspeakUiBridge.openAppPermissionSettings()
        }

        @JavascriptInterface
        fun requestNotificationPermission() {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU ||
                ContextCompat.checkSelfPermission(
                    this@NetworkActivity,
                    Manifest.permission.POST_NOTIFICATIONS,
                ) == PackageManager.PERMISSION_GRANTED
            ) return
            handler.post {
                getSharedPreferences("ratspeak_mobile_permissions", Context.MODE_PRIVATE)
                    .edit { putBoolean("notifications_requested", true) }
                ActivityCompat.requestPermissions(
                    this@NetworkActivity,
                    arrayOf(Manifest.permission.POST_NOTIFICATIONS),
                    NOTIFICATION_PERMISSION_REQUEST_CODE,
                )
            }
        }

        @JavascriptInterface
        fun batteryOptimizationStatus(): String {
            return RatspeakUiBridge.batteryOptimizationStatus()
        }

        @JavascriptInterface
        fun requestBatteryOptimizationExemption(): Boolean {
            return RatspeakUiBridge.requestBatteryOptimizationExemption()
        }

        /**
         * Start a native BLE scan. Results are delivered via window._onNativeBleScanResult(data).
         * This uses BluetoothManager (modern API), not the deprecated getDefaultAdapter().
         */
        @JavascriptInterface
        fun scanBleDevices(timeoutMs: Long) {
            if (!this@NetworkActivity.hasBlePermissions()) {
                sendBleScanResult(error = "Bluetooth permissions not granted")
                return
            }
            handler.post {
                startNativeBleScan(timeoutMs)
            }
        }
    }
}
