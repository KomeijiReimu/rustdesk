package com.carriez.flutter_hbb

import android.app.Application
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.util.Log
import ffi.FFI
import java.net.InetAddress

class MainApplication : Application() {
    internal val documentStorage by lazy { DocumentStorage(this) }

    @androidx.annotation.Keep
    fun rustDocumentStorage(request: String): String = documentStorage.request(request)

    companion object {
        private const val TAG = "MainApplication"
    }

    private data class NetworkPath(
        val network: Network,
        val interfaceName: String?,
        val addresses: Set<InetAddress>
    )

    override fun onCreate() {
        super.onCreate()
        Log.d(TAG, "App start")
        FFI.onAppStart(applicationContext)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            // One process-wide callback, including across activity recreation.
            val manager = getSystemService(ConnectivityManager::class.java) ?: return
            try {
                manager.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
                    private var validated: Network? = null
                    private var path: NetworkPath? = null

                    override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                        if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                            if (validated == network) validated = null
                        } else if (validated != network) {
                            validated = network
                            FFI.onNetworkRestored()
                            FFI.onNetworkChanged()
                        }
                    }

                    override fun onLinkPropertiesChanged(network: Network, properties: LinkProperties) {
                        // Link properties can arrive before validation. Compare only within the
                        // same network, ignoring address order, lifetime and DNS-only updates.
                        val previous = path
                        val next = NetworkPath(
                            network, properties.interfaceName,
                            properties.linkAddresses.map { it.address }.toSet()
                        )
                        path = next
                        if (validated == network && previous?.network == network && previous != next) {
                            FFI.onNetworkChanged()
                        }
                    }

                    override fun onLost(network: Network) {
                        if (validated == network) validated = null
                        if (path?.network == network) path = null
                    }
                })
            } catch (_: RuntimeException) {
                Log.w(TAG, "Network notifications unavailable; using timed recovery")
            }
        }
    }
}
