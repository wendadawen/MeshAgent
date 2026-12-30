package dev.meshagent.mobile

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities

/**
 * 进程级单实例引用计数的默认网络切换监听器（`minSdk = 24`）：
 * 确保宿主 Activity 与前台保活服务同时存活时仅注册一个 `ConnectivityManager` 回调，
 * 保活启停既不重复派发也不提前注销；同时追踪 `NET_CAPABILITY_VALIDATED` 以在认证 Wi-Fi 放行后即时重连。
 */
internal object DefaultNetworkMonitor {
    private val lock = Any()
    private var refCount = 0
    private var appCtx: Context? = null
    private var callback: ConnectivityManager.NetworkCallback? = null
    private var lastNetworkHandle: Long? = null
    private var lastTransportMask = 0
    private var lastValidated = false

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
                // 注册时固定当前网络与连通性基线：离线或未放行认证 Wi-Fi 随后恢复/放行时均须唤醒。
                val active = cm.activeNetwork
                val initialCaps = active?.let { readCapabilities(cm, it) }
                lastNetworkHandle = active?.networkHandle
                lastTransportMask = initialCaps?.let { transportMask(it) } ?: 0
                lastValidated =
                    initialCaps?.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED) == true
                cm.registerDefaultNetworkCallback(cb)
                callback = cb
                refCount += 1
                appCtx = ctx
                true
            } catch (_: Exception) {
                callback = null
                lastNetworkHandle = null
                lastTransportMask = 0
                lastValidated = false
                false
            }
        }
    }

    fun release() {
        val (ctx, cb) = synchronized(lock) {
            if (refCount > 0) refCount -= 1
            if (refCount > 0) return
            val current = callback ?: run {
                appCtx = null
                return
            }
            val savedCtx = appCtx
            callback = null
            appCtx = null
            lastNetworkHandle = null
            lastTransportMask = 0
            lastValidated = false
            savedCtx to current
        }
        val cm = ctx?.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager ?: return
        try {
            cm.unregisterNetworkCallback(cb)
        } catch (_: Exception) {
            // 忽略系统侧已自动解绑异常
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
                    KeepAliveService.notifyNetworkChanged(appCtx)
                }
            }

            override fun onLost(network: Network) {
                synchronized(lock) {
                    if (callback !== this || lastNetworkHandle != network.networkHandle) return
                    // 仅清理旧网络基线而不盲目唤醒：若系统切往新网络，随后的 onAvailable / becameValidated 会精准触发单次重连；
                    // 若彻底断网离线，避免空拨放大重试计数并击碎前端静默宽限。
                    lastNetworkHandle = null
                    lastTransportMask = 0
                    lastValidated = false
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

    private fun transportMask(caps: NetworkCapabilities): Int {
        var mask = 0
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) mask = mask or 1
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) mask = mask or 2
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)) mask = mask or 4
        if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) mask = mask or 8
        return mask
    }
}
