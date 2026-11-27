//! Exercise real filesystem I/O through the same backend contract as callers.
use std::io::{self, Read, Write};

use tidyr_core::backend::{
    copy_stream, BackendDestination, EntryKind, FileBackend, FsBackend, ListingRoot,
    MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::scan::CancelFlag;
use tidyr_core::source::{ContentReader, SourceId};

fn path(path: &std::path::Path) -> SourceId {
    SourceId::Path {
        path: path.to_owned(),
    }
}

#[test]
fn backend_copy_move_and_restore_preserve_bytes_without_overwriting() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("original.txt");
    let copied = fixture.path().join("copy.txt");
    std::fs::write(&source, b"important payload").unwrap();
    let root = path(fixture.path());
    let source_id = path(&source);
    let copy_target = BackendDestination {
        parent: root.clone(),
        name: "copy.txt".into(),
    };
    let cancel = CancelFlag::new();
    let copied_id = FsBackend.copy(&source_id, &copy_target, &cancel).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), b"important payload");
    assert_eq!(std::fs::read(&copied).unwrap(), b"important payload");
    let mut stream = FsBackend.open_read(&copied_id).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"important payload");
    drop(stream);

    std::fs::write(&copied, b"existing occupant").unwrap();
    assert_eq!(
        FsBackend
            .copy(&source_id, &copy_target, &cancel)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(&copied).unwrap(), b"existing occupant");
    assert_eq!(std::fs::read(&source).unwrap(), b"important payload");

    let quarantine = BackendDestination {
        parent: root.clone(),
        name: "quarantined.txt".into(),
    };
    let sources = [MutationSource {
        id: &source_id,
        parent: Some(&root),
    }];
    let receipt = FsBackend
        .quarantine(&sources, QuarantineTarget::Managed(&quarantine), &cancel)
        .unwrap();
    let QuarantineReceipt::Moved(quarantined_id) = receipt else {
        panic!("filesystem moves must return a concrete identity")
    };
    assert!(!source.exists());
    let restore = BackendDestination {
        parent: root.clone(),
        name: "original.txt".into(),
    };
    let stored = [MutationSource {
        id: &quarantined_id,
        parent: Some(&root),
    }];
    FsBackend
        .restore(&stored, QuarantineTarget::Managed(&restore), &cancel)
        .unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), b"important payload");
    assert!(!fixture.path().join("quarantined.txt").exists());
}

#[test]
fn cancelled_copy_does_not_create_or_remove_user_files() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("original.txt");
    std::fs::write(&source, b"untouched").unwrap();
    let root = path(fixture.path());
    let target = BackendDestination {
        parent: root,
        name: "copy.txt".into(),
    };
    let cancel = CancelFlag::new();
    cancel.cancel();
    assert_eq!(
        FsBackend
            .copy(&path(&source), &target, &cancel)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"untouched");
    assert!(!fixture.path().join("copy.txt").exists());
}

#[test]
fn lazy_listing_preserves_symlink_identity_and_rejects_uri_paths() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("data.txt"), b"payload").unwrap();
    std::fs::create_dir(fixture.path().join("nested")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("data.txt", fixture.path().join("alias")).unwrap();
    let root = path(fixture.path());
    let cancel = CancelFlag::new();
    let entries = FsBackend
        .list(ListingRoot::Directory(&root), &cancel)
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    let data = entries
        .iter()
        .find(|entry| entry.file.path.ends_with("data.txt"))
        .unwrap();
    assert_eq!(data.kind, EntryKind::File);
    assert_eq!(data.file.size, 7);
    assert_eq!(data.parent, Some(root.clone()));
    assert!(entries
        .iter()
        .any(|entry| entry.kind == EntryKind::Directory));
    #[cfg(unix)]
    assert_eq!(
        entries
            .iter()
            .find(|entry| entry.file.path.ends_with("alias"))
            .unwrap()
            .kind,
        EntryKind::Symlink
    );
    let uri = SourceId::Saf {
        uri: "content://local/document/1".into(),
        tree_uri: "content://local/tree/1".into(),
    };
    assert_eq!(
        FsBackend.metadata(&uri).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(FsBackend
        .list(ListingRoot::Directory(&uri), &cancel)
        .is_err());
    assert_eq!(
        FsBackend
            .quarantine(&[], QuarantineTarget::SystemTrash, &cancel)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
}

#[test]
fn backend_purge_cannot_remove_an_item_outside_its_recorded_store() {
    let fixture = tempfile::tempdir().unwrap();
    let quarantine = fixture.path().join("quarantine");
    std::fs::create_dir(&quarantine).unwrap();
    let outside = fixture.path().join("keep.txt");
    std::fs::write(&outside, b"keep").unwrap();
    assert!(FsBackend
        .purge(&path(&outside), &path(&quarantine), &CancelFlag::new())
        .is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
}

#[test]
fn stream_copy_handles_short_reads_and_short_writes() {
    struct ShortReader<'a>(&'a [u8]);
    impl Read for ShortReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let length = buf.len().min(self.0.len()).min(3);
            buf[..length].copy_from_slice(&self.0[..length]);
            self.0 = &self.0[length..];
            Ok(length)
        }
    }
    struct ShortWriter(Vec<u8>);
    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let length = bytes.len().min(2);
            self.0.extend_from_slice(&bytes[..length]);
            Ok(length)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let bytes = b"short chunks must not lose data";
    let mut writer = ShortWriter(Vec::new());
    let (size, hash) =
        copy_stream(&mut ShortReader(bytes), &mut writer, &CancelFlag::new()).unwrap();
    assert_eq!(writer.0, bytes);
    assert_eq!(size, bytes.len() as u64);
    assert_eq!(hash, blake3::hash(bytes).to_hex().to_string());
}
