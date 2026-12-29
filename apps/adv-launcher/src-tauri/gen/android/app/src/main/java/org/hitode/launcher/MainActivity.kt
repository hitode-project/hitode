package org.hitode.launcher

import android.app.GameManager
import android.app.GameState
import android.content.ActivityNotFoundException
import android.content.BroadcastReceiver
import android.content.ComponentCallbacks2
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ActivityInfo
import android.graphics.Color
import android.hardware.BatteryState
import android.hardware.display.DisplayManager
import android.hardware.input.InputManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.net.Uri
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.net.Inet4Address
import java.util.ArrayDeque
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.atomic.AtomicBoolean
import android.os.Bundle
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.VibrationEffect
import android.os.storage.StorageManager
import android.provider.DocumentsContract
import android.provider.Settings
import java.io.File
import kotlin.math.roundToInt
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.View
import android.view.WindowManager
import android.webkit.WebView
import androidx.activity.BackEventCompat
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.OnBackPressedCallback
import androidx.annotation.Keep
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat

/** The air actions res/xml/spen_remote_actions.xml declares, on KEYCODE_BUTTON_1 onwards. */
private const val SPEN_AIR_ACTIONS = 8
private val DPAD_KEYS = KeyEvent.KEYCODE_DPAD_UP..KeyEvent.KEYCODE_DPAD_RIGHT

@Keep
class MainActivity : TauriActivity() {
    private var container: GameContainer? = null
    private val launcherBack = object : OnBackPressedCallback(false) {
        private var swipeEdge = -1

        override fun handleOnBackStarted(backEvent: BackEventCompat) {
            swipeEdge = backEvent.swipeEdge
        }

        override fun handleOnBackCancelled() {
            swipeEdge = -1
        }

        override fun handleOnBackPressed() {
            val edge = swipeEdge
            swipeEdge = -1
            nativeBack(edge)
        }
    }
    private var gameMode = false
    private var resumed = false
    private var previousOrientation = ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    private var previousKeepScreenOn = false
    private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
    private val displayManager by lazy { getSystemService(DisplayManager::class.java) }
    private val inputManager by lazy { getSystemService(InputManager::class.java) }
    private val nsdManager by lazy { getSystemService(NsdManager::class.java) }
    private val wifiManager by lazy { applicationContext.getSystemService(WifiManager::class.java) }
    private val nsdExecutor by lazy { Executors.newSingleThreadExecutor() }
    private val safeNsdExecutor by lazy {
        Executor { task ->
            try {
                nsdExecutor.execute {
                    try {
                        task.run()
                    } catch (_: Throwable) {
                    }
                }
            } catch (_: Throwable) {
            }
        }
    }
    private val nsdLock = Any()
    private val activeLanScans = LinkedHashMap<Long, Runnable>()
    private val legacyResolveLock = Any()
    private val legacyResolveQueue = ArrayDeque<Pair<Long, NsdServiceInfo>>()
    private var legacyResolving = false
    private var legacyResolveToken = 0L
    private var legacyResolveStartedAt = 0L
    private var legacyActiveScanId = 0L
    private var legacyResolveSink: ((NsdServiceInfo) -> Unit)? = null
    private data class LanNsdSpec(
        val port: Int,
        val deviceId: String,
        val fingerprint: String,
        val deviceName: String,
        val platform: String,
    )
    private var desiredLanNsd: LanNsdSpec? = null
    private var registeredLanNsdSpec: LanNsdSpec? = null
    private var lanNsdRegListener: NsdManager.RegistrationListener? = null
    private var lanNsdMulticastLock: WifiManager.MulticastLock? = null
    private val trackedGamepads = LinkedHashMap<Int, TrackedGamepad>()
    private var gamepadTicking = false
    private val gamepadTickRunnable = object : Runnable {
        override fun run() {
            if (!gamepadTicking) return
            if (nativeGamepadTick()) {
                mainHandler.postDelayed(this, 16L)
            } else {
                gamepadTicking = false
            }
        }
    }
    private val gamepadListener = object : InputManager.InputDeviceListener {
        override fun onInputDeviceAdded(deviceId: Int) = syncGamepadDevice(deviceId)
        override fun onInputDeviceChanged(deviceId: Int) = syncGamepadDevice(deviceId)
        override fun onInputDeviceRemoved(deviceId: Int) = removeGamepadDevice(deviceId)
    }
    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) = applyPreferredRefreshRate()
        override fun onDisplayChanged(displayId: Int) = applyPreferredRefreshRate()
        override fun onDisplayRemoved(displayId: Int) = applyPreferredRefreshRate()
    }

    private data class TrackedGamepad(
        val stableId: String,
        val name: String,
        /** A whole keyboard as well: its arrow keys stay keys. */
        val keyboard: Boolean,
        var hatUp: Boolean = false,
        var hatDown: Boolean = false,
        var hatLeft: Boolean = false,
        var hatRight: Boolean = false,
        var trigL: Boolean = false,
        var trigR: Boolean = false,
    )
    private var noisyRegistered = false
    private val noisyReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            if (intent?.action == AudioManager.ACTION_AUDIO_BECOMING_NOISY && gameMode && resumed) {
                nativeAudioBecomingNoisy()
            }
        }
    }
    private val audioManager by lazy { getSystemService(AudioManager::class.java) }
    private val audioRequest by lazy {
        AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build()
            )
            .setWillPauseWhenDucked(false)
            .setOnAudioFocusChangeListener(
                { change ->
                    when (change) {
                        AudioManager.AUDIOFOCUS_GAIN,
                        AudioManager.AUDIOFOCUS_GAIN_TRANSIENT,
                        AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK,
                        AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_EXCLUSIVE -> {
                            nativeAudioDuck(false)
                            nativeAudioFocus(true)
                        }
                        AudioManager.AUDIOFOCUS_LOSS,
                        AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> {
                            nativeAudioDuck(false)
                            nativeAudioFocus(false)
                        }
                        AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK -> {
                            // Keep running while attenuating output (AAudio LowLatency can bypass platform ducking).
                            nativeAudioDuck(true)
                        }
                    }
                },
                Handler(Looper.getMainLooper())
            )
            .build()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null && intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY == 0) {
            acceptPairingLink(intent)
        }
        applyGameBars()
        applyPreferredRefreshRate()
        displayManager?.registerDisplayListener(displayListener, mainHandler)
        inputManager?.registerInputDeviceListener(gamepadListener, mainHandler)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        acceptPairingLink(intent)
    }

    private fun acceptPairingLink(intent: Intent) {
        if (intent.action != Intent.ACTION_VIEW) return
        val uri = intent.dataString ?: return
        if (org.hitode.storage.isPairingUri(uri)) nativePairingLink(uri)
    }

    private external fun nativePairingLink(uri: String)

    override fun onWebViewCreate(webView: WebView) {
        super.onWebViewCreate(webView)
        webView.setBackgroundColor(Color.TRANSPARENT)
        container = GameContainer(this, webView)
        scanGamepads()
    }

    fun setLauncherBack(enabled: Boolean) {
        if (launcherBack.isEnabled == enabled) return
        launcherBack.isEnabled = enabled
        if (enabled) onBackPressedDispatcher.addCallback(this, launcherBack)
        else launcherBack.remove()
    }

    fun setSubtitleMenu(items: String) {
        container?.subtitleMenu?.update(items)
    }

    fun openIssueInBrowser(url: String): Boolean {
        // Resolve against generic HTTPS handlers, but deliver the original URL.
        val intent = Intent(Intent.ACTION_VIEW, Uri.parse(url)).apply {
            addCategory(Intent.CATEGORY_BROWSABLE)
            selector = Intent(Intent.ACTION_VIEW, Uri.parse("https:"))
                .addCategory(Intent.CATEGORY_BROWSABLE)
        }
        return try {
            startActivity(intent)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    // Wry calls setContentView(webView) after onWebViewCreate. Install the
    // wrapper here so it never reparents a webview already in GameContainer.
    override fun setContentView(view: View?) {
        val host = container
        super.setContentView(if (host != null && view === host.webView) host else view)
    }

    fun setGameMode(active: Boolean) {
        if (gameMode == active) return
        gameMode = active
        DriveProvider.gameRunning = active
        if (active) {
            previousOrientation = requestedOrientation
            previousKeepScreenOn = window.attributes.flags and
                WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON != 0
            requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            registerNoisyReceiver()
            if (resumed) requestAudioFocus()
        } else {
            container?.setCursor(false, 0f, 0f, false)
            unregisterNoisyReceiver()
            abandonAudioFocus()
            requestedOrientation = previousOrientation
            if (!previousKeepScreenOn) {
                window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            }
        }
        applyGameBars()
        updateGameState()
    }

    private fun updateGameState() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        runCatching {
            val mode = if (gameMode && resumed) {
                GameState.MODE_GAMEPLAY_UNINTERRUPTIBLE
            } else {
                GameState.MODE_NONE
            }
            getSystemService(GameManager::class.java)?.setGameState(GameState(false, mode))
        }
    }

    private fun registerNoisyReceiver() {
        if (noisyRegistered) return
        ContextCompat.registerReceiver(
            this,
            noisyReceiver,
            IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY),
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        noisyRegistered = true
    }

    private fun unregisterNoisyReceiver() {
        if (!noisyRegistered) return
        noisyRegistered = false
        try {
            unregisterReceiver(noisyReceiver)
        } catch (_: IllegalArgumentException) {
        }
    }

    fun reapplyGameBars() {
        applyGameBars()
    }

    private fun applyGameBars() {
        val bars = WindowCompat.getInsetsController(window, window.decorView)
        bars.systemBarsBehavior =
            WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        if (gameMode) bars.hide(WindowInsetsCompat.Type.systemBars())
        else {
            bars.show(WindowInsetsCompat.Type.navigationBars())
            bars.hide(WindowInsetsCompat.Type.statusBars())
        }
    }

    /** Opt into the active display's highest refresh rate (built-in or external). */
    private fun applyPreferredRefreshRate() {
        runCatching {
            val currentDisplay = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                display
            } else {
                @Suppress("DEPRECATION")
                windowManager.defaultDisplay
            } ?: return
            val currentMode = currentDisplay.mode ?: return
            val bestMode = currentDisplay.supportedModes
                .filter {
                    it.physicalWidth == currentMode.physicalWidth &&
                        it.physicalHeight == currentMode.physicalHeight
                }
                .maxByOrNull { it.refreshRate }
                ?: return
            val params = window.attributes
            @Suppress("DEPRECATION")
            val sameRate = params.preferredRefreshRate == bestMode.refreshRate
            if (params.preferredDisplayModeId != bestMode.modeId || !sameRate) {
                params.preferredDisplayModeId = bestMode.modeId
                @Suppress("DEPRECATION")
                params.preferredRefreshRate = bestMode.refreshRate
                window.attributes = params
            }
        }
    }

    private fun requestAudioFocus() {
        val granted = audioManager.requestAudioFocus(audioRequest) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
        if (granted) nativeAudioDuck(false)
        nativeAudioFocus(granted)
    }

    private fun abandonAudioFocus() {
        audioManager.abandonAudioFocusRequest(audioRequest)
        nativeAudioDuck(false)
        nativeAudioFocus(false)
    }

    private fun readSystemDeviceName(): String {
        val candidates = listOfNotNull(
            runCatching { Settings.Global.getString(contentResolver, Settings.Global.DEVICE_NAME) }.getOrNull(),
            runCatching { Settings.Secure.getString(contentResolver, "bluetooth_name") }.getOrNull(),
            Build.MODEL,
        )
        return candidates.firstOrNull { it.isNotBlank() }?.trim().orEmpty()
    }

    override fun onResume() {
        super.onResume()
        resumed = true
        applyPreferredRefreshRate()
        if (gameMode) requestAudioFocus()
        updateGameState()
        runCatching { nativeSystemDeviceName(readSystemDeviceName()) }
        nativeResume()
        scanGamepads()
        syncLanNsdRegistration()
    }

    override fun onPause() {
        resumed = false
        updateGameState()
        stopLanNsdRegistration()
        stopGamepadTick()
        nativePause()
        if (gameMode) abandonAudioFocus()
        super.onPause()
    }

    /** Backgrounded UI or critical memory pressure: release free display buffers. */
    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        @Suppress("DEPRECATION")
        val trim = level >= ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN ||
            level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL
        if (trim) {
            nativeTrimMemory()
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            applyGameBars()
            applyPreferredRefreshRate()
        }
        // AND-APP-14: a system panel the pen's side button summoned takes that press.
        if (!hasFocus) nativeFocusLost()
    }

    override fun onDestroy() {
        desiredLanNsd = null
        stopLanNsdRegistration()
        val pendingScans = synchronized(nsdLock) {
            val copy = ArrayList(activeLanScans.values)
            activeLanScans.clear()
            copy
        }
        for (finish in pendingScans) {
            try {
                mainHandler.removeCallbacks(finish)
                finish.run()
            } catch (_: Throwable) {
            }
        }
        synchronized(legacyResolveLock) {
            legacyActiveScanId += 1
            legacyResolveSink = null
            legacyResolveQueue.clear()
        }
        try {
            nsdExecutor.shutdownNow()
        } catch (_: Throwable) {
        }
        nativeDestroy()
        stopGamepadTick()
        displayManager?.unregisterDisplayListener(displayListener)
        inputManager?.unregisterInputDeviceListener(gamepadListener)
        unregisterNoisyReceiver()
        if (gameMode) abandonAudioFocus()
        super.onDestroy()
    }

    private fun isRealGamepad(device: InputDevice): Boolean {
        if (device.isVirtual) return false
        val src = device.sources
        val hasGamepad = (src and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD
        // A keyboard or its receiver may call itself a gamepad: it needs the buttons.
        if (hasGamepad && !hasLetters(device)) return true
        val hasJoystick = (src and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK
        if (!hasGamepad && !hasJoystick) return false
        return device.hasKeys(
            KeyEvent.KEYCODE_BUTTON_A,
            KeyEvent.KEYCODE_BUTTON_B,
            KeyEvent.KEYCODE_BUTTON_X,
            KeyEvent.KEYCODE_BUTTON_Y,
        ).any { it }
    }

    /** The device is a whole keyboard, whose arrow keys are not a D-pad. */
    private fun hasLetters(device: InputDevice): Boolean =
        device.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC

    private fun detectGamepadStyle(device: InputDevice): Int {
        val name = device.name.orEmpty().lowercase()
        return when {
            device.vendorId == 0x054c || name.contains("dualsense") || name.contains("dualshock") || name.contains("playstation") -> 1
            device.vendorId == 0x057e || name.contains("nintendo") || name.contains("switch") || name.contains("joy-con") || name.contains("pro controller") -> 2
            else -> 0
        }
    }

    private fun scanGamepads() {
        val ids = inputManager?.inputDeviceIds ?: return
        for (id in ids) syncGamepadDevice(id)
    }

    private fun syncGamepadDevice(deviceId: Int) {
        val device = InputDevice.getDevice(deviceId)
        if (device == null || !isRealGamepad(device)) {
            removeGamepadDevice(deviceId)
            return
        }
        if (trackedGamepads.containsKey(deviceId)) return
        val name = device.name?.takeIf { it.isNotBlank() } ?: "Game Controller"
        val baseId = "android:%04x:%04x:%s".format(device.vendorId, device.productId, name.lowercase().replace(Regex("[^a-z0-9]+"), "-").trim('-'))
        val existingIds = trackedGamepads.values.map { it.stableId }.toSet()
        var stableId = baseId
        var idx = 2
        while (existingIds.contains(stableId)) {
            stableId = "$baseId#$idx"
            idx++
        }
        trackedGamepads[deviceId] = TrackedGamepad(stableId, name, hasLetters(device))
        nativeGamepadConnected(stableId, name, detectGamepadStyle(device))
    }

    private fun removeGamepadDevice(deviceId: Int) {
        val removed = trackedGamepads.remove(deviceId) ?: return
        nativeGamepadDisconnected(removed.stableId)
        if (trackedGamepads.isEmpty()) stopGamepadTick()
    }

    /**
     * Plays a short rumble on a tracked controller: firm when [strong], light
     * otherwise. Called by the launcher when a latching button turns on or off.
     */
    fun gamepadRumble(stableId: String, strong: Boolean) {
        val deviceId = trackedGamepads.entries.firstOrNull { it.value.stableId == stableId }?.key ?: return
        val device = InputDevice.getDevice(deviceId) ?: return
        val vibrator = if (Build.VERSION.SDK_INT >= 31) {
            device.vibratorManager.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            device.vibrator
        }
        if (!vibrator.hasVibrator()) return
        val amplitude = if (!vibrator.hasAmplitudeControl()) {
            VibrationEffect.DEFAULT_AMPLITUDE
        } else if (strong) {
            220
        } else {
            100
        }
        vibrator.vibrate(VibrationEffect.createOneShot(if (strong) 40L else 20L, amplitude))
    }

    /**
     * The lowest charge in percent among tracked controllers that are
     * discharging, or -1 when none reports one. Battery state needs API 31.
     */
    fun gamepadLowestBattery(): Int {
        if (Build.VERSION.SDK_INT < 31) return -1
        return trackedGamepads.keys.mapNotNull { deviceId ->
            val battery = InputDevice.getDevice(deviceId)?.batteryState ?: return@mapNotNull null
            val capacity = battery.capacity
            if (!battery.isPresent || capacity.isNaN() ||
                battery.status != BatteryState.STATUS_DISCHARGING
            ) {
                return@mapNotNull null
            }
            (capacity.coerceIn(0f, 1f) * 100f).roundToInt()
        }.minOrNull() ?: -1
    }

    private fun updateGamepadTick(needed: Boolean) {
        if (needed && !gamepadTicking) {
            gamepadTicking = true
            mainHandler.postDelayed(gamepadTickRunnable, 16L)
        } else if (!needed && gamepadTicking) {
            stopGamepadTick()
        }
    }

    private fun stopGamepadTick() {
        gamepadTicking = false
        mainHandler.removeCallbacks(gamepadTickRunnable)
    }

    private fun mapGamepadKeyCode(keyCode: Int): Int = when (keyCode) {
        KeyEvent.KEYCODE_BUTTON_A -> 0
        KeyEvent.KEYCODE_BUTTON_B -> 1
        KeyEvent.KEYCODE_BUTTON_X -> 2
        KeyEvent.KEYCODE_BUTTON_Y -> 3
        KeyEvent.KEYCODE_BUTTON_L1 -> 4
        KeyEvent.KEYCODE_BUTTON_R1 -> 5
        KeyEvent.KEYCODE_BUTTON_L2 -> 6
        KeyEvent.KEYCODE_BUTTON_R2 -> 7
        KeyEvent.KEYCODE_BUTTON_THUMBL -> 8
        KeyEvent.KEYCODE_BUTTON_THUMBR -> 9
        KeyEvent.KEYCODE_DPAD_UP -> 10
        KeyEvent.KEYCODE_DPAD_DOWN -> 11
        KeyEvent.KEYCODE_DPAD_LEFT -> 12
        KeyEvent.KEYCODE_DPAD_RIGHT -> 13
        KeyEvent.KEYCODE_BUTTON_START -> 14
        KeyEvent.KEYCODE_BUTTON_SELECT -> 15
        // Guide / Home / PS: the launcher menu (adv_shell GamepadButton::Home).
        KeyEvent.KEYCODE_BUTTON_MODE -> 16
        // Share / Create / Capture where the controller's key layout reports one
        // (GamepadButton::Share): the launcher's screenshot.
        KeyEvent.KEYCODE_MEDIA_RECORD -> 17
        else -> -1
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val tracked = trackedGamepads[event.deviceId]
        if (tracked != null) {
            val idx = mapGamepadKeyCode(event.keyCode)
            if (idx >= 0 && !(tracked.keyboard && event.keyCode in DPAD_KEYS)) {
                if (event.repeatCount == 0 && (event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP)) {
                    nativeGamepadButton(tracked.stableId, idx, event.action == KeyEvent.ACTION_DOWN)
                }
                return true
            }
        }
        // AND-APP-14: a Bluetooth S Pen air action arrives as the trigger key
        // res/xml/spen_remote_actions.xml names, from no controller.
        val air = event.keyCode - KeyEvent.KEYCODE_BUTTON_1
        if (tracked == null &&
            hasSpen() &&
            (event.device == null || !isRealGamepad(event.device)) &&
            air in 0 until SPEN_AIR_ACTIONS
        ) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                Log.i("hitode", "S Pen air action $air from device ${event.deviceId} source ${event.source}")
                nativeSpenAction(air)
            }
            return true
        }
        // AND-APP-20: a hardware keyboard plays the game unless the overlay
        // claims it. Back and the volume keys are never the game's.
        if ((event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP) &&
            nativeKey(event.keyCode, event.action == KeyEvent.ACTION_DOWN, event.repeatCount > 0)
        ) {
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    /**
     * The device has an S Pen (Samsung's `spen_usp` feature). A Bluetooth one can
     * send air actions; the feature does not tell whether this one can.
     */
    fun hasSpen(): Boolean = packageManager.hasSystemFeature("com.sec.feature.spen_usp")

    fun cryptCredentials(scope: String, data: ByteArray, encrypt: Boolean): ByteArray? =
        DeviceCredentials.crypt(scope, data, encrypt)

    private val ankiPermission = registerForActivityResult(ActivityResultContracts.RequestPermission()) {
        ankiAnswers.offer(it)
    }

    /** Runs on a native worker, which waits for the player's answer. */
    fun anki(note: String?): String {
        if (note != null) return AnkiDroid.add(this, JSONObject(note))
        if (AnkiDroid.status(this) == "permission") {
            ankiAnswers.clear()
            mainHandler.post { ankiPermission.launch(AnkiDroid.PERMISSION) }
            ankiAnswers.take()
        }
        return AnkiDroid.status(this)
    }

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
        val tracked = trackedGamepads[event.deviceId]
        if (tracked != null && event.action == MotionEvent.ACTION_MOVE) {
            val lx = event.getAxisValue(MotionEvent.AXIS_X)
            val ly = event.getAxisValue(MotionEvent.AXIS_Y)
            val rx = event.getAxisValue(MotionEvent.AXIS_Z)
            val ry = event.getAxisValue(MotionEvent.AXIS_RZ)
            val hatX = event.getAxisValue(MotionEvent.AXIS_HAT_X)
            val hatY = event.getAxisValue(MotionEvent.AXIS_HAT_Y)
            val lTrig = maxOf(event.getAxisValue(MotionEvent.AXIS_LTRIGGER), event.getAxisValue(MotionEvent.AXIS_BRAKE)) > 0.35f
            val rTrig = maxOf(event.getAxisValue(MotionEvent.AXIS_RTRIGGER), event.getAxisValue(MotionEvent.AXIS_GAS)) > 0.35f

            val up = hatY < -0.5f
            val down = hatY > 0.5f
            val left = hatX < -0.5f
            val right = hatX > 0.5f
            if (up != tracked.hatUp) { tracked.hatUp = up; nativeGamepadButton(tracked.stableId, 10, up) }
            if (down != tracked.hatDown) { tracked.hatDown = down; nativeGamepadButton(tracked.stableId, 11, down) }
            if (left != tracked.hatLeft) { tracked.hatLeft = left; nativeGamepadButton(tracked.stableId, 12, left) }
            if (right != tracked.hatRight) { tracked.hatRight = right; nativeGamepadButton(tracked.stableId, 13, right) }
            if (lTrig != tracked.trigL) { tracked.trigL = lTrig; nativeGamepadButton(tracked.stableId, 6, lTrig) }
            if (rTrig != tracked.trigR) { tracked.trigR = rTrig; nativeGamepadButton(tracked.stableId, 7, rTrig) }

            val needL = nativeGamepadStick(tracked.stableId, false, lx, ly)
            val needR = nativeGamepadStick(tracked.stableId, true, rx, ry)
            updateGamepadTick(needL || needR)
            return true
        }
        return super.dispatchGenericMotionEvent(event)
    }

    external fun nativeSurfaceCreated(surface: Surface, width: Int, height: Int)
    external fun nativeSurfaceChanged(surface: Surface, width: Int, height: Int)
    external fun nativeSurfaceDestroyed(surface: Surface, width: Int, height: Int)
    /** Called by the native trackpad cursor (AND-APP-14). */
    /**
     * Opens an external-storage volume folder in the system Files app
     * (DocumentsUI), asked for by name so file-handling apps do not offer
     * themselves. DocumentsUI stacks every ancestor folder for Back, so it
     * opens as its own task beside the launcher (split screen on large screens)
     * rather than on top of it.
     */
    fun revealFolder(path: String): Boolean {
        val documentId = externalDocumentId(File(path)) ?: return false
        val uri = DocumentsContract.buildDocumentUri(
            "com.android.externalstorage.documents",
            documentId
        )
        return revealDirectory(uri)
    }

    private fun externalDocumentId(target: File): String? {
        val normalized = target.toPath().normalize()
        if (Build.VERSION.SDK_INT >= 30) {
            val manager = getSystemService(StorageManager::class.java)
            for (volume in manager?.storageVolumes.orEmpty()) {
                val root = volume.directory?.toPath()?.normalize() ?: continue
                if (!normalized.startsWith(root)) continue
                val id = if (volume.isPrimary) "primary" else volume.uuid ?: continue
                val relative = root.relativize(normalized).toString().replace(File.separatorChar, '/')
                return "$id:$relative"
            }
        }
        val primary = Environment.getExternalStorageDirectory().toPath().normalize()
        if (!normalized.startsWith(primary)) return null
        val relative = primary.relativize(normalized).toString().replace(File.separatorChar, '/')
        return "primary:$relative"
    }

    fun revealImport(relative: String): Boolean {
        val uri = DocumentsContract.buildDocumentUri(DriveProvider.AUTHORITY, "${DriveProvider.GAMES}/$relative")
        return revealDirectory(uri)
    }

    /** Opens a game's screenshot folder in the system Files app, or the screenshots root when empty. */
    fun revealScreenshots(relative: String): Boolean {
        val trimmed = relative.trim('/')
        val docId = if (trimmed.isEmpty()) DriveProvider.SHOTS else "${DriveProvider.SHOTS}/$trimmed"
        val uri = DocumentsContract.buildDocumentUri(DriveProvider.AUTHORITY, docId)
        return revealDirectory(uri)
    }

    /** Opens a folder inside drive C: in the system Files app, falling back to the C: root. */
    fun revealDriveFolder(relative: String): Boolean {
        val trimmed = relative.trim('/')
        if (trimmed.isEmpty()) return revealDrive()
        val uri = DocumentsContract.buildDocumentUri(DriveProvider.AUTHORITY, "${DriveProvider.DRIVE}/$trimmed")
        return revealDirectory(uri) || revealDrive()
    }

    private fun revealDirectory(uri: android.net.Uri): Boolean {
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, DocumentsContract.Document.MIME_TYPE_DIR)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_LAUNCH_ADJACENT)
        val files = packageManager.queryIntentActivities(intent, 0)
            .firstOrNull { it.activityInfo.packageName.endsWith(".documentsui") }
            ?: return false
        intent.setClassName(files.activityInfo.packageName, files.activityInfo.name)
        return try {
            startActivity(intent)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    /** Opens drive C: of the Wine prefix in the system Files app. */
    fun revealDrive(): Boolean {
        val uri = DocumentsContract.buildRootUri(DriveProvider.AUTHORITY, DriveProvider.ROOT)
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(uri, DocumentsContract.Root.MIME_TYPE_ITEM)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_LAUNCH_ADJACENT)
        return try {
            startActivity(intent)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }

    fun setCursor(shown: Boolean, x: Float, y: Float, context: Boolean) {
        container?.setCursor(shown, x, y, context)
    }

    fun registerLanSyncService(
        port: Int,
        deviceId: String,
        fingerprint: String,
        deviceName: String,
        platform: String,
    ) {
        try {
            synchronized(nsdLock) {
                desiredLanNsd = LanNsdSpec(port, deviceId, fingerprint, deviceName, platform)
            }
            syncLanNsdRegistration()
        } catch (_: Throwable) {
        }
    }

    fun unregisterLanSyncService() {
        try {
            synchronized(nsdLock) {
                desiredLanNsd = null
            }
            stopLanNsdRegistration()
        } catch (_: Throwable) {
        }
    }

    private fun acquireMulticastLock(tag: String): WifiManager.MulticastLock? {
        return try {
            wifiManager?.createMulticastLock(tag)?.apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Throwable) {
            null
        }
    }

    private fun releaseMulticastLock(lock: WifiManager.MulticastLock?) {
        try {
            if (lock?.isHeld == true) lock.release()
        } catch (_: Throwable) {
        }
    }

    private fun syncLanNsdRegistration() {
        val manager = nsdManager ?: return
        synchronized(nsdLock) {
            val spec = desiredLanNsd
            if (spec == null || !resumed || spec.port <= 0) {
                stopLanNsdRegistrationLocked(manager)
                return
            }
            if (lanNsdRegListener != null && registeredLanNsdSpec == spec) {
                return
            }
            stopLanNsdRegistrationLocked(manager)
            val shortFp = spec.fingerprint.take(8)
            val info = NsdServiceInfo().apply {
                serviceName = if (shortFp.isNotEmpty()) "hitode-$shortFp" else "hitode"
                serviceType = LAN_NSD_SERVICE_TYPE
                port = spec.port
                setAttribute("v", "3")
                setAttribute("fp", spec.fingerprint)
                if (spec.deviceId.isNotEmpty()) setAttribute("id", spec.deviceId)
                if (spec.deviceName.isNotEmpty()) setAttribute("n", spec.deviceName.take(48))
                if (spec.platform.isNotEmpty()) setAttribute("p", spec.platform)
            }
            val listener = object : NsdManager.RegistrationListener {
                override fun onServiceRegistered(serviceInfo: NsdServiceInfo?) {}
                override fun onRegistrationFailed(serviceInfo: NsdServiceInfo?, errorCode: Int) {
                    try {
                        synchronized(nsdLock) {
                            if (lanNsdRegListener === this) {
                                lanNsdRegListener = null
                                registeredLanNsdSpec = null
                                releaseMulticastLock(lanNsdMulticastLock)
                                lanNsdMulticastLock = null
                            }
                        }
                    } catch (_: Throwable) {
                    }
                }
                override fun onServiceUnregistered(serviceInfo: NsdServiceInfo?) {}
                override fun onUnregistrationFailed(serviceInfo: NsdServiceInfo?, errorCode: Int) {}
            }
            lanNsdMulticastLock = acquireMulticastLock("hitode-lan-advertise")
            try {
                manager.registerService(info, NsdManager.PROTOCOL_DNS_SD, listener)
                lanNsdRegListener = listener
                registeredLanNsdSpec = spec
            } catch (_: Throwable) {
                registeredLanNsdSpec = null
                releaseMulticastLock(lanNsdMulticastLock)
                lanNsdMulticastLock = null
            }
        }
    }

    private fun stopLanNsdRegistration() {
        val manager = nsdManager ?: return
        synchronized(nsdLock) {
            stopLanNsdRegistrationLocked(manager)
        }
    }

    private fun stopLanNsdRegistrationLocked(manager: NsdManager) {
        val listener = lanNsdRegListener
        lanNsdRegListener = null
        registeredLanNsdSpec = null
        if (listener != null) {
            try {
                manager.unregisterService(listener)
            } catch (_: Throwable) {
            }
        }
        releaseMulticastLock(lanNsdMulticastLock)
        lanNsdMulticastLock = null
    }

    private fun pumpLegacyResolve(manager: NsdManager) {
        val now = android.os.SystemClock.elapsedRealtime()
        val dispatched: Triple<Long, Long, NsdServiceInfo> = synchronized(legacyResolveLock) {
            if (legacyResolving && now - legacyResolveStartedAt < LEGACY_RESOLVE_TIMEOUT_MS) {
                return
            }
            if (legacyResolving) {
                legacyResolving = false
                legacyResolveToken += 1
            }
            var candidate: Pair<Long, NsdServiceInfo>? = null
            while (candidate == null) {
                val polled = legacyResolveQueue.pollFirst() ?: return
                if (polled.first == legacyActiveScanId && legacyResolveSink != null) {
                    candidate = polled
                }
            }
            legacyResolving = true
            legacyResolveToken += 1
            legacyResolveStartedAt = now
            Triple(candidate.first, legacyResolveToken, candidate.second)
        }
        val (scanId, token, target) = dispatched
        // Watchdog in case a disappearing service never triggers a legacy resolve callback.
        mainHandler.postDelayed({
            try {
                val timedOut = synchronized(legacyResolveLock) {
                    if (legacyResolving && legacyResolveToken == token) {
                        legacyResolving = false
                        legacyResolveToken += 1
                        true
                    } else {
                        false
                    }
                }
                if (timedOut) pumpLegacyResolve(manager)
            } catch (_: Throwable) {
            }
        }, LEGACY_RESOLVE_TIMEOUT_MS)
        @Suppress("DEPRECATION")
        try {
            manager.resolveService(target, object : NsdManager.ResolveListener {
                override fun onResolveFailed(info: NsdServiceInfo?, errorCode: Int) {
                    try {
                        synchronized(legacyResolveLock) {
                            if (legacyResolveToken == token) legacyResolving = false
                        }
                        pumpLegacyResolve(manager)
                    } catch (_: Throwable) {
                    }
                }
                override fun onServiceResolved(resolved: NsdServiceInfo?) {
                    try {
                        val sink = synchronized(legacyResolveLock) {
                            if (legacyResolveToken == token) legacyResolving = false
                            if (scanId == legacyActiveScanId) legacyResolveSink else null
                        }
                        if (resolved != null) {
                            sink?.invoke(resolved)
                        }
                        pumpLegacyResolve(manager)
                    } catch (_: Throwable) {
                    }
                }
            })
        } catch (_: Throwable) {
            synchronized(legacyResolveLock) {
                if (legacyResolveToken == token) legacyResolving = false
            }
            pumpLegacyResolve(manager)
        }
    }

    /**
     * Starts a non-blocking `_hitode-sync._tcp` NSD scan on the UI thread and
     * delivers the JSON result asynchronously via `nativeLanDiscoveryComplete`.
     */
    fun startLanSyncDiscovery(scanId: Long, timeoutMs: Int): Boolean {
        return try {
            startLanSyncDiscoveryInner(scanId, timeoutMs)
        } catch (_: Throwable) {
            false
        }
    }

    private fun startLanSyncDiscoveryInner(scanId: Long, timeoutMs: Int): Boolean {
        if (isDestroyed || isFinishing) return false
        val manager = nsdManager ?: return false
        val clampedMs = timeoutMs.coerceIn(200, 4000).toLong()
        val found = LinkedHashMap<String, JSONObject>()
        val seenKeys = HashSet<String>()
        val foundLock = Any()
        val selfName = synchronized(nsdLock) {
            desiredLanNsd?.fingerprint?.take(8)?.takeIf { it.isNotEmpty() }?.let { "hitode-$it" }
        }
        val api34Session = if (Build.VERSION.SDK_INT >= 34) {
            NsdApi34.Session(manager, safeNsdExecutor)
        } else {
            null
        }
        var discoveryClosed = false
        val discoveryFailed = AtomicBoolean(false)
        val finished = AtomicBoolean(false)

        fun recordInfo(info: NsdServiceInfo) {
            try {
                val attrs = info.attributes ?: return
                val ver = attrs["v"]?.let { String(it, Charsets.UTF_8) } ?: ""
                if (ver != "3") return
                val fp = attrs["fp"]?.let { String(it, Charsets.UTF_8) } ?: ""
                val deviceId = attrs["id"]?.let { String(it, Charsets.UTF_8) } ?: ""
                val dedupKey = fp.ifEmpty { deviceId }
                if (dedupKey.isEmpty() || info.port <= 0) return
                val ipv4 = if (Build.VERSION.SDK_INT >= 34) {
                    NsdApi34.extractIpv4(info)
                } else {
                    @Suppress("DEPRECATION")
                    info.host?.takeIf { it is Inet4Address && !it.isLoopbackAddress } as? Inet4Address
                } ?: return
                val host = ipv4.hostAddress ?: return
                val obj = JSONObject().apply {
                    put("deviceId", deviceId)
                    put("deviceName", attrs["n"]?.let { String(it, Charsets.UTF_8) }?.ifEmpty { "Hitode" } ?: "Hitode")
                    put("platform", attrs["p"]?.let { String(it, Charsets.UTF_8) } ?: "unknown")
                    put("fingerprint", fp)
                    put("addr", "$host:${info.port}")
                    put("paired", false)
                }
                synchronized(foundLock) {
                    if (!discoveryClosed) {
                        found[dedupKey] = obj
                    }
                }
            } catch (_: Throwable) {
            }
        }

        val legacyScanId = if (api34Session == null) {
            synchronized(legacyResolveLock) {
                legacyActiveScanId += 1
                legacyResolveSink = ::recordInfo
                legacyActiveScanId
            }
        } else {
            0L
        }

        var finishRunnableRef: Runnable? = null
        val discoveryListener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String?) {}
            override fun onDiscoveryStopped(serviceType: String?) {}
            override fun onStartDiscoveryFailed(serviceType: String?, errorCode: Int) {
                try {
                    discoveryFailed.set(true)
                    finishRunnableRef?.let { mainHandler.post(it) }
                } catch (_: Throwable) {
                }
            }
            override fun onStopDiscoveryFailed(serviceType: String?, errorCode: Int) {}
            override fun onServiceLost(serviceInfo: NsdServiceInfo?) {}
            override fun onServiceFound(serviceInfo: NsdServiceInfo?) {
                try {
                    val info = serviceInfo ?: return
                    val name = info.serviceName ?: return
                    if (selfName != null && name.equals(selfName, ignoreCase = true)) {
                        return
                    }
                    val candidateKey = "$name|${info.serviceType.orEmpty()}"
                    val isNew = synchronized(foundLock) {
                        if (discoveryClosed) false else seenKeys.add(candidateKey)
                    }
                    if (!isNew) return
                    if (api34Session != null) {
                        api34Session.register(info, ::recordInfo)
                    } else {
                        synchronized(legacyResolveLock) {
                            if (legacyActiveScanId == legacyScanId) {
                                legacyResolveQueue.addLast(legacyScanId to info)
                            }
                        }
                        pumpLegacyResolve(manager)
                    }
                } catch (_: Throwable) {
                }
            }
        }

        val multicastLock = acquireMulticastLock("hitode-lan-discover")
        val finishRunnable = Runnable {
            if (!finished.compareAndSet(false, true)) return@Runnable
            try {
                synchronized(nsdLock) {
                    activeLanScans.remove(scanId)
                }
                synchronized(foundLock) {
                    discoveryClosed = true
                }
                if (api34Session == null) {
                    synchronized(legacyResolveLock) {
                        if (legacyActiveScanId == legacyScanId) {
                            legacyResolveSink = null
                        }
                        legacyResolveQueue.removeIf { it.first == legacyScanId }
                    }
                }
                if (!discoveryFailed.get()) {
                    try {
                        manager.stopServiceDiscovery(discoveryListener)
                    } catch (_: Throwable) {
                    }
                }
                try {
                    api34Session?.close()
                } catch (_: Throwable) {
                }
                releaseMulticastLock(multicastLock)
                val arr = JSONArray()
                synchronized(foundLock) {
                    for (obj in found.values) arr.put(obj)
                }
                nativeLanDiscoveryComplete(scanId, arr.toString())
            } catch (_: Throwable) {
                try {
                    nativeLanDiscoveryComplete(scanId, "[]")
                } catch (_: Throwable) {
                }
            }
        }
        finishRunnableRef = finishRunnable

        synchronized(nsdLock) {
            activeLanScans[scanId] = finishRunnable
        }
        try {
            manager.discoverServices(LAN_NSD_SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, discoveryListener)
        } catch (_: Throwable) {
            finished.set(true)
            synchronized(nsdLock) {
                activeLanScans.remove(scanId)
            }
            synchronized(foundLock) {
                discoveryClosed = true
            }
            if (api34Session == null) {
                synchronized(legacyResolveLock) {
                    if (legacyActiveScanId == legacyScanId) {
                        legacyResolveSink = null
                    }
                    legacyResolveQueue.removeIf { it.first == legacyScanId }
                }
            }
            try {
                api34Session?.close()
            } catch (_: Throwable) {
            }
            releaseMulticastLock(multicastLock)
            return false
        }
        mainHandler.postDelayed(finishRunnable, clampedMs)
        return true
    }

    /** Isolated API 34+ NSD helpers so ART on API 29-33 never verifies `ServiceInfoCallback`. */
    @Keep
    @RequiresApi(34)
    private object NsdApi34 {
        fun extractIpv4(info: NsdServiceInfo): Inet4Address? {
            return try {
                info.hostAddresses
                    .firstOrNull { it is Inet4Address && !it.isLoopbackAddress } as? Inet4Address
            } catch (_: Throwable) {
                null
            }
        }

        @Keep
        class Session(
            private val manager: NsdManager,
            private val executor: Executor,
        ) {
            private val lock = Any()
            private val callbacks = ArrayList<NsdManager.ServiceInfoCallback>()
            private var closed = false

            fun register(serviceInfo: NsdServiceInfo, onUpdate: (NsdServiceInfo) -> Unit) {
                synchronized(lock) {
                    if (closed) return
                    val cb = object : NsdManager.ServiceInfoCallback {
                        override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                            try {
                                synchronized(lock) { callbacks.remove(this) }
                            } catch (_: Throwable) {
                            }
                        }
                        override fun onServiceUpdated(resolved: NsdServiceInfo) {
                            try {
                                if (synchronized(lock) { closed }) return
                                onUpdate(resolved)
                            } catch (_: Throwable) {
                            }
                        }
                        override fun onServiceLost() {}
                        override fun onServiceInfoCallbackUnregistered() {}
                    }
                    try {
                        manager.registerServiceInfoCallback(serviceInfo, executor, cb)
                        callbacks.add(cb)
                    } catch (_: Throwable) {
                    }
                }
            }

            fun close() {
                synchronized(lock) {
                    closed = true
                    val copy = ArrayList(callbacks)
                    callbacks.clear()
                    for (cb in copy) {
                        try {
                            manager.unregisterServiceInfoCallback(cb)
                        } catch (_: Throwable) {
                        }
                    }
                }
            }
        }
    }

    companion object {
        private const val LAN_NSD_SERVICE_TYPE = "_hitode-sync._tcp"
        private const val LEGACY_RESOLVE_TIMEOUT_MS = 1500L

        // Outlives an activity that is recreated while the question is open.
        private val ankiAnswers = LinkedBlockingQueue<Boolean>()
    }

    external fun nativeScreen(
        width: Float,
        height: Float,
        cutouts: FloatArray,
        cornerRadius: Float,
        gestures: FloatArray,
        density: Float,
    ): FloatArray?
    external fun nativeRouteTouch(xCss: Float, yCss: Float): Boolean
    external fun nativeTouch(pointer: Int, action: Int, x: Float, y: Float, radius: Float)
    external fun nativePen(action: Int, x: Float, y: Float, eraser: Boolean, buttons: Int)
    external fun nativeMouse(x: Float, y: Float, buttons: Int)
    external fun nativeWheel(notches: Float)
    external fun nativeKey(code: Int, down: Boolean, repeat: Boolean): Boolean
    external fun nativeFocusLost()
    external fun nativeSpenAction(action: Int)
    external fun nativeSubtitleMenu(action: String)
    external fun nativePause()
    external fun nativeBack(edge: Int)
    external fun nativeResume()
    external fun nativeDestroy()
    external fun nativeSystemDeviceName(name: String)
    external fun nativeLanDiscoveryComplete(scanId: Long, json: String)
    external fun nativeGamepadConnected(id: String, name: String, style: Int)
    external fun nativeGamepadDisconnected(id: String)
    external fun nativeGamepadButton(id: String, buttonIdx: Int, down: Boolean)
    external fun nativeGamepadStick(id: String, rightStick: Boolean, x: Float, y: Float): Boolean
    external fun nativeGamepadTick(): Boolean
    external fun nativeAudioFocus(active: Boolean)
    external fun nativeAudioDuck(ducked: Boolean)
    external fun nativeAudioBecomingNoisy()
    external fun nativeTrimMemory()
}
