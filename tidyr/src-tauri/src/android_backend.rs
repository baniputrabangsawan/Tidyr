//! Android storage I/O. Core plans and journals remain the mutation authority.

use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::FromRawFd;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;
use tauri::AppHandle;
use tauri_plugin_storage_android::StorageExt;
use tidyr_core::backend::{
    copy_stream, BackendCapabilities, BackendDestination, BackendEntry, EntryKind, FileBackend,
    ListingRoot, MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::dedupe;
use tidyr_core::mobile::MediaState;
use tidyr_core::scan::{CancelFlag, FileEntry};
use tidyr_core::source::{ContentReader, ReadSeek, SourceId};

const PAGE_SIZE: usize = 200;
const TRASH_BATCH: usize = 2000;
const DIRECTORY_MIME: &str = "vnd.android.document/directory";
const FLAG_WRITE: u64 = 2;
const FLAG_CREATE: u64 = 8;
const FLAG_RENAME: u64 = 64;
const FLAG_MOVE: u64 = 256;

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct Access {
    pub(crate) images: bool,
    pub(crate) videos: bool,
    pub(crate) partial: bool,
}

#[derive(Deserialize)]
struct NativeEntry {
    uri: String,
    #[serde(default)]
    media_id: i64,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    relative_path: String,
    size: Option<u64>,
    mtime: Option<i64>,
    #[serde(default)]
    mime_type: String,
    #[serde(default)]
    flags: u64,
    parent_uri: Option<String>,
    favorite: Option<bool>,
    generation: Option<i64>,
    provider_version: Option<String>,
    exists: Option<bool>,
    state: Option<String>,
}

impl NativeEntry {
    fn into_entry(self, source: SourceId) -> io::Result<BackendEntry> {
        if self.exists == Some(false) || self.state.as_deref() == Some("missing") {
            return Err(io::Error::new(io::ErrorKind::NotFound, "source is missing"));
        }
        if self.state.as_deref() == Some("inaccessible") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source is inaccessible",
            ));
        }
        if uri(&source)? != self.uri {
            return Err(invalid("provider returned a different source identity"));
        }
        if let SourceId::MediaStore { media_id, .. } = &source {
            if *media_id != self.media_id {
                return Err(invalid("MediaStore row identity changed"));
            }
        }
        if self.display_name.is_empty()
            || self.display_name.contains(['/', '\0'])
            || self.mime_type.is_empty()
        {
            return Err(invalid("provider returned incomplete display metadata"));
        }
        let kind = if self.mime_type == DIRECTORY_MIME {
            EntryKind::Directory
        } else {
            EntryKind::File
        };
        let parent = match &source {
            SourceId::Saf { tree_uri, .. } => self.parent_uri.map(|uri| SourceId::Saf {
                uri,
                tree_uri: tree_uri.clone(),
            }),
            _ => None,
        };
        let readonly = matches!(source, SourceId::Saf { .. }) && self.flags & FLAG_WRITE == 0;
        Ok(BackendEntry {
            source,
            file: FileEntry {
                // Logical display context only. No Android I/O uses this path.
                path: PathBuf::from(&self.relative_path).join(&self.display_name),
                size: self
                    .size
                    .ok_or_else(|| invalid("provider omitted source size"))?,
                mtime: self
                    .mtime
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| invalid("provider omitted modification time"))?,
                is_readonly: readonly,
                file_id: None,
            },
            kind,
            parent,
            hidden: self.display_name.starts_with('.'),
            mime_type: self.mime_type,
            flags: self.flags,
            created_at: None,
            relative_path: self.relative_path,
            favorite: self.favorite,
            generation: self.generation,
            provider_version: self.provider_version,
        })
    }
}

#[derive(Deserialize)]
struct Page {
    items: Vec<NativeEntry>,
    next_offset: Option<u64>,
}

#[derive(Deserialize)]
struct Identity {
    uri: String,
}

#[derive(Deserialize)]
struct Descriptor {
    fd: i32,
}

#[derive(Clone)]
pub(crate) struct SafBackend(pub(crate) AppHandle);

impl SafBackend {
    fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        args: serde_json::Value,
    ) -> io::Result<T> {
        self.0
            .storage_android()
            .call(method, args)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    pub(crate) fn device_profile(&self) -> io::Result<tidyr_core::device::DeviceProfile> {
        self.call("deviceProfile", json!({}))
    }

    pub(crate) fn access(&self, request: bool) -> io::Result<Access> {
        self.call(
            if request {
                "requestAccess"
            } else {
                "permissions"
            },
            json!({}),
        )
    }

    pub(crate) fn cancel_reads(&self) -> io::Result<()> {
        self.call::<serde_json::Value>("cancelReads", json!({}))?;
        Ok(())
    }

    pub(crate) fn pick_documents(&self, tree: bool) -> io::Result<serde_json::Value> {
        self.call("pickDocuments", json!({"tree":tree}))
    }

    pub(crate) fn inspect_media<'a>(
        &self,
        sources: impl IntoIterator<Item = &'a SourceId>,
    ) -> io::Result<Vec<MediaState>> {
        #[derive(Deserialize)]
        struct States {
            items: Vec<MediaState>,
        }
        let mut states = Vec::new();
        let mut uris = Vec::with_capacity(PAGE_SIZE);
        let mut ids = Vec::with_capacity(PAGE_SIZE);
        for source in sources {
            let SourceId::MediaStore { uri, media_id } = source else {
                return Err(unsupported(
                    "MediaStore inspection requires media identities",
                ));
            };
            uris.push(uri);
            ids.push(media_id);
            if uris.len() == PAGE_SIZE {
                let result: States =
                    self.call("inspectMedia", json!({"uris":uris,"mediaIds":ids}))?;
                states.extend(result.items);
                uris.clear();
                ids.clear();
            }
        }
        if !uris.is_empty() {
            let result: States = self.call("inspectMedia", json!({"uris":uris,"mediaIds":ids}))?;
            states.extend(result.items);
        }
        Ok(states)
    }

    fn file(&self, source: &SourceId) -> io::Result<File> {
        let args = match source {
            SourceId::Saf { uri, tree_uri } => json!({"uri":uri,"treeUri":tree_uri}),
            SourceId::MediaStore { uri, media_id } => json!({"uri":uri,"mediaId":media_id}),
            SourceId::Path { .. } => {
                return Err(unsupported("filesystem sources are not Android documents"))
            }
        };
        let descriptor: Descriptor = self.call("openMedia", args)?;
        adopt_descriptor(descriptor)
    }

    fn create_with_mime(
        &self,
        destination: &BackendDestination,
        mime: &str,
    ) -> io::Result<SourceId> {
        let (parent, tree) = mutable_saf_uri(&destination.parent)?;
        let created: Identity = self.call(
            "createDocument",
            json!({
                "parentUri":parent,"treeUri":tree,"name":destination.name,"mimeType":mime,
            }),
        )?;
        Ok(SourceId::Saf {
            uri: created.uri,
            tree_uri: tree.to_owned(),
        })
    }

    fn create_writer(
        &self,
        destination: &BackendDestination,
        mime: &str,
    ) -> io::Result<(SourceId, Box<dyn Write + Send>)> {
        let source = self.create_with_mime(destination, mime)?;
        let (uri, tree) = saf_uri(&source)?;
        let descriptor: Descriptor =
            self.call("openDocumentWrite", json!({"uri":uri,"treeUri":tree}))?;
        Ok((source, Box::new(adopt_descriptor(descriptor)?)))
    }

    fn system_trash(
        &self,
        sources: &[MutationSource<'_>],
        trashed: bool,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        cancelled(cancel)?;
        if sources.is_empty() || sources.len() > TRASH_BATCH {
            return Err(invalid("system Trash requires 1–2000 media items"));
        }
        let mut uris = Vec::with_capacity(sources.len());
        let mut ids = Vec::with_capacity(sources.len());
        for source in sources {
            let SourceId::MediaStore { uri, media_id } = source.id else {
                return Err(unsupported("system Trash supports only MediaStore"));
            };
            uris.push(uri);
            ids.push(media_id);
        }
        #[derive(Deserialize)]
        struct Consent {
            approved: bool,
        }
        cancelled(cancel)?;
        let consent: Consent = self.call(
            "trashMedia",
            json!({
                "uris":uris,"mediaIds":ids,"trashed":trashed,
            }),
        )?;
        // Only core reconciliation can turn this receipt into a successful mutation.
        Ok(QuarantineReceipt::Consent {
            approved: consent.approved,
        })
    }
}

impl ContentReader for SafBackend {
    fn open_read(&self, source: &SourceId) -> io::Result<Box<dyn io::Read + Send>> {
        Ok(Box::new(self.file(source)?))
    }

    fn open_seekable(&self, source: &SourceId) -> io::Result<Option<Box<dyn ReadSeek + Send>>> {
        let mut file = self.file(source)?;
        match file.stream_position() {
            Ok(_) => Ok(Some(Box::new(file))),
            Err(error) if error.raw_os_error() == Some(29) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(crate) struct Entries<'a> {
    backend: &'a SafBackend,
    root: ListingRoot<'a>,
    cancel: &'a CancelFlag,
    pending: std::vec::IntoIter<NativeEntry>,
    next_offset: Option<u64>,
}

impl Iterator for Entries<'_> {
    type Item = io::Result<BackendEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.pending.len() == 0 && self.next_offset.is_none() {
                return None;
            }
            if let Err(error) = cancelled(self.cancel) {
                self.next_offset = None;
                self.pending = Vec::new().into_iter();
                return Some(Err(error));
            }
            if let Some(row) = self.pending.next() {
                let source = match self.root {
                    ListingRoot::MediaStore => SourceId::MediaStore {
                        uri: row.uri.clone(),
                        media_id: row.media_id,
                    },
                    ListingRoot::Directory(SourceId::Saf { tree_uri, .. }) => SourceId::Saf {
                        uri: row.uri.clone(),
                        tree_uri: tree_uri.clone(),
                    },
                    ListingRoot::Directory(_) => {
                        return Some(Err(unsupported("not an Android directory")))
                    }
                };
                return Some(row.into_entry(source));
            }
            let offset = self.next_offset.take()?;
            let page: io::Result<Page> = match self.root {
                ListingRoot::MediaStore => self
                    .backend
                    .call("queryMedia", json!({"offset":offset,"limit":PAGE_SIZE})),
                ListingRoot::Directory(SourceId::Saf { uri, tree_uri }) => self.backend.call(
                    "queryDocuments",
                    json!({
                        "uri":uri,"treeUri":tree_uri,"offset":offset,"limit":PAGE_SIZE,
                    }),
                ),
                ListingRoot::Directory(_) => Err(unsupported("not an Android directory")),
            };
            let page = match page {
                Ok(page) => page,
                Err(error) => return Some(Err(error)),
            };
            if page.items.len() > PAGE_SIZE
                || page.next_offset.is_some_and(|next| next <= offset)
                || (page.items.is_empty() && page.next_offset.is_some())
            {
                return Some(Err(invalid("provider returned an invalid document page")));
            }
            self.next_offset = page.next_offset;
            self.pending = page.items.into_iter();
        }
    }
}

impl FileBackend for SafBackend {
    type Entries<'a> = Entries<'a>;

    fn list<'a>(
        &'a self,
        root: ListingRoot<'a>,
        cancel: &'a CancelFlag,
    ) -> io::Result<Entries<'a>> {
        cancelled(cancel)?;
        if let ListingRoot::Directory(source) = root {
            saf_uri(source)?;
            if self.metadata(source)?.kind != EntryKind::Directory {
                return Err(invalid("listing requires a directory"));
            }
        }
        Ok(Entries {
            backend: self,
            root,
            cancel,
            pending: Vec::new().into_iter(),
            next_offset: Some(0),
        })
    }

    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry> {
        let row: NativeEntry = match source {
            SourceId::Saf { uri, tree_uri } => {
                self.call("inspectDocument", json!({"uri":uri,"treeUri":tree_uri}))?
            }
            SourceId::MediaStore { uri, media_id } => {
                #[derive(Deserialize)]
                struct States {
                    items: Vec<NativeEntry>,
                }
                let mut states: States =
                    self.call("inspectMedia", json!({"uris":[uri],"mediaIds":[media_id]}))?;
                if states.items.len() != 1 {
                    return Err(invalid("provider omitted media inspection"));
                }
                states
                    .items
                    .pop()
                    .ok_or_else(|| invalid("provider omitted media inspection"))?
            }
            SourceId::Path { .. } => {
                return Err(unsupported("filesystem sources are not Android documents"))
            }
        };
        row.into_entry(source.clone())
    }

    fn capabilities(&self, entry: &BackendEntry) -> BackendCapabilities {
        match &entry.source {
            SourceId::MediaStore { .. } => BackendCapabilities {
                read: entry.kind == EntryKind::File,
                quarantine: true,
                system_trash: true,
                ..BackendCapabilities::default()
            },
            SourceId::Saf { uri, .. } => {
                let local_tree =
                    uri.starts_with("content://com.android.externalstorage.documents/tree/");
                let file = entry.kind == EntryKind::File;
                BackendCapabilities {
                    list: entry.kind == EntryKind::Directory,
                    read: file,
                    rename: local_tree && file && entry.flags & FLAG_RENAME != 0,
                    move_entry: local_tree && entry.flags & FLAG_MOVE != 0,
                    copy: file,
                    create_dir: local_tree
                        && entry.kind == EntryKind::Directory
                        && entry.flags & FLAG_CREATE != 0,
                    quarantine: local_tree && entry.flags & FLAG_MOVE != 0,
                    system_trash: false,
                }
            }
            SourceId::Path { .. } => BackendCapabilities::default(),
        }
    }

    fn create_dir(&self, destination: &BackendDestination) -> io::Result<SourceId> {
        let (parent, tree) = mutable_saf_uri(&destination.parent)?;
        let created: Identity = self.call(
            "createDirectory",
            json!({
                "parentUri":parent,"treeUri":tree,"name":destination.name,
            }),
        )?;
        Ok(SourceId::Saf {
            uri: created.uri,
            tree_uri: tree.to_owned(),
        })
    }

    fn create_file(
        &self,
        destination: &BackendDestination,
    ) -> io::Result<(SourceId, Box<dyn Write + Send>)> {
        self.create_writer(destination, "application/octet-stream")
    }

    fn rename(
        &self,
        source: MutationSource<'_>,
        name: &str,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        cancelled(cancel)?;
        let (uri, tree) = mutable_saf_uri(source.id)?;
        let parent = source
            .parent
            .ok_or_else(|| invalid("rename requires an expected source parent"))?;
        let (parent_uri, parent_tree) = mutable_saf_uri(parent)?;
        if tree != parent_tree {
            return Err(invalid("source and parent grants differ"));
        }
        let renamed: Identity = self.call(
            "renameDocument",
            json!({
                "uri":uri,"treeUri":tree,"sourceParentUri":parent_uri,"name":name,
            }),
        )?;
        Ok(SourceId::Saf {
            uri: renamed.uri,
            tree_uri: tree.to_owned(),
        })
    }

    fn move_entry(
        &self,
        source: MutationSource<'_>,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        cancelled(cancel)?;
        let (uri, tree) = mutable_saf_uri(source.id)?;
        let parent = source
            .parent
            .ok_or_else(|| invalid("move requires an expected source parent"))?;
        let (source_parent, parent_tree) = mutable_saf_uri(parent)?;
        let (target_parent, target_tree) = mutable_saf_uri(&destination.parent)?;
        if tree != parent_tree || tree != target_tree {
            return Err(invalid("move requires one persisted tree grant"));
        }
        let current = self.metadata(source.id)?;
        if current.flags & FLAG_MOVE == 0 {
            return Err(unsupported(
                "provider does not support native document moves",
            ));
        }
        if current.kind == EntryKind::Directory {
            let mut children = self.list(ListingRoot::Directory(source.id), cancel)?;
            if let Some(child) = children.next() {
                child?;
                return Err(unsupported("only empty directories may be moved"));
            }
        } else if current.kind != EntryKind::File {
            return Err(unsupported("only files and empty directories may be moved"));
        }
        if entry_name(&current)? != destination.name {
            return Err(unsupported("move cannot also rename a document"));
        }
        cancelled(cancel)?;
        let moved: Identity = self.call("moveDocument", json!({
            "uri":uri,"treeUri":tree,"sourceParentUri":source_parent,"targetParentUri":target_parent,
        }))?;
        Ok(SourceId::Saf {
            uri: moved.uri,
            tree_uri: tree.to_owned(),
        })
    }

    fn copy(
        &self,
        source: &SourceId,
        destination: &BackendDestination,
        cancel: &CancelFlag,
    ) -> io::Result<SourceId> {
        cancelled(cancel)?;
        saf_uri(source)?;
        mutable_saf_uri(&destination.parent)?;
        let before = self.metadata(source)?;
        if before.kind != EntryKind::File {
            return Err(unsupported("only regular documents can be copied"));
        }
        let mut reader = self.open_read(source)?;
        cancelled(cancel)?;
        let (created, mut writer) = self.create_writer(destination, &before.mime_type)?;
        // The caller journals creation before entering this primitive. A partial
        // destination is retained for reconciliation, never deleted speculatively.
        let (bytes, hash) = copy_stream(reader.as_mut(), writer.as_mut(), cancel)?;
        drop(writer);
        if bytes != before.file.size {
            return Err(invalid("source size changed while copying"));
        }
        let copied = self.metadata(&created)?;
        if copied.file.size != bytes
            || dedupe::full_hash_with_cancellable(self, &created, cancel)? != hash
            || self.metadata(&created)?.file != copied.file
            || dedupe::full_hash_with_cancellable(self, source, cancel)? != hash
            || !same_snapshot(&before, &self.metadata(source)?)
        {
            return Err(invalid(
                "copy readback or source freshness verification failed",
            ));
        }
        cancelled(cancel)?;
        Ok(created)
    }

    fn quarantine(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        match target {
            QuarantineTarget::SystemTrash => self.system_trash(sources, true, cancel),
            QuarantineTarget::Managed(destination) => {
                if sources.len() != 1 {
                    return Err(invalid("managed quarantine requires one journaled source"));
                }
                self.move_entry(sources[0], destination, cancel)
                    .map(QuarantineReceipt::Moved)
            }
        }
    }

    fn restore(
        &self,
        sources: &[MutationSource<'_>],
        target: QuarantineTarget<'_>,
        cancel: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        match target {
            QuarantineTarget::SystemTrash => self.system_trash(sources, false, cancel),
            QuarantineTarget::Managed(destination) => {
                if sources.len() != 1 {
                    return Err(invalid("managed restore requires one journaled source"));
                }
                self.move_entry(sources[0], destination, cancel)
                    .map(QuarantineReceipt::Moved)
            }
        }
    }

    fn purge(
        &self,
        source: &SourceId,
        quarantine_root: &SourceId,
        cancel: &CancelFlag,
    ) -> io::Result<()> {
        cancelled(cancel)?;
        let (uri, tree) = mutable_saf_uri(source)?;
        let (root, root_tree) = mutable_saf_uri(quarantine_root)?;
        if tree != root_tree {
            return Err(invalid("quarantine grant differs from source"));
        }
        #[derive(Deserialize)]
        struct Deleted {
            deleted: bool,
        }
        let result: Deleted = self.call(
            "deleteDocument",
            json!({
                "uri":uri,"treeUri":tree,"quarantineRootUri":root,
            }),
        )?;
        if !result.deleted {
            return Err(io::Error::other("provider refused quarantine deletion"));
        }
        Ok(())
    }
}

pub(crate) fn entry_name(entry: &BackendEntry) -> io::Result<&str> {
    entry
        .file
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("source display name is unavailable"))
}

fn same_snapshot(before: &BackendEntry, after: &BackendEntry) -> bool {
    before.source == after.source
        && before.file == after.file
        && before.parent == after.parent
        && before.mime_type == after.mime_type
        && before.generation == after.generation
        && before.provider_version == after.provider_version
}

fn adopt_descriptor(descriptor: Descriptor) -> io::Result<File> {
    if descriptor.fd < 0 {
        return Err(io::Error::other("invalid native descriptor"));
    }
    // Kotlin detaches only when delivering the response. This is the sole
    // owner; File::drop closes it on success, error, and cancellation alike.
    Ok(unsafe { File::from_raw_fd(descriptor.fd) })
}

fn uri(source: &SourceId) -> io::Result<&str> {
    match source {
        SourceId::Saf { uri, .. } | SourceId::MediaStore { uri, .. } => Ok(uri),
        SourceId::Path { .. } => Err(unsupported("filesystem sources are not Android documents")),
    }
}

fn saf_uri(source: &SourceId) -> io::Result<(&str, &str)> {
    match source {
        SourceId::Saf { uri, tree_uri } => Ok((uri, tree_uri)),
        _ => Err(unsupported("operation requires a SAF document")),
    }
}

fn mutable_saf_uri(source: &SourceId) -> io::Result<(&str, &str)> {
    let (uri, tree) = saf_uri(source)?;
    const LOCAL_TREE: &str = "content://com.android.externalstorage.documents/tree/";
    if !uri.starts_with(LOCAL_TREE) || !tree.starts_with(LOCAL_TREE) {
        return Err(unsupported(
            "mutations require a persisted local ExternalStorageProvider tree",
        ));
    }
    Ok((uri, tree))
}

fn cancelled(cancel: &CancelFlag) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "operation cancelled",
        ))
    } else {
        Ok(())
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}
