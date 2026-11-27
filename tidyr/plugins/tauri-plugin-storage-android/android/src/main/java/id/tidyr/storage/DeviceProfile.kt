package id.tidyr.storage

import android.app.ActivityManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.BatteryManager
import app.tauri.plugin.JSObject

/** Current OS facts only; Rust owns scan admission and resource policy. */
internal data class DeviceProfile(
    val availableRamBytes: Long,
    val lowRam: Boolean,
    val cores: Int,
    val batteryPercent: Int?,
    val charging: Boolean,
) {
    // Bound the native I/O executor as well as the Rust scan workers. Unknown
    // memory is conservative; this is not an estimate of installed hardware.
    val storageThreads: Int
        get() = if (lowRam || availableRamBytes <= 2L * 1024 * 1024 * 1024) {
            1
        } else {
            (cores - 1).coerceIn(1, 2)
        }

    fun json(): JSObject = json(
        "available_ram_bytes" to availableRamBytes,
        "low_ram" to lowRam,
        "cores" to cores,
        "battery_percent" to batteryPercent,
        "charging" to charging,
        "mobile" to true,
    )

    companion object {
        fun capture(context: Context): DeviceProfile {
            val manager = context.getSystemService(ActivityManager::class.java)
            val memory = ActivityManager.MemoryInfo()
            manager?.getMemoryInfo(memory)
            // ACTION_BATTERY_CHANGED is sticky: a null receiver reads its latest
            // snapshot without a subscription, permission, or background work.
            val battery = context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))
            val level = battery?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
            val scale = battery?.getIntExtra(BatteryManager.EXTRA_SCALE, -1) ?: -1
            val present = battery?.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true) ?: false
            val percent = if (present && level >= 0 && scale > 0) {
                ((level.toLong() * 100) / scale).coerceIn(0, 100).toInt()
            } else {
                null
            }
            val status = battery?.getIntExtra(BatteryManager.EXTRA_STATUS, BatteryManager.BATTERY_STATUS_UNKNOWN)
            val plugged = battery?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0
            return DeviceProfile(
                availableRamBytes = memory.availMem.coerceAtLeast(0),
                lowRam = manager?.isLowRamDevice ?: true,
                cores = Runtime.getRuntime().availableProcessors().coerceAtLeast(1),
                batteryPercent = percent,
                charging = plugged != 0 || status == BatteryManager.BATTERY_STATUS_CHARGING ||
                    status == BatteryManager.BATTERY_STATUS_FULL,
            )
        }
    }
}
