package dev.meshagent.mobile

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import androidx.core.content.ContextCompat

/**
 * 进程级单实例引用计数的默认网络与热点切换监听器（`minSdk = 24`）：
 * 追踪默认网络句柄、传输类型、`NET_CAPABILITY_VALIDATED`、本地 IP/路由变更以及个人热点/共享网络切换，
 * 第一时间经原生套接字唤醒 Rust 连接池并触发局域网直连探优。
 */
internal object DefaultNetworkMonitor {
    private const val ACTION_WIFI_AP_STATE_CHANGED = "android.net.wifi.WIFI_AP_STATE_CHANGED"
    private const val ACTION_TETHER_STATE_CHANGED = "android.net.conn.TETHER_STATE_CHANGED"
    private const val EXTRA_WIFI_AP_STATE = "wifi_state"
    private const val WIFI_AP_STATE_DISABLED = 11
    private const val WIFI_AP_STATE_ENABLED = 13

    private val lock = Any()
    private var refCount = 0
    private var appCtx: Context? = null
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var hotspotReceiver: BroadcastReceiver? = null
    private var lastNetworkHandle: Long? = null
    private var lastTransportMask = 0
    private var lastValidated = false
    private var lastLinkFingerprint: String? = null

    fun acquire(context: Context): Boolean {
        val ctx = context.applicationContext
        KeepAliveService.rememberAppContext(ctx)
        val cm = ctx.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return false
        synchronized(lock) {
            if (callback != null) {
                refCount += 1
                appCtx = ctx
                return true
            }
            val cb = createCallback()
            return try {
                val active = cm.activeNetwork
                val initialCaps = active?.let { readCapabilities(cm, it) }
                lastNetworkHandle = active?.networkHandle
                lastTransportMask = initialCaps?.let { transportMask(it) } ?: 0
                lastValidated =
                    initialCaps?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true
                lastLinkFingerprint = active?.let { readLinkProperties(cm, it)?.let(::linkFingerprint) }
                cm.registerDefaultNetworkCallback(cb)
                callback = cb
                registerHotspotReceiver(ctx)
                refCount += 1
                appCtx = ctx
                true
            } catch (_: Exception) {
                callback = null
                lastNetworkHandle = null
                lastTransportMask = 0
                lastValidated = false
                lastLinkFingerprint = null
                false
            }
        }
    }

    fun release() {
        val (ctx, cb, receiver) = synchronized(lock) {
            if (refCount > 0) refCount -= 1
            if (refCount > 0) return
            val current = callback ?: run {
                appCtx = null
                return
            }
            val savedCtx = appCtx
            val savedReceiver = hotspotReceiver
            callback = null
            hotspotReceiver = null
            appCtx = null
            lastNetworkHandle = null
            lastTransportMask = 0
            lastValidated = false
            lastLinkFingerprint = null
            Triple(savedCtx, current, savedReceiver)
        }
        if (ctx != null && receiver != null) {
            try {
                ctx.unregisterReceiver(receiver)
            } catch (_: Exception) {
                // 忽略重复注销异常
            }
        }
        val cm = ctx?.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        try {
            cm.unregisterNetworkCallback(cb)
        } catch (_: Exception) {
            // 忽略系统侧已自动解绑异常
        }
    }

    private fun registerHotspotReceiver(ctx: Context) {
        val receiver = object : BroadcastReceiver() {
            private var lastApState: Int? = null
            private var lastTetherActive: Set<String>? = null

            override fun onReceive(context: Context?, intent: Intent?) {
                val action = intent?.action ?: return
                val shouldNotify = synchronized(lock) {
                    if (hotspotReceiver !== this) return
                    when (action) {
                        ACTION_WIFI_AP_STATE_CHANGED -> {
                            val state = intent.getIntExtra(EXTRA_WIFI_AP_STATE, -1)
                            if (state != WIFI_AP_STATE_ENABLED && state != WIFI_AP_STATE_DISABLED) return
                            val changed = state != lastApState
                            lastApState = state
                            !isInitialStickyBroadcast && changed
                        }
                        ACTION_TETHER_STATE_CHANGED -> {
                            val active = intent.getStringArrayListExtra("tetherArray")?.toSet() ?: return
                            val changed = active != lastTetherActive
                            lastTetherActive = active
                            !isInitialStickyBroadcast && changed
                        }
                        else -> false
                    }
                }
                if (shouldNotify) KeepAliveService.notifyNetworkChanged(appCtx)
            }
        }
        val filter = IntentFilter().apply {
            addAction(ACTION_WIFI_AP_STATE_CHANGED)
            addAction(ACTION_TETHER_STATE_CHANGED)
        }
        try {
            ContextCompat.registerReceiver(ctx, receiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
            hotspotReceiver = receiver
        } catch (_: Exception) {
            hotspotReceiver = null
        }
    }

    private fun createCallback(): ConnectivityManager.NetworkCallback =
        object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                synchronized(lock) {
                    if (callback !== this || lastNetworkHandle == network.networkHandle) return
                    lastNetworkHandle = network.networkHandle
                    lastTransportMask = 0
                    lastValidated = false
                    lastLinkFingerprint = null
                    KeepAliveService.notifyNetworkChanged(appCtx)
                }
            }

            override fun onLost(network: Network) {
                synchronized(lock) {
                    if (callback !== this || lastNetworkHandle != network.networkHandle) return
                    lastNetworkHandle = null
                    lastTransportMask = 0
                    lastValidated = false
                    lastLinkFingerprint = null
                    KeepAliveService.notifyNetworkChanged(appCtx)
                }
            }

            override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
                synchronized(lock) {
                    if (callback !== this || lastNetworkHandle != network.networkHandle) return
                    val next = linkFingerprint(linkProperties)
                    val changed = lastLinkFingerprint != null && next != lastLinkFingerprint
                    lastLinkFingerprint = next
                    if (changed && next.isNotEmpty()) {
                        KeepAliveService.notifyNetworkChanged(appCtx)
                    }
                }
            }

            override fun onCapabilitiesChanged(
                network: Network,
                networkCapabilities: NetworkCapabilities,
            ) {
                synchronized(lock) {
                    // 上一代监听、已丢失网络的迟到回调均不得覆盖当前默认网络。
                    if (callback !== this || lastNetworkHandle != network.networkHandle) return
                    val mask = transportMask(networkCapabilities)
                    val validated =
                        networkCapabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
                    val transportChanged = mask != 0 && mask != lastTransportMask
                    val becameValidated = validated && !lastValidated
                    val shouldNotify = (transportChanged && lastTransportMask != 0) || becameValidated
                    if (mask != 0) lastTransportMask = mask
                    lastValidated = validated
                    if (shouldNotify) KeepAliveService.notifyNetworkChanged(appCtx)
                }
            }
        }

    private fun readCapabilities(
        cm: ConnectivityManager,
        network: Network,
    ): NetworkCapabilities? =
        try {
            cm.getNetworkCapabilities(network)
        } catch (_: Exception) {
            null
        }

    private fun readLinkProperties(
        cm: ConnectivityManager,
        network: Network,
    ): LinkProperties? =
        try {
            cm.getLinkProperties(network)
        } catch (_: Exception) {
            null
        }

    private fun linkFingerprint(props: LinkProperties): String {
        val iface = props.interfaceName.orEmpty()
        val addrs = props.linkAddresses
            .mapNotNull { it.address }
            .filter { !it.isLinkLocalAddress && !it.isLoopbackAddress }
            .mapNotNull { it.hostAddress }
            .sorted()
            .joinToString(",")
        val gateways = props.routes
            .mapNotNull { it.gateway }
            .filter { !it.isAnyLocalAddress }
            .mapNotNull { it.hostAddress }
            .sorted()
            .joinToString(",")
        return "$iface|$addrs|$gateways"
    }

    private fun transportMask(caps: NetworkCapabilities): Int {
        var mask = 0
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) mask = mask or 1
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) mask = mask or 2
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) mask = mask or 4
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) mask = mask or 8
        return mask
    }
}
