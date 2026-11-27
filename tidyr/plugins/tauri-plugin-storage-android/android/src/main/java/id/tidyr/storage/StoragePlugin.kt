package id.tidyr.storage

import android.Manifest
import android.app.Activity
import android.content.ContentUris
import android.net.Uri
import android.os.Build
import android.provider.DocumentsContract
import android.provider.MediaStore
import androidx.activity.result.ActivityResult
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AppCompatActivity
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.Plugin
import org.json.JSONArray
import java.util.concurrent.atomic.AtomicReference

@TauriPlugin(permissions = [
    Permission(strings = [Manifest.permission.READ_MEDIA_IMAGES], alias = "images"),
    Permission(strings = [Manifest.permission.READ_MEDIA_VIDEO], alias = "videos"),
    Permission(strings = [Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED], alias = "selected"),
])
class StoragePlugin(private val activity: Activity) : Plugin(activity) {
    private val dialog = AtomicReference<Invoke?>(null)
    private val work = StorageWork(DeviceProfile.capture(activity)) { invoke ->
        dialog.compareAndSet(invoke, null)
    }
    private val media = MediaBridge(activity)
    private val documents = SafBridge(activity, media)

    @Command
    fun deviceProfile(invoke: Invoke) {
        // Capture each request: battery recovery must not require restarting the activity.
        work.run(invoke) { NativeResult(DeviceProfile.capture(activity).json()) }
    }

    @Command
    fun permissions(invoke: Invoke) {
        work.run(invoke) { NativeResult(media.access().json()) }
    }

    @Command
    fun cancelReads(invoke: Invoke) {
        // Bypass the I/O pool so blocked providers cannot queue cancellation behind themselves.
        try {
            work.cancelReads(dialog.get()?.id)
            invoke.resolve(json())
        } catch (_: Exception) {
            invoke.reject("Pembatalan pembacaan tidak dapat diselesaikan.", "E_CANCELLED")
        }
    }

    @Command
    fun requestAccess(invoke: Invoke) {
        if (!reserveDialog(invoke)) return
        work.run(invoke) {
            onUi(invoke) {
                val aliases = if (Build.VERSION.SDK_INT >= 34) {
                    arrayOf("images", "videos", "selected")
                } else {
                    arrayOf("images", "videos")
                }
                requestPermissionForAliases(aliases, invoke, "accessResult")
            }
            null
        }
    }

    @PermissionCallback
    fun accessResult(invoke: Invoke) {
        if (!work.isPending(invoke)) return
        work.run(invoke) { NativeResult(media.access().json()) }
    }

    @Command
    fun queryMedia(invoke: Invoke) {
        work.run(invoke) { signal ->
            val (offset, limit) = pageArgs(invoke.getArgs())
            NativeResult(media.query(offset, limit, signal))
        }
    }

    @Command
    fun openMedia(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val value = args.getString("uri")
            val uri = if (Uri.parse(value).authority == MediaStore.AUTHORITY) {
                checkedMediaUri(value, args.getLong("mediaId"))
            } else {
                documents.requireIdentity(value, args.getString("treeUri")).also {
                    if (!DocumentsContract.isDocumentUri(activity, it)) {
                        throw StorageFailure("Pilih URI dokumen, bukan URI folder.", "E_URI")
                    }
                }
            }
            val resolver = activity.contentResolver
            val mediaVideo = uri.authority == MediaStore.AUTHORITY &&
                (uri.pathSegments[1] == "video" ||
                    (uri.pathSegments[1] == "file" && resolver.getType(uri)?.startsWith("video/") == true))
            val opened = resolver.openFileDescriptor(uri, "r", signal)
                ?: throw StorageFailure("Dokumen tidak dapat dibuka untuk dibaca.", "E_OPEN")
            var descriptor = opened
            try {
                if (mediaVideo) {
                    // Avoid compatibility transcoding when hashing video bytes. This API does
                    // not request unredacted photo metadata or require additional permissions.
                    val original = MediaStore.getOriginalMediaFormatFileDescriptor(activity, opened)
                    if (original !== opened) {
                        try {
                            if (original.fd == opened.fd) opened.detachFd() else opened.close()
                        } catch (error: Exception) {
                            original.close()
                            throw error
                        }
                    }
                    descriptor = original
                }
                signal.throwIfCanceled()
                NativeResult(json(), descriptor)
            } catch (error: Exception) {
                descriptor.close()
                throw error
            }
        }
    }

    @Command
    fun inspectMedia(invoke: Invoke) {
        work.run(invoke) { signal ->
            NativeResult(media.inspect(checkedMediaValues(invoke.getArgs()), signal))
        }
    }

    @Command
    fun trashMedia(invoke: Invoke) {
        if (!reserveDialog(invoke)) return
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val values = checkedMediaValues(args)
            val trashed = requiredBoolean(args, "trashed")
            val uris = values.map { MediaBridge.mediaUri(it) }
            if (uris.toSet().size != uris.size) {
                throw StorageFailure("Satu item tidak boleh diulang dalam satu permintaan.", "E_ARGUMENT")
            }
            signal.throwIfCanceled()
            // The sole media mutation API: trash=true for apply and false for restore.
            // The caller journals and validates keepers before invoking this method.
            val request = MediaStore.createTrashRequest(activity.contentResolver, uris, trashed)
            signal.throwIfCanceled()
            onUi(invoke) {
                startIntentSenderForResult(
                    invoke, IntentSenderRequest.Builder(request.intentSender).build(), "trashResult",
                )
            }
            null
        }
    }

    @ActivityCallback
    fun trashResult(invoke: Invoke, result: ActivityResult) {
        if (!work.isPending(invoke)) return
        if (result.data?.hasExtra(
                ActivityResultContracts.StartIntentSenderForResult.EXTRA_SEND_INTENT_EXCEPTION,
            ) == true
        ) {
            work.fail(invoke, StorageFailure("Dialog persetujuan sistem tidak dapat dibuka.", "E_SYSTEM_DIALOG"))
            return
        }
        when (result.resultCode) {
            Activity.RESULT_OK -> work.complete(invoke, NativeResult(json("approved" to true)))
            Activity.RESULT_CANCELED -> work.complete(invoke, NativeResult(json("approved" to false)))
            else -> work.fail(invoke, StorageFailure(
                "Hasil persetujuan sistem tidak diketahui. Periksa kembali status media.", "E_SYSTEM_DIALOG",
            ))
        }
    }

    @Command
    fun pickDocuments(invoke: Invoke) {
        if (!reserveDialog(invoke)) return
        work.run(invoke) {
            val tree = requiredBoolean(invoke.getArgs(), "tree")
            val intent = documents.pickerIntent(tree)
            onUi(invoke) { startActivityForResult(invoke, intent, "documentsResult") }
            null
        }
    }

    @ActivityCallback
    fun documentsResult(invoke: Invoke, result: ActivityResult) {
        if (!work.isPending(invoke)) return
        work.run(invoke) { signal ->
            val tree = requiredBoolean(invoke.getArgs(), "tree")
            when (result.resultCode) {
                Activity.RESULT_OK -> NativeResult(documents.pickerResult(result.data, tree, signal))
                Activity.RESULT_CANCELED -> NativeResult(json("uris" to JSONArray(), "tree" to tree))
                else -> throw StorageFailure("Pemilih dokumen tidak dapat diselesaikan.", "E_PICKER")
            }
        }
    }

    @Command
    fun queryDocuments(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val (offset, limit) = pageArgs(args)
            documents.requireIdentity(args.getString("uri"), args.getString("treeUri"))
            NativeResult(documents.query(args.getString("uri"), offset, limit, signal))
        }
    }

    @Command
    fun inspectDocument(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            documents.requireIdentity(args.getString("uri"), args.getString("treeUri"))
            NativeResult(documents.inspect(args.getString("uri"), signal))
        }
    }

    @Command
    fun createDirectory(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            documents.requireIdentity(args.getString("parentUri"), args.getString("treeUri"))
            NativeResult(documents.create(
                args.getString("parentUri"), args.getString("name"),
                DocumentsContract.Document.MIME_TYPE_DIR, signal,
            ))
        }
    }

    @Command
    fun createDocument(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            documents.requireIdentity(args.getString("parentUri"), args.getString("treeUri"))
            NativeResult(documents.create(
                args.getString("parentUri"), args.getString("name"), args.getString("mimeType"), signal,
            ))
        }
    }

    @Command
    fun openDocumentWrite(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            documents.requireIdentity(args.getString("uri"), args.getString("treeUri"))
            NativeResult(json(), documents.openWrite(args.getString("uri"), signal))
        }
    }

    @Command
    fun moveDocument(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val tree = args.getString("treeUri")
            documents.requireIdentity(args.getString("uri"), tree)
            documents.requireIdentity(args.getString("sourceParentUri"), tree)
            documents.requireIdentity(args.getString("targetParentUri"), tree)
            NativeResult(documents.move(
                args.getString("uri"), args.getString("sourceParentUri"), args.getString("targetParentUri"), signal,
            ))
        }
    }

    @Command
    fun renameDocument(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val tree = args.getString("treeUri")
            documents.requireIdentity(args.getString("uri"), tree)
            documents.requireIdentity(args.getString("sourceParentUri"), tree)
            NativeResult(documents.rename(
                args.getString("uri"), args.getString("sourceParentUri"), args.getString("name"), signal,
            ))
        }
    }

    // This command is not a webview capability. Rust must validate journaled
    // quarantine identity, a fresh hash/size, and >=30-day retention first.
    @Command
    fun deleteDocument(invoke: Invoke) {
        work.run(invoke) { signal ->
            val args = invoke.getArgs()
            val tree = args.getString("treeUri")
            documents.requireIdentity(args.getString("uri"), tree)
            documents.requireIdentity(args.getString("quarantineRootUri"), tree)
            NativeResult(documents.deleteQuarantined(
                args.getString("uri"), args.getString("quarantineRootUri"), signal,
            ))
        }
    }

    private fun checkedMediaUri(value: String, expectedId: Long): Uri =
        MediaBridge.mediaUri(value).also {
            if (expectedId <= 0L || ContentUris.parseId(it) != expectedId) {
                throw StorageFailure("Identitas baris media tidak cocok dengan URI sumber.", "E_URI")
            }
        }

    private fun checkedMediaValues(args: app.tauri.plugin.JSObject): List<String> {
        val values = uriStrings(args)
        val ids = args.getJSONArray("mediaIds")
        if (ids.length() != values.size) {
            throw StorageFailure("Identitas baris media tidak lengkap.", "E_ARGUMENT")
        }
        values.forEachIndexed { index, value -> checkedMediaUri(value, ids.getLong(index)) }
        return values
    }

    private fun reserveDialog(invoke: Invoke): Boolean {
        if (dialog.compareAndSet(null, invoke)) return true
        invoke.reject("Selesaikan dialog penyimpanan yang sedang terbuka terlebih dahulu.", "E_BUSY")
        return false
    }

    private fun onUi(invoke: Invoke, action: () -> Unit) {
        activity.runOnUiThread {
            if (!work.isPending(invoke)) return@runOnUiThread
            try {
                if (activity.isFinishing || activity.isDestroyed) {
                    throw StorageFailure("Aktivitas sudah ditutup. Buka kembali aplikasi.", "E_LIFECYCLE")
                }
                action()
            } catch (error: Exception) {
                work.fail(invoke, error)
            }
        }
    }

    override fun onDestroy(activity: AppCompatActivity) {
        work.close()
        dialog.set(null)
    }
}
