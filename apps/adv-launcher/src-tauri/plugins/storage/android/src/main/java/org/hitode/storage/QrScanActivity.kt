package org.hitode.storage

import android.Manifest
import android.annotation.SuppressLint
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.*
import android.hardware.camera2.*
import android.hardware.display.DisplayManager
import android.media.ImageReader
import android.os.*
import android.view.*
import android.widget.*
import com.google.zxing.*
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader

class QrScanActivity : Activity(), TextureView.SurfaceTextureListener {
    companion object {
        const val DENIED = RESULT_FIRST_USER
        const val UNAVAILABLE = RESULT_FIRST_USER + 1
    }

    private val preview by lazy { TextureView(this) }
    private val prompt by lazy { TextView(this) }
    private val torch by lazy { ToggleButton(this) }
    private val main = Handler(Looper.getMainLooper())
    // A 180-degree rotation leaves the TextureView dimensions unchanged.
    private val displays by lazy { getSystemService(DisplayManager::class.java) }
    private val rotationListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(id: Int) {}
        override fun onDisplayRemoved(id: Int) {}
        override fun onDisplayChanged(id: Int) {
            if (id == preview.display?.displayId) transform()
        }
    }
    private var resumed = false
    private var generation = 0
    private var opening = false
    private var device: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var surface: Surface? = null
    private var reader: ImageReader? = null
    private var worker: HandlerThread? = null
    private var request: CaptureRequest.Builder? = null
    private var frame: FrameSize? = null
    private var sensor = 0
    private var front = false

    private fun label(en: String, zh: String, ja: String) = when (resources.configuration.locales[0].language) {
        "zh" -> zh
        "ja" -> ja
        else -> en
    }

    private fun dp(value: Int) = (value * resources.displayMetrics.density).toInt()

    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        val root = FrameLayout(this)
        root.setBackgroundColor(Color.BLACK)
        preview.surfaceTextureListener = this
        root.addView(preview)
        root.addView(object : View(this) {
            private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                strokeWidth = dp(3).toFloat()
                color = Color.WHITE
            }
            override fun onDraw(canvas: Canvas) {
                val radius = minOf(width, height) * 0.36f
                canvas.translate(width / 2f, height / 2f)
                canvas.drawRoundRect(-radius, -radius, radius, radius, dp(18).toFloat(), dp(18).toFloat(), paint)
            }
        })
        prompt.apply {
            text = label("Frame the pairing QR code", "将配对二维码放入框内", "ペアリング用のQRコードを枠に合わせてください")
            textSize = 18f
            gravity = Gravity.CENTER
            setTextColor(Color.WHITE)
            setBackgroundColor(0x99000000.toInt())
            setPadding(dp(16), dp(12), dp(16), dp(12))
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
        }
        root.addView(prompt, FrameLayout.LayoutParams(-1, -2, Gravity.TOP).apply { topMargin = dp(48) })
        val controls = LinearLayout(this).apply {
            gravity = Gravity.CENTER
            addView(Button(context).apply {
                text = label("Cancel", "取消", "キャンセル")
                minHeight = dp(52)
                setOnClickListener { finish() }
            })
            torch.apply {
                textOn = label("Flash off", "关闭手电筒", "ライトを消す")
                textOff = label("Flash on", "打开手电筒", "ライトを点ける")
                isChecked = false
                minHeight = dp(52)
                visibility = View.GONE
                setOnCheckedChangeListener { _, _ -> repeatPreview() }
            }
            addView(torch)
        }
        root.addView(controls, FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM).apply { bottomMargin = dp(48) })
        setContentView(root)
        if (!packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) {
            complete(UNAVAILABLE)
        } else if (!permitted()) {
            requestPermissions(arrayOf(Manifest.permission.CAMERA), 1)
        }
    }

    private fun permitted() = checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

    override fun onRequestPermissionsResult(code: Int, permissions: Array<out String>, results: IntArray) {
        super.onRequestPermissionsResult(code, permissions, results)
        if (permitted()) startCamera() else complete(DENIED)
    }

    private fun complete(result: Int, uri: String? = null) {
        if (isFinishing || isDestroyed) return
        setResult(result, uri?.let { Intent().putExtra("uri", it) })
        finish()
    }

    override fun onResume() {
        super.onResume()
        displays.registerDisplayListener(rotationListener, main)
        resumed = true
        startCamera()
        transform()
    }

    override fun onPause() {
        displays.unregisterDisplayListener(rotationListener)
        resumed = false
        stopCamera()
        super.onPause()
    }

    override fun onDestroy() {
        stopCamera()
        super.onDestroy()
    }

    override fun onSurfaceTextureAvailable(texture: SurfaceTexture, w: Int, h: Int) = startCamera()
    override fun onSurfaceTextureSizeChanged(texture: SurfaceTexture, w: Int, h: Int) = transform()
    override fun onSurfaceTextureUpdated(texture: SurfaceTexture) {}
    override fun onSurfaceTextureDestroyed(texture: SurfaceTexture): Boolean {
        stopCamera()
        return true
    }

    private fun transform() {
        val size = frame ?: return
        val view = FrameSize(preview.width, preview.height)
        if (view.width == 0 || view.height == 0) return
        val crop = previewTransform(size, view, sensor, (preview.display?.rotation ?: 0) * 90, front)
        val x = view.width / 2f
        val y = view.height / 2f
        preview.setTransform(Matrix().apply {
            setScale(crop.scaleX, crop.scaleY, x, y)
            postRotate(crop.rotation.toFloat(), x, y)
        })
    }

    // All camera state and callbacks live on main. A late open after pause
    // still has a live callback handler and closes its own device.
    private fun stopCamera() {
        generation++
        opening = false
        frame = null
        request = null
        session?.close()
        session = null
        device?.close()
        device = null
        surface?.release()
        surface = null
        val images = reader
        reader = null
        worker?.let {
            Handler(it.looper).post { images?.close() }
            it.quitSafely()
        }
        worker = null
        torch.isChecked = false
    }

    private inline fun cameraCall(block: () -> Unit) {
        try {
            block()
        } catch (_: SecurityException) {
            complete(DENIED)
        } catch (_: CameraAccessException) {
            complete(UNAVAILABLE)
        } catch (_: RuntimeException) {
            complete(UNAVAILABLE)
        }
    }

    @SuppressLint("MissingPermission")
    private fun startCamera() {
        val texture = preview.surfaceTexture ?: return
        if (!resumed || opening || isFinishing || !permitted()) return
        opening = true
        val token = generation
        cameraCall {
            val manager = getSystemService(CameraManager::class.java)
            val cameras = manager.cameraIdList.map { it to manager.getCameraCharacteristics(it) }
            val (id, info) = cameras.firstOrNull {
                it.second[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_BACK
            } ?: cameras.firstOrNull() ?: return complete(UNAVAILABLE)
            val map = info[CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP] ?: return complete(UNAVAILABLE)
            val outputs = map.getOutputSizes(SurfaceTexture::class.java).toSet()
            val size = chooseFrame(map.getOutputSizes(ImageFormat.YUV_420_888)
                .filter { it in outputs }.map { FrameSize(it.width, it.height) }) ?: return complete(UNAVAILABLE)
            frame = size
            sensor = info[CameraCharacteristics.SENSOR_ORIENTATION] ?: 0
            front = info[CameraCharacteristics.LENS_FACING] == CameraCharacteristics.LENS_FACING_FRONT
            transform()
            texture.setDefaultBufferSize(size.width, size.height)
            val target = Surface(texture)
            surface = target
            val images = ImageReader.newInstance(size.width, size.height, ImageFormat.YUV_420_888, 3)
            reader = images
            val thread = HandlerThread("Pairing QR").apply { start() }
            worker = thread
            images.setOnImageAvailableListener(Decoder(token), Handler(thread.looper))
            torch.visibility = if (info[CameraCharacteristics.FLASH_INFO_AVAILABLE] == true) View.VISIBLE else View.GONE
            manager.openCamera(id, object : CameraDevice.StateCallback() {
                override fun onOpened(camera: CameraDevice) {
                    if (token != generation) return camera.close()
                    device = camera
                    cameraCall {
                        request = camera.createCaptureRequest(CameraDevice.TEMPLATE_PREVIEW).apply {
                            addTarget(target)
                            addTarget(images.surface)
                            val af = CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_PICTURE
                            if (info[CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES]?.contains(af) == true) {
                                set(CaptureRequest.CONTROL_AF_MODE, af)
                            }
                        }
                        @Suppress("DEPRECATION")
                        camera.createCaptureSession(listOf(target, images.surface),
                            object : CameraCaptureSession.StateCallback() {
                                override fun onConfigured(value: CameraCaptureSession) {
                                    if (token != generation) return value.close()
                                    session = value
                                    repeatPreview()
                                }
                                override fun onConfigureFailed(value: CameraCaptureSession) {
                                    if (token == generation) complete(UNAVAILABLE)
                                }
                            }, main)
                    }
                }
                override fun onDisconnected(camera: CameraDevice) {
                    camera.close()
                    if (token == generation) complete(UNAVAILABLE)
                }
                override fun onError(camera: CameraDevice, error: Int) = onDisconnected(camera)
            }, main)
        }
    }

    private fun repeatPreview() {
        val builder = request ?: return
        cameraCall {
            if (torch.visibility == View.VISIBLE) {
                builder.set(CaptureRequest.FLASH_MODE,
                    if (torch.isChecked) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF)
            }
            session?.setRepeatingRequest(builder.build(), null, main)
        }
    }

    private inner class Decoder(private val token: Int) : ImageReader.OnImageAvailableListener {
        private val qr = QRCodeReader()
        private val hints = mapOf(DecodeHintType.POSSIBLE_FORMATS to listOf(BarcodeFormat.QR_CODE))
        private var nextFrame = 0L
        private var pixels = ByteArray(0)

        override fun onImageAvailable(source: ImageReader) {
            val image = try { source.acquireLatestImage() } catch (_: IllegalStateException) { null }
            image?.use {
                val now = SystemClock.elapsedRealtime()
                if (now < nextFrame) return
                nextFrame = now + 220
                val y = image.planes[0]
                val width = image.width
                val height = image.height
                if (pixels.size != width * height) pixels = ByteArray(width * height)
                val buffer = y.buffer
                for (row in 0 until height) {
                    buffer.position(row * y.rowStride)
                    buffer.get(pixels, row * width, width)
                }
                val luma = PlanarYUVLuminanceSource(pixels, width, height, 0, 0, width, height, false)
                val text = try {
                    qr.decode(BinaryBitmap(HybridBinarizer(luma)), hints).text
                } catch (_: ReaderException) {
                    return
                } finally {
                    qr.reset()
                }
                val valid = isPairingUri(text)
                main.post {
                    if (token == generation) {
                        if (valid) complete(RESULT_OK, text)
                        else prompt.text = label("Scan a Hitode pairing QR code", "请扫描 Hitode 配对二维码",
                            "Hitodeのペアリング用QRコードを読み取ってください")
                    }
                }
            }
        }
    }
}
