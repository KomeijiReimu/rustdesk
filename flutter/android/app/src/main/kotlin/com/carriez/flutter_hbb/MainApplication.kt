package com.carriez.flutter_hbb

import android.app.Application
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.util.Log
import ffi.FFI

class MainApplication : Application() {
    internal val documentStorage by lazy { DocumentStorage(this) }

    @androidx.annotation.Keep
    fun rustDocumentStorage(request: String): String = documentStorage.request(request)

    companion object {
        private const val TAG = "MainApplication"
    }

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

                    override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                        if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                            if (validated == network) validated = null
                        } else if (validated != network) {
                            validated = network
                            FFI.onNetworkRestored()
                        }
                    }

                    override fun onLost(network: Network) {
                        if (validated == network) validated = null
                    }
                })
            } catch (_: RuntimeException) {
                Log.w(TAG, "Network notifications unavailable; using timed recovery")
            }
        }
    }
}
