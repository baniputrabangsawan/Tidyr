package id.tidyr.storage

import android.Manifest
import android.app.Activity
import android.content.ContentResolver
import android.content.ContentUris
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.provider.MediaStore
import app.tauri.plugin.JSObject
import org.json.JSONArray
import java.io.FileNotFoundException

internal class MediaAccess(val images: Boolean, val videos: Boolean, val partial: Boolean) {
    fun json(): JSObject = json("images" to images, "videos" to videos, "partial" to partial)
}

internal class MediaBridge(private val activity: Activity) {
    private val resolver get() = activity.contentResolver

    fun access(): MediaAccess {
        val images = granted(Manifest.permission.READ_MEDIA_IMAGES)
        val videos = granted(Manifest.permission.READ_MEDIA_VIDEO)
        val selected = Build.VERSION.SDK_INT >= 34 &&
            granted(Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED)
        return MediaAccess(images, videos, selected && !(images && videos))
    }

    private fun granted(permission: String): Boolean =
        activity.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

    fun query(offset: Int, limit: Int, signal: CancellationSignal): JSObject {
        val access = access()
        val types = mutableListOf<String>()
        if (access.images || access.partial) types.add(MediaStore.Files.FileColumns.MEDIA_TYPE_IMAGE.toString())
        if (access.videos || access.partial) types.add(MediaStore.Files.FileColumns.MEDIA_TYPE_VIDEO.toString())
        if (types.isEmpty()) {
            throw StorageFailure("Berikan akses foto atau video sebelum memindai.", "E_ACCESS")
        }
        val selection = "${MediaStore.MediaColumns.IS_PENDING} = 0 AND " +
            "${MediaStore.MediaColumns.IS_TRASHED} = 0 AND " +
            "${MediaStore.Files.FileColumns.MEDIA_TYPE} IN (${types.joinToString(",") { "?" }})"
        val args = Bundle().apply {
            putString(ContentResolver.QUERY_ARG_SQL_SELECTION, selection)
            putStringArray(ContentResolver.QUERY_ARG_SQL_SELECTION_ARGS, types.toTypedArray())
            putStringArray(ContentResolver.QUERY_ARG_SORT_COLUMNS, arrayOf(
                MediaStore.MediaColumns._ID, MediaStore.MediaColumns.VOLUME_NAME,
            ))
            putInt(ContentResolver.QUERY_ARG_SORT_DIRECTION, ContentResolver.QUERY_SORT_DIRECTION_ASCENDING)
            putInt(ContentResolver.QUERY_ARG_OFFSET, offset)
            putInt(ContentResolver.QUERY_ARG_LIMIT, limit + 1)
            putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_EXCLUDE)
            putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_EXCLUDE)
        }
        // The synthetic external collection merges all currently mounted external volumes.
        // VOLUME_NAME is returned per row; never construct identity from a display path or ID alone.
        val cursor = resolver.query(
            MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL),
            QUERY_PROJECTION, args, signal,
        ) ?: throw StorageFailure("Penyedia media tidak mengembalikan hasil kueri.", "E_QUERY")
        cursor.use {
            val columns = MediaColumns(it)
            val items = JSONArray()
            while (items.length() < limit && it.moveToNext()) {
                signal.throwIfCanceled()
                val id = it.getLong(columns.id)
                val volume = it.getString(columns.volume)
                    ?: throw StorageFailure("Identitas volume media tidak tersedia.", "E_QUERY")
                val collection = when (it.getInt(columns.type)) {
                    MediaStore.Files.FileColumns.MEDIA_TYPE_IMAGE -> MediaStore.Images.Media.getContentUri(volume)
                    MediaStore.Files.FileColumns.MEDIA_TYPE_VIDEO -> MediaStore.Video.Media.getContentUri(volume)
                    else -> throw StorageFailure("Jenis media tidak sesuai dengan kueri.", "E_QUERY")
                }
                items.put(json(
                    "uri" to ContentUris.withAppendedId(collection, id).toString(),
                    "media_id" to id,
                    "display_name" to it.getString(columns.name).orEmpty(),
                    "relative_path" to it.getString(columns.path).orEmpty(),
                    "size" to it.requiredMetadataLong(columns.size),
                    "mtime" to it.requiredMetadataLong(columns.mtime),
                    "mime_type" to it.getString(columns.mime).orEmpty(),
                    "favorite" to it.nullableLong(columns.favorite)?.let { value -> value != 0L },
                    "generation" to it.nullableLong(columns.generation),
                    "provider_version" to MediaStore.getVersion(activity, volume),
                ))
            }
            signal.throwIfCanceled()
            val next = if (it.moveToNext()) offset + items.length() else null
            return page(items, next, access.json())
        }
    }

    fun inspect(values: List<String>, signal: CancellationSignal): JSObject {
        // Validate the entire batch before doing I/O, including restore/reconciliation inputs.
        val uris = values.map(::mediaUri)
        val items = JSONArray()
        for (uri in uris) {
            signal.throwIfCanceled()
            val fullRead = hasFullRead(uri)
            val row = try {
                val args = Bundle().apply {
                    putInt(MediaStore.QUERY_ARG_MATCH_TRASHED, MediaStore.MATCH_INCLUDE)
                    putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
                }
                val cursor = resolver.query(uri, INSPECT_PROJECTION, args, signal)
                    ?: throw StorageFailure("Status media tidak dapat diperiksa.", "E_QUERY")
                cursor.use {
                    if (!it.moveToFirst()) {
                        // Partial access filters inaccessible rows out of queries. An empty cursor
                        // is not evidence of deletion unless full access for this media type exists.
                        state(uri, if (fullRead) "missing" else "inaccessible")
                    } else {
                        json(
                            "uri" to uri.toString(),
                            "media_id" to ContentUris.parseId(uri),
                            "display_name" to it.getString(it.getColumnIndexOrThrow(MediaStore.MediaColumns.DISPLAY_NAME)).orEmpty(),
                            "relative_path" to it.getString(it.getColumnIndexOrThrow(MediaStore.MediaColumns.RELATIVE_PATH)).orEmpty(),
                            "mime_type" to it.getString(it.getColumnIndexOrThrow(MediaStore.MediaColumns.MIME_TYPE)).orEmpty(),
                            "favorite" to it.nullableLong(it.getColumnIndexOrThrow(MediaStore.MediaColumns.IS_FAVORITE))?.let { value -> value != 0L },
                            "state" to if (it.getInt(it.getColumnIndexOrThrow(MediaStore.MediaColumns.IS_TRASHED)) != 0) {
                                "trashed"
                            } else {
                                "active"
                            },
                            "size" to it.nullableLong(it.getColumnIndexOrThrow(MediaStore.MediaColumns.SIZE)),
                            "mtime" to it.nullableLong(it.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_MODIFIED)),
                            "generation" to it.nullableLong(it.getColumnIndexOrThrow(MediaStore.MediaColumns.GENERATION_MODIFIED)),
                            "expires_at" to it.nullableLong(it.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_EXPIRES)),
                            "provider_version" to MediaStore.getVersion(activity, uri.pathSegments[0]),
                        )
                    }
                }
            } catch (_: SecurityException) {
                state(uri, "inaccessible")
            } catch (_: FileNotFoundException) {
                state(uri, if (fullRead) "missing" else "inaccessible")
            }
            items.put(row)
        }
        return json("items" to items)
    }

    private fun hasFullRead(uri: Uri): Boolean {
        val access = access()
        return when (uri.pathSegments[1]) {
            "images" -> access.images
            "video" -> access.videos
            else -> access.images && access.videos
        }
    }

    private fun state(uri: Uri, value: String): JSObject = json(
        "uri" to uri.toString(), "state" to value,
        "size" to null, "mtime" to null, "generation" to null, "expires_at" to null,
        "provider_version" to null,
    )

    private class MediaColumns(cursor: Cursor) {
        val id = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns._ID)
        val volume = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.VOLUME_NAME)
        val type = cursor.getColumnIndexOrThrow(MediaStore.Files.FileColumns.MEDIA_TYPE)
        val name = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DISPLAY_NAME)
        val path = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.RELATIVE_PATH)
        val size = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.SIZE)
        val mtime = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_MODIFIED)
        val mime = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.MIME_TYPE)
        val favorite = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.IS_FAVORITE)
        val generation = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.GENERATION_MODIFIED)
    }

    companion object {
        private val VOLUME = Regex("[A-Za-z0-9_-]+")
        private val QUERY_PROJECTION = arrayOf(
            MediaStore.MediaColumns._ID, MediaStore.MediaColumns.VOLUME_NAME,
            MediaStore.Files.FileColumns.MEDIA_TYPE, MediaStore.MediaColumns.DISPLAY_NAME,
            MediaStore.MediaColumns.RELATIVE_PATH, MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_MODIFIED, MediaStore.MediaColumns.MIME_TYPE,
            MediaStore.MediaColumns.IS_FAVORITE, MediaStore.MediaColumns.GENERATION_MODIFIED,
        )
        private val INSPECT_PROJECTION = arrayOf(
            MediaStore.MediaColumns.IS_TRASHED, MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_MODIFIED, MediaStore.MediaColumns.GENERATION_MODIFIED,
            MediaStore.MediaColumns.DATE_EXPIRES,
            MediaStore.MediaColumns.DISPLAY_NAME, MediaStore.MediaColumns.RELATIVE_PATH,
            MediaStore.MediaColumns.MIME_TYPE, MediaStore.MediaColumns.IS_FAVORITE,
        )

        fun mediaUri(value: String): Uri {
            val uri = Uri.parse(value)
            val parts = uri.pathSegments
            val mediaItem = (parts.size == 4 && parts[1] in setOf("images", "video") && parts[2] == "media") ||
                (parts.size == 3 && parts[1] == "file")
            if (uri.scheme != ContentResolver.SCHEME_CONTENT || uri.authority != MediaStore.AUTHORITY ||
                uri.query != null || uri.fragment != null || !mediaItem ||
                !VOLUME.matches(parts[0]) || (parts.last().toLongOrNull() ?: 0L) <= 0L
            ) {
                throw StorageFailure("Gunakan URI item MediaStore yang valid.", "E_URI")
            }
            return uri
        }
    }
}

internal fun Cursor.nullableLong(index: Int): Long? = if (isNull(index)) null else getLong(index)

internal fun Cursor.requiredMetadataLong(index: Int): Long =
    nullableLong(index)?.takeIf { it >= 0L }
        ?: throw StorageFailure("Ukuran atau waktu perubahan sumber tidak tersedia. Pindai ulang sumber.", "E_METADATA")
