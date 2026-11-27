package id.tidyr.storage

import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.os.OperationCanceledException
import android.os.ParcelFileDescriptor
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import org.json.JSONArray
import org.json.JSONException
import java.io.FileNotFoundException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit

internal class StorageFailure(message: String, val code: String) : Exception(message)

internal data class NativeResult(
    val data: JSObject,
    val descriptor: ParcelFileDescriptor? = null,
)

internal fun json(vararg values: Pair<String, Any?>): JSObject = JSObject().apply {
    values.forEach { (key, value) -> put(key, value ?: org.json.JSONObject.NULL) }
}

internal fun pageArgs(args: JSObject): Pair<Int, Int> {
    val offset = args.getInt("offset")
    val limit = args.getInt("limit")
    if (offset < 0 || limit !in 1..200 || offset > Int.MAX_VALUE - 201) {
        throw StorageFailure("Batas halaman tidak valid; gunakan 1–200 item.", "E_ARGUMENT")
    }
    return offset to limit
}

internal fun requiredBoolean(args: JSObject, key: String): Boolean =
    args.get(key) as? Boolean
        ?: throw StorageFailure("Argumen boolean penyimpanan tidak valid.", "E_ARGUMENT")

internal fun uriStrings(args: JSObject): List<String> {
    val values = args.getJSONArray("uris")
    if (values.length() !in 1..2000) {
        throw StorageFailure("Pilih 1–2.000 item untuk satu permintaan.", "E_ARGUMENT")
    }
    return List(values.length()) { values.getString(it) }
}

internal fun page(items: JSONArray, next: Int?, access: JSObject): JSObject = json(
    "items" to items,
    "next_offset" to next,
    "access" to access,
)

/** Activity-owned, bounded workers. No descriptor is detached before its response is delivered. */
internal class StorageWork(profile: DeviceProfile, private val settled: (Invoke) -> Unit) {
    private data class Pending(val invoke: Invoke, val signal: CancellationSignal)

    private val lock = Any()
    private var closed = false
    private val pending = mutableMapOf<Long, Pending>()
    private val handler = Handler(Looper.getMainLooper())
    private val executor = ThreadPoolExecutor(
        profile.storageThreads, profile.storageThreads, 0L, TimeUnit.MILLISECONDS,
        ArrayBlockingQueue<Runnable>(profile.storageThreads * 2),
        { task -> Thread(task, "tidyr-storage").apply { isDaemon = true } },
    )

    fun isPending(invoke: Invoke): Boolean = synchronized(lock) {
        !closed && pending.containsKey(invoke.id)
    }

    fun cancelReads(exceptId: Long?) {
        val signals = synchronized(lock) {
            pending.values.filter { it.invoke.id != exceptId }.map { it.signal }
        }
        // Cancellation may contact a provider; never hold the response/lifecycle lock here.
        signals.forEach { it.cancel() }
    }

    // A null result hands completion to a permission/activity callback, without a dialog timeout.
    fun run(invoke: Invoke, block: (CancellationSignal) -> NativeResult?) {
        val signal = CancellationSignal()
        synchronized(lock) {
            if (closed) {
                invoke.reject("Aktivitas sudah ditutup. Buka kembali aplikasi.", "E_LIFECYCLE")
                return
            }
            pending[invoke.id] = Pending(invoke, signal)
        }
        try {
            executor.execute {
                val timeout = Runnable { signal.cancel() }
                handler.postDelayed(timeout, 30_000L)
                try {
                    signal.throwIfCanceled()
                    val result = block(signal)
                    if (result != null) {
                        if (signal.isCanceled) {
                            result.descriptor?.close()
                            throw OperationCanceledException()
                        }
                        complete(invoke, result)
                    }
                } catch (error: Exception) {
                    fail(invoke, error)
                } finally {
                    handler.removeCallbacks(timeout)
                }
            }
        } catch (_: RejectedExecutionException) {
            fail(invoke, StorageFailure("Penyimpanan sedang sibuk. Coba lagi.", "E_BUSY"))
        }
    }

    fun complete(invoke: Invoke, result: NativeResult) {
        synchronized(lock) {
            if (!pending.containsKey(invoke.id)) {
                result.descriptor?.close()
                return
            }
            val descriptor = result.descriptor
            if (descriptor == null) {
                pending.remove(invoke.id)
                settled(invoke)
                invoke.resolve(result.data)
            } else {
                descriptor.use {
                    val fd = it.detachFd()
                    pending.remove(invoke.id)
                    settled(invoke)
                    try {
                        invoke.resolve(result.data.put("fd", fd))
                    } catch (error: Exception) {
                        ParcelFileDescriptor.adoptFd(fd).close()
                        invoke.reject("Pengiriman descriptor gagal; buka ulang dokumen.", "E_OPEN")
                    }
                }
            }
        }
    }

    fun fail(invoke: Invoke, error: Exception) {
        synchronized(lock) {
            if (pending.remove(invoke.id) == null) return
            settled(invoke)
            // Never pass a provider exception to Tauri: its message/stack can disclose raw URIs.
            when (error) {
                is StorageFailure -> invoke.reject(error.message, error.code)
                is SecurityException -> invoke.reject(
                    "Akses penyimpanan tidak tersedia. Berikan izin atau pilih ulang sumber.", "E_ACCESS",
                )
                is OperationCanceledException, is InterruptedException -> invoke.reject(
                    "Pembacaan dibatalkan atau melewati batas waktu. Coba lagi.", "E_CANCELLED",
                )
                is JSONException, is IllegalArgumentException -> invoke.reject(
                    "Argumen penyimpanan atau sumber tidak valid.", "E_ARGUMENT",
                )
                is FileNotFoundException -> invoke.reject(
                    "Sumber tidak ditemukan atau tidak lagi tersedia.", "E_NOT_FOUND",
                )
                else -> invoke.reject("Operasi penyimpanan gagal. Coba pindai ulang.", "E_STORAGE")
            }
        }
    }

    fun close() {
        synchronized(lock) {
            if (closed) return
            closed = true
            pending.values.forEach {
                it.signal.cancel()
                settled(it.invoke)
                it.invoke.reject(
                    "Aktivitas ditutup; hasil operasi sistem harus diperiksa kembali.", "E_LIFECYCLE",
                )
            }
            pending.clear()
        }
        executor.shutdownNow()
    }
}
