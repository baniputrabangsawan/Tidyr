package id.tidyr.storage

import android.app.Activity
import android.content.ContentResolver
import android.content.Intent
import android.content.pm.PackageManager
import android.database.Cursor
import android.net.Uri
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Process
import android.provider.DocumentsContract
import app.tauri.plugin.JSObject
import org.json.JSONArray
import android.os.ParcelFileDescriptor
import java.util.concurrent.ConcurrentHashMap

internal class SafBridge(private val activity: Activity, private val media: MediaBridge) {
    private val resolver get() = activity.contentResolver
    // Only documents created by this bridge may be opened for writing. Existing
    // user documents are never truncated, even through the native command API.
    private val unwrittenDocuments = ConcurrentHashMap.newKeySet<String>()

    fun pickerIntent(tree: Boolean): Intent = (if (tree) {
        Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
    } else {
        Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
    }).apply {
        putExtra(Intent.EXTRA_LOCAL_ONLY, true)
        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
            Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION)
        if (tree) addFlags(Intent.FLAG_GRANT_PREFIX_URI_PERMISSION)
    }

    fun pickerResult(data: Intent?, tree: Boolean, signal: CancellationSignal): JSObject {
        val returned = linkedSetOf<Uri>()
        data?.data?.let { returned.add(it) }
        data?.clipData?.let { clip ->
            if (clip.itemCount > 2000) {
                throw StorageFailure("Pilih maksimal 2.000 dokumen sekaligus.", "E_ARGUMENT")
            }
            for (index in 0 until clip.itemCount) returned.add(clip.getItemAt(index).uri)
        }
        if (returned.isEmpty() || (tree && returned.size != 1)) {
            throw StorageFailure("Pemilih tidak mengembalikan dokumen yang valid.", "E_PICKER")
        }
        // Validate every provider first. EXTRA_LOCAL_ONLY is a hint, not a security boundary.
        returned.forEach {
            localUri(it.toString())
            if (tree && !DocumentsContract.isTreeUri(it)) {
                throw StorageFailure("Pilih folder lokal yang dapat diberi izin.", "E_TREE")
            }
        }
        val flags = data?.flags ?: 0
        val offered = flags and (Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION)
        val persistable = flags and Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION != 0
        for (uri in returned) {
            signal.throwIfCanceled()
            if (persistable && offered and Intent.FLAG_GRANT_READ_URI_PERMISSION != 0) {
                resolver.takePersistableUriPermission(uri, offered)
            }
            // Temporary grants are deliberately not accepted by the Rust FD/read contract.
            requirePersistedRead(uri)
        }
        return json("uris" to JSONArray(returned.map { it.toString() }), "tree" to tree)
    }

    fun readableUri(value: String): Uri = localUri(value).also(::requirePersistedRead)

    fun requireIdentity(value: String, treeValue: String): Uri {
        val uri = readableUri(value)
        val tree = readableUri(treeValue)
        val sameGrant = uri.authority == tree.authority &&
            if (DocumentsContract.isTreeUri(tree)) {
                DocumentsContract.isTreeUri(uri) &&
                    DocumentsContract.getTreeDocumentId(uri) == DocumentsContract.getTreeDocumentId(tree)
            } else {
                uri == tree
            }
        if (!sameGrant) throw StorageFailure("Identitas dokumen tidak cocok dengan izin sumber.", "E_SAF_GRANT")
        if (uri.authority == EXTERNAL_STORAGE && DocumentsContract.isTreeUri(uri) &&
            DocumentsContract.isDocumentUri(activity, uri)
        ) {
            val root = DocumentsContract.buildDocumentUriUsingTree(uri, DocumentsContract.getTreeDocumentId(uri))
            if (DocumentsContract.getDocumentId(uri) != DocumentsContract.getTreeDocumentId(uri) &&
                !DocumentsContract.isChildDocument(resolver, root, uri)
            ) {
                throw StorageFailure("Dokumen berada di luar izin sumber.", "E_SAF_GRANT")
            }
        }
        return uri
    }

    private fun localUri(value: String): Uri {
        val uri = Uri.parse(value)
        if (uri.scheme != ContentResolver.SCHEME_CONTENT || uri.authority !in LOCAL_AUTHORITIES ||
            uri.query != null || uri.fragment != null
        ) {
            throw StorageFailure("Hanya penyedia dokumen penyimpanan lokal yang didukung; cloud tidak diakses.", "E_LOCAL_ONLY")
        }
        if (!DocumentsContract.isTreeUri(uri) && !DocumentsContract.isDocumentUri(activity, uri)) {
            throw StorageFailure("URI dokumen tidak valid.", "E_URI")
        }
        return uri
    }

    private fun requirePersistedRead(uri: Uri) {
        val persisted = resolver.persistedUriPermissions.any { grant ->
            grant.isReadPermission && grant.uri.authority == uri.authority &&
                (grant.uri == uri ||
                    (DocumentsContract.isTreeUri(grant.uri) && DocumentsContract.isTreeUri(uri) &&
                        DocumentsContract.getTreeDocumentId(grant.uri) == DocumentsContract.getTreeDocumentId(uri)))
        }
        val granted = activity.checkUriPermission(
            uri, Process.myPid(), Process.myUid(), Intent.FLAG_GRANT_READ_URI_PERMISSION,
        ) == PackageManager.PERMISSION_GRANTED
        if (!persisted || !granted) {
            throw StorageFailure("Izin baca permanen tidak tersedia. Pilih ulang dokumen atau folder lokal.", "E_SAF_GRANT")
        }
    }

    private fun documentUri(uri: Uri): Uri =
        if (DocumentsContract.isDocumentUri(activity, uri)) uri
        else DocumentsContract.buildDocumentUriUsingTree(uri, DocumentsContract.getTreeDocumentId(uri))

    private fun writableDocument(value: String): Uri {
        val source = readableUri(value)
        if (source.authority != EXTERNAL_STORAGE || !DocumentsContract.isTreeUri(source)) {
            throw StorageFailure("Perubahan aman hanya didukung pada folder penyimpanan lokal, bukan Downloads atau cloud.", "E_UNSUPPORTED")
        }
        val uri = documentUri(source)
        val treeId = DocumentsContract.getTreeDocumentId(uri)
        val persisted = resolver.persistedUriPermissions.any { grant ->
            grant.isReadPermission && grant.isWritePermission &&
                grant.uri.authority == EXTERNAL_STORAGE && DocumentsContract.isTreeUri(grant.uri) &&
                DocumentsContract.getTreeDocumentId(grant.uri) == treeId
        }
        val granted = activity.checkUriPermission(
            uri, Process.myPid(), Process.myUid(), Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
        ) == PackageManager.PERMISSION_GRANTED
        val root = DocumentsContract.buildDocumentUriUsingTree(uri, treeId)
        if (!persisted || !granted ||
            (DocumentsContract.getDocumentId(uri) != treeId && !DocumentsContract.isChildDocument(resolver, root, uri))
        ) {
            throw StorageFailure("Dokumen berada di luar izin folder baca/tulis permanen.", "E_SAF_GRANT")
        }
        return uri
    }

    private fun metadata(uri: Uri, signal: CancellationSignal): JSObject? {
        resolver.query(uri, PROJECTION, null, signal)?.use { cursor ->
            if (!cursor.moveToFirst()) return null
            val columns = DocumentColumns(cursor)
            val result = entry(cursor, columns, uri, "")
            result.put("exists", true)
            if (uri.authority == EXTERNAL_STORAGE && DocumentsContract.isTreeUri(uri)) {
                val path = DocumentsContract.findDocumentPath(resolver, uri)?.path
                if (path != null && path.size >= 2) {
                    val parent = DocumentsContract.buildDocumentUriUsingTree(uri, path[path.size - 2])
                    // Only report a parent that is itself inside the persisted grant.
                    runCatching { readableUri(parent.toString()) }.getOrNull()?.let {
                        result.put("parent_uri", it.toString())
                    }
                }
            }
            return result
        }
        throw StorageFailure("Metadata dokumen tidak dapat dibaca.", "E_QUERY")
    }

    fun inspect(value: String, signal: CancellationSignal): JSObject {
        val uri = documentUri(readableUri(value))
        return try {
            metadata(uri, signal) ?: json("uri" to uri.toString(), "exists" to false)
        } catch (_: java.io.FileNotFoundException) {
            json("uri" to uri.toString(), "exists" to false)
        }
    }

    private fun requireDirectory(uri: Uri, signal: CancellationSignal): JSObject {
        val info = metadata(uri, signal)
            ?: throw StorageFailure("Folder tidak ditemukan.", "E_NOT_FOUND")
        if (info.getString("mime_type") != DocumentsContract.Document.MIME_TYPE_DIR ||
            info.getLong("flags") and DocumentsContract.Document.FLAG_DIR_SUPPORTS_CREATE.toLong() == 0L
        ) {
            throw StorageFailure("Penyedia tidak mendukung folder tujuan yang dapat ditulis.", "E_UNSUPPORTED")
        }
        return info
    }

    private fun requireName(name: String) {
        if (name.isBlank() || name == "." || name == ".." ||
            name.any { it == '/' || it == '\\' || it == '\u0000' } || name.length > 200
        ) {
            throw StorageFailure("Nama dokumen tidak valid.", "E_ARGUMENT")
        }
    }

    private fun requireVacant(parent: Uri, name: String, signal: CancellationSignal) {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(parent, DocumentsContract.getDocumentId(parent))
        resolver.query(children, arrayOf(DocumentsContract.Document.COLUMN_DISPLAY_NAME), null, signal)?.use { cursor ->
            while (cursor.moveToNext()) {
                signal.throwIfCanceled()
                if (cursor.getString(0).equals(name, ignoreCase = true)) {
                    throw StorageFailure("Nama tujuan sudah ada; tidak ada dokumen yang ditimpa.", "E_EXISTS")
                }
            }
            return
        }
        throw StorageFailure("Isi folder tujuan tidak dapat diperiksa.", "E_QUERY")
    }

    private fun requireImmediateChild(parent: Uri, child: Uri, signal: CancellationSignal) {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(parent, DocumentsContract.getDocumentId(parent))
        resolver.query(children, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID), null, signal)?.use { cursor ->
            val childId = DocumentsContract.getDocumentId(child)
            while (cursor.moveToNext()) {
                signal.throwIfCanceled()
                if (cursor.getString(0) == childId) return
            }
            throw StorageFailure("Identitas folder asal tidak cocok dengan dokumen.", "E_SNAPSHOT")
        }
        throw StorageFailure("Isi folder asal tidak dapat diperiksa.", "E_QUERY")
    }

    /** Unfiltered provider listing: hidden children count and query failure is unknown. */
    private fun requireEmptyDirectory(uri: Uri, signal: CancellationSignal) {
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(uri, DocumentsContract.getDocumentId(uri))
        resolver.query(children, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID), null, signal)?.use { cursor ->
            signal.throwIfCanceled()
            if (cursor.moveToFirst()) {
                throw StorageFailure("Folder tidak kosong, termasuk isi tersembunyi.", "E_NOT_EMPTY")
            }
            return
        }
        throw StorageFailure("Isi folder tidak dapat dibuktikan kosong.", "E_QUERY")
    }

    fun create(parentValue: String, name: String, mime: String, signal: CancellationSignal): JSObject =
        synchronized(MUTATION_LOCK) {
            requireName(name)
            if (mime.isBlank()) throw StorageFailure("Jenis dokumen harus diisi.", "E_ARGUMENT")
            val parent = writableDocument(parentValue)
            requireDirectory(parent, signal)
            requireVacant(parent, name, signal)
            signal.throwIfCanceled()
            val created = DocumentsContract.createDocument(resolver, parent, mime, name)
                ?: throw StorageFailure("Penyedia tidak membuat dokumen.", "E_CREATE")
            val uri = writableDocument(created.toString())
            val info = metadata(uri, CancellationSignal())
                ?: throw StorageFailure("Hasil pembuatan dokumen tidak dapat diverifikasi.", "E_UNKNOWN")
            if (info.getString("display_name") != name ||
                info.getString("mime_type") != mime
            ) {
                throw StorageFailure("Identitas hasil pembuatan berbeda dari tujuan jurnal.", "E_UNKNOWN")
            }
            requireImmediateChild(parent, uri, CancellationSignal())
            if (mime != DocumentsContract.Document.MIME_TYPE_DIR) unwrittenDocuments.add(uri.toString())
            json("uri" to uri.toString(), "display_name" to info.getString("display_name"))
        }

    fun openWrite(value: String, signal: CancellationSignal): ParcelFileDescriptor =
        synchronized(MUTATION_LOCK) {
            val uri = writableDocument(value)
            val info = metadata(uri, signal)
                ?: throw StorageFailure("Dokumen tidak ditemukan.", "E_NOT_FOUND")
            if (!unwrittenDocuments.contains(uri.toString()) ||
                info.getString("mime_type") == DocumentsContract.Document.MIME_TYPE_DIR ||
                info.getLong("size") != 0L ||
                info.getLong("flags") and DocumentsContract.Document.FLAG_SUPPORTS_WRITE.toLong() == 0L
            ) {
                throw StorageFailure("Penulisan hanya diizinkan sekali pada dokumen kosong yang baru dibuat Tidyr.", "E_WRITE_PROTECTED")
            }
            signal.throwIfCanceled()
            val descriptor = resolver.openFileDescriptor(uri, "w", signal)
                ?: throw StorageFailure("Dokumen tidak dapat dibuka untuk ditulis.", "E_OPEN")
            unwrittenDocuments.remove(uri.toString())
            descriptor
        }

    fun move(value: String, sourceParentValue: String, targetParentValue: String, signal: CancellationSignal): JSObject =
        synchronized(MUTATION_LOCK) {
            val uri = writableDocument(value)
            val sourceParent = writableDocument(sourceParentValue)
            val targetParent = writableDocument(targetParentValue)
            val ids = listOf(uri, sourceParent, targetParent).map { DocumentsContract.getDocumentId(it) }
            if (ids[0] == DocumentsContract.getTreeDocumentId(uri) ||
                ids.any { !it.contains(':') } || ids.map { it.substringBefore(':') }.distinct().size != 1 ||
                ids[1] == ids[2]
            ) {
                throw StorageFailure("Pemindahan memerlukan folder berbeda pada volume lokal yang sama.", "E_UNSUPPORTED")
            }
            val info = metadata(uri, signal)
                ?: throw StorageFailure("Dokumen tidak ditemukan.", "E_NOT_FOUND")
            val directory = info.getString("mime_type") == DocumentsContract.Document.MIME_TYPE_DIR
            if (info.getLong("flags") and DocumentsContract.Document.FLAG_SUPPORTS_MOVE.toLong() == 0L
            ) {
                throw StorageFailure("Penyedia tidak mendukung pemindahan dokumen yang dapat dipulihkan.", "E_UNSUPPORTED")
            }
            requireDirectory(sourceParent, signal)
            requireDirectory(targetParent, signal)
            requireImmediateChild(sourceParent, uri, signal)
            requireVacant(targetParent, info.getString("display_name"), signal)
            if (directory) requireEmptyDirectory(uri, signal)
            signal.throwIfCanceled()
            // ExternalStorageProvider refuses an existing target atomically. There
            // is deliberately no copy/delete fallback or rename-overwrite path.
            val moved = DocumentsContract.moveDocument(resolver, uri, sourceParent, targetParent)
                ?: throw StorageFailure("Hasil pemindahan tidak diketahui; periksa jurnal sebelum mencoba lagi.", "E_UNKNOWN")
            val actual = writableDocument(moved.toString())
            val result = metadata(actual, CancellationSignal())
                ?: throw StorageFailure("Hasil pemindahan tidak dapat diverifikasi; periksa jurnal.", "E_UNKNOWN")
            if (result.getString("display_name") != info.getString("display_name")) {
                throw StorageFailure("Nama hasil pemindahan berbeda dari tujuan jurnal.", "E_UNKNOWN")
            }
            requireImmediateChild(targetParent, actual, CancellationSignal())
            if (directory) requireEmptyDirectory(actual, CancellationSignal())
            json("uri" to actual.toString(), "display_name" to result.getString("display_name"))
        }

    fun rename(value: String, parentValue: String, name: String, signal: CancellationSignal): JSObject =
        synchronized(MUTATION_LOCK) {
            requireName(name)
            val uri = writableDocument(value)
            val parent = writableDocument(parentValue)
            val sourceId = DocumentsContract.getDocumentId(uri)
            val parentId = DocumentsContract.getDocumentId(parent)
            if (!sourceId.contains(':') || !parentId.contains(':') ||
                sourceId.substringBefore(':') != parentId.substringBefore(':')
            ) {
                throw StorageFailure("Penggantian nama memerlukan induk pada volume lokal yang sama.", "E_UNSUPPORTED")
            }
            val info = metadata(uri, signal)
                ?: throw StorageFailure("Dokumen tidak ditemukan.", "E_NOT_FOUND")
            if (info.getString("mime_type") == DocumentsContract.Document.MIME_TYPE_DIR ||
                info.getLong("flags") and DocumentsContract.Document.FLAG_SUPPORTS_RENAME.toLong() == 0L
            ) {
                throw StorageFailure("Penyedia tidak mendukung penggantian nama dokumen.", "E_UNSUPPORTED")
            }
            requireDirectory(parent, signal)
            requireImmediateChild(parent, uri, signal)
            requireVacant(parent, name, signal)
            signal.throwIfCanceled()
            // Never move, overwrite, or copy/delete as a rename fallback.
            val renamed = DocumentsContract.renameDocument(resolver, uri, name)
                ?: throw StorageFailure("Hasil penggantian nama tidak diketahui; periksa jurnal.", "E_UNKNOWN")
            val actual = writableDocument(renamed.toString())
            val result = metadata(actual, CancellationSignal())
                ?: throw StorageFailure("Hasil penggantian nama tidak dapat diverifikasi.", "E_UNKNOWN")
            if (result.getString("display_name") != name) {
                throw StorageFailure("Nama hasil berbeda dari tujuan jurnal.", "E_UNKNOWN")
            }
            requireImmediateChild(parent, actual, CancellationSignal())
            json("uri" to actual.toString(), "display_name" to result.getString("display_name"))
        }

    /** Called only by Rust after journal retention and full-content verification. */
    fun deleteQuarantined(value: String, rootValue: String, signal: CancellationSignal): JSObject =
        synchronized(MUTATION_LOCK) {
            val uri = writableDocument(value)
            val info = metadata(uri, signal)
                ?: throw StorageFailure("Dokumen karantina tidak ditemukan.", "E_NOT_FOUND")
            val directory = info.getString("mime_type") == DocumentsContract.Document.MIME_TYPE_DIR
            if (info.getLong("flags") and DocumentsContract.Document.FLAG_SUPPORTS_DELETE.toLong() == 0L
            ) {
                throw StorageFailure("Dokumen tanpa dukungan hapus tidak diizinkan.", "E_UNSUPPORTED")
            }
            val path = DocumentsContract.findDocumentPath(resolver, uri)?.path
                ?: throw StorageFailure("Lokasi karantina tidak dapat dibuktikan.", "E_UNSUPPORTED")
            // The file must be directly below a per-session quarantine directory.
            if (path.size < 4) throw StorageFailure("Dokumen bukan item karantina Tidyr.", "E_PROTECTED")
            val root = writableDocument(rootValue)
            if (DocumentsContract.getDocumentId(root) != path[path.size - 2]) {
                throw StorageFailure("Folder karantina berbeda dari identitas jurnal.", "E_PROTECTED")
            }
            requireImmediateChild(root, uri, signal)
            val quarantine = DocumentsContract.buildDocumentUriUsingTree(uri, path[path.size - 3])
            val quarantineInfo = metadata(quarantine, signal)
            if (quarantineInfo?.getString("display_name") != ".Tidyr-quarantine" ||
                quarantineInfo.getString("mime_type") != DocumentsContract.Document.MIME_TYPE_DIR
            ) {
                throw StorageFailure("Dokumen bukan item karantina Tidyr.", "E_PROTECTED")
            }
            if (directory) requireEmptyDirectory(uri, signal)
            signal.throwIfCanceled()
            if (!DocumentsContract.deleteDocument(resolver, uri)) {
                throw StorageFailure("Penyedia menolak penghapusan item karantina.", "E_DELETE")
            }
            json("deleted" to true)
        }

    fun query(value: String, offset: Int, limit: Int, signal: CancellationSignal): JSObject {
        val source = readableUri(value)
        val document = if (DocumentsContract.isDocumentUri(activity, source)) {
            source
        } else {
            DocumentsContract.buildDocumentUriUsingTree(source, DocumentsContract.getTreeDocumentId(source))
        }
        val metadata = resolver.query(document, PROJECTION, null, signal)
            ?: throw StorageFailure("Penyedia dokumen tidak mengembalikan metadata.", "E_QUERY")
        val directoryName: String
        metadata.use {
            if (!it.moveToFirst()) throw StorageFailure("Dokumen tidak ditemukan.", "E_NOT_FOUND")
            val columns = DocumentColumns(it)
            if (it.getString(columns.mime) != DocumentsContract.Document.MIME_TYPE_DIR) {
                val items = JSONArray()
                if (offset == 0) items.put(entry(it, columns, document, ""))
                return page(items, null, media.access().json())
            }
            directoryName = it.getString(columns.name).orEmpty()
        }
        if (!DocumentsContract.isTreeUri(source)) {
            throw StorageFailure("Gunakan pilihan folder untuk membaca isi direktori.", "E_TREE")
        }
        val children = DocumentsContract.buildChildDocumentsUriUsingTree(
            source, DocumentsContract.getDocumentId(document),
        )
        val args = Bundle().apply {
            putStringArray(ContentResolver.QUERY_ARG_SORT_COLUMNS, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID))
            putInt(ContentResolver.QUERY_ARG_SORT_DIRECTION, ContentResolver.QUERY_SORT_DIRECTION_ASCENDING)
            putInt(ContentResolver.QUERY_ARG_OFFSET, offset)
            putInt(ContentResolver.QUERY_ARG_LIMIT, limit + 1)
        }
        var cursor = resolver.query(children, PROJECTION, args, signal)
            ?: throw StorageFailure("Isi folder tidak dapat dibaca.", "E_QUERY")
        val honored = cursor.extras.getStringArray(ContentResolver.EXTRA_HONORED_ARGS).orEmpty()
        val offsetHonored = honored.contains(ContentResolver.QUERY_ARG_OFFSET)
        if (offset > 0 && !offsetHonored) {
            // Local DocumentsProviders need not implement paging. Reopen without a limit so
            // an ignored offset cannot produce the first page repeatedly. Retain only one page.
            cursor.close()
            args.remove(ContentResolver.QUERY_ARG_OFFSET)
            args.remove(ContentResolver.QUERY_ARG_LIMIT)
            cursor = resolver.query(children, PROJECTION, args, signal)
                ?: throw StorageFailure("Isi folder tidak dapat dibaca.", "E_QUERY")
        }
        cursor.use {
            signal.throwIfCanceled()
            if (offset > 0 && !offsetHonored && !it.moveToPosition(offset - 1)) {
                return page(JSONArray(), null, media.access().json())
            }
            val items = JSONArray()
            val columns = DocumentColumns(it)
            while (items.length() < limit && it.moveToNext()) {
                signal.throwIfCanceled()
                val child = DocumentsContract.buildDocumentUriUsingTree(source, it.getString(columns.id))
                val item = entry(it, columns, child, "$directoryName/")
                item.put("parent_uri", document.toString())
                items.put(item)
            }
            signal.throwIfCanceled()
            val next = if (it.moveToNext()) offset + items.length() else null
            return page(items, next, media.access().json())
        }
    }

    private fun entry(cursor: Cursor, columns: DocumentColumns, uri: Uri, parent: String): JSObject = json(
        "uri" to uri.toString(),
        "document_id" to cursor.getString(columns.id),
        "flags" to cursor.getLong(columns.flags),
        "media_id" to 0L,
        "display_name" to cursor.getString(columns.name).orEmpty(),
        // Logical display metadata only, never a filesystem path or access check.
        "relative_path" to parent,
        "size" to if (cursor.getString(columns.mime) == DocumentsContract.Document.MIME_TYPE_DIR) {
            0L
        } else {
            cursor.requiredMetadataLong(columns.size)
        },
        "mtime" to cursor.requiredMetadataLong(columns.mtime).div(1000L),
        "mime_type" to cursor.getString(columns.mime).orEmpty(),
        "favorite" to null,
        "generation" to null,
    )

    private class DocumentColumns(cursor: Cursor) {
        val id = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
        val name = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DISPLAY_NAME)
        val size = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_SIZE)
        val mtime = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_LAST_MODIFIED)
        val mime = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_MIME_TYPE)
        val flags = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_FLAGS)
    }

    companion object {
        private const val EXTERNAL_STORAGE = "com.android.externalstorage.documents"
        private val MUTATION_LOCK = Any()
        private val LOCAL_AUTHORITIES = setOf(
            "com.android.externalstorage.documents", "com.android.providers.downloads.documents",
        )
        private val PROJECTION = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID, DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_SIZE, DocumentsContract.Document.COLUMN_LAST_MODIFIED,
            DocumentsContract.Document.COLUMN_MIME_TYPE, DocumentsContract.Document.COLUMN_FLAGS,
        )
    }
}
