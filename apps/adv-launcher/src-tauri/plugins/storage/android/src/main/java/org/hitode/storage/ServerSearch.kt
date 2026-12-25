package org.hitode.storage

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Handler
import android.os.Looper

/** One DNS-SD search for `_smb._tcp`. All state belongs to the main thread. */
internal class ServerSearch(context: Context, private val done: (Map<String, String>) -> Unit) {
    private val manager = context.getSystemService(NsdManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    private val found = sortedMapOf<String, String>()
    private val queue = ArrayDeque<NsdServiceInfo>()
    private var resolving = false
    private var finished = false

    private val listener = object : NsdManager.DiscoveryListener {
        override fun onServiceFound(info: NsdServiceInfo) {
            main.post {
                queue.add(info)
                resolveNext()
            }
        }
        override fun onServiceLost(info: NsdServiceInfo) {}
        override fun onDiscoveryStarted(type: String) {
            main.postDelayed({ runCatching { manager.stopServiceDiscovery(this) } }, SEARCH_MS)
        }
        override fun onDiscoveryStopped(type: String) {}
        override fun onStartDiscoveryFailed(type: String, code: Int) {}
        override fun onStopDiscoveryFailed(type: String, code: Int) {}
    }

    fun start() {
        main.post {
            runCatching {
                manager.discoverServices("_smb._tcp", NsdManager.PROTOCOL_DNS_SD, listener)
            }
            main.postDelayed({
                finished = true
                done(found)
            }, SEARCH_MS)
        }
    }

    /** NsdManager resolves one service at a time. */
    private fun resolveNext() {
        if (resolving || finished) return
        val info = queue.removeFirstOrNull() ?: return
        resolving = true
        @Suppress("DEPRECATION")
        manager.resolveService(info, object : NsdManager.ResolveListener {
            override fun onServiceResolved(info: NsdServiceInfo) = next {
                info.host?.hostAddress?.let { host ->
                    val name = if (':' in host && info.port != SMB_PORT) "[$host]" else host
                    found[info.serviceName] = if (info.port == SMB_PORT) name else "$name:${info.port}"
                }
            }
            override fun onResolveFailed(info: NsdServiceInfo, code: Int) = next {}
        })
    }

    private fun next(record: () -> Unit) {
        main.post {
            if (!finished) record()
            resolving = false
            resolveNext()
        }
    }

    private companion object {
        const val SEARCH_MS = 3000L
        /** The port that an address without one means. */
        const val SMB_PORT = 445
    }
}
