package io.github.teamclouday.androidMic.ui

import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Process
import android.util.Log
import androidx.core.content.ContextCompat
import io.github.teamclouday.androidMic.AndroidMicApp
import io.github.teamclouday.androidMic.domain.service.AUTO_CONNECT_ACTION
import io.github.teamclouday.androidMic.domain.service.ForegroundService
import io.github.teamclouday.androidMic.domain.service.RemoteWakePolicy

/**
 * Silent entry for the PC's "start streaming over the cable" intent.
 *
 * The PC used to `am start` [MainActivity], which put a full window over
 * whatever the user was doing every time `adb reverse` was rebuilt (issue #51).
 * This activity uses `Theme.NoDisplay`, hands the request to
 * [ForegroundService] and finishes in `onCreate`, so a wake no longer brings a
 * UI to the front.
 *
 * The entry is meant for `adb shell` (the identity the PC side runs as); a
 * caller check drops obvious strangers where the ROM reports one. The phone's
 * own "Auto connect" switch and its paused state still decide whether anything
 * actually starts.
 */
class AutoConnectActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        try {
            val request = intent
            if (request == null || !isFromShell()) {
                Log.w(
                    TAG,
                    "ignoring auto-connect request from ${callerPackage() ?: "unknown"}" +
                            " (uid ${launchedFrom()})"
                )
                return
            }
            if (!request.getBooleanExtra(MainActivity.EXTRA_AUTO_CONNECT, false)) return

            val prefs = AndroidMicApp.appModule.appPreferences
            val allowed = RemoteWakePolicy.shouldWake(
                mode = prefs.mode.getBlocking(),
                autoConnect = prefs.autoConnect.getBlocking(),
                paused = prefs.autoConnectPaused.getBlocking(),
                hasRecordPermission = checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) ==
                        PackageManager.PERMISSION_GRANTED,
            )
            if (!allowed) {
                Log.i(TAG, "auto-connect request declined by the phone settings")
                return
            }

            val service = Intent(this, ForegroundService::class.java).apply {
                action = AUTO_CONNECT_ACTION
                request.getStringExtra(MainActivity.EXTRA_PC_IP)
                    ?.let { putExtra(MainActivity.EXTRA_PC_IP, it) }
                putExtra(
                    MainActivity.EXTRA_PC_PORT,
                    request.getIntExtra(MainActivity.EXTRA_PC_PORT, -1)
                )
            }
            ContextCompat.startForegroundService(this, service)
            Log.i(TAG, "auto-connect handed to ForegroundService")
        } catch (e: Exception) {
            Log.w(TAG, "auto-connect failed: ${e.message}")
        } finally {
            finish()
        }
    }

    /**
     * The entry exists for the PC, which runs `am start` through `adb shell`.
     * The package name is the primary signal; the launch uid is a fallback.
     *
     * One MI9 / Android 15 ROM reports no provenance at all for a shell launch
     * (`launchedFromUid == -1`, null package), so "unknown" is accepted there —
     * the same reachability MainActivity has always had. Where the ROM does
     * report the caller, anything that is not `com.android.shell` is dropped.
     */
    private fun isFromShell(): Boolean {
        val pkg = callerPackage()
        if (pkg != null) return pkg == SHELL_PACKAGE
        val uid = launchedFromUidOrUnknown()
        return uid == Process.SHELL_UID || uid == UNKNOWN_UID
    }

    /** `getLaunchedFromPackage` is public only since Android 14. */
    private fun callerPackage(): String? {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            launchedFromPackage
        } else {
            null
        }
    }

    /** `getLaunchedFromUid` is public since Android 5.1, so 5.1–13 can still
     *  compare against the shell uid instead of accepting everyone. */
    private fun launchedFromUidOrUnknown(): Int {
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.LOLLIPOP_MR1) {
            launchedFromUid
        } else {
            UNKNOWN_UID
        }
    }

    private fun launchedFrom(): String {
        val uid = launchedFromUidOrUnknown()
        return if (uid == UNKNOWN_UID) "unknown" else uid.toString()
    }

    companion object {
        private const val TAG = "AutoConnectActivity"
        private const val SHELL_PACKAGE = "com.android.shell"
        private const val UNKNOWN_UID = -1
    }
}
