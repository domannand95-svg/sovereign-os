//! One-shot, thread-local failures on the real commit.pending file.
//! Test builds only. Shadows `fs` in reconcile.rs; unarmed calls reach std.
use std::cell::Cell;
use std::io::{Error, Result, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::storage) enum Fault {
    /// Three bytes reach commit.pending, then the write fails.
    ReserveWrite,
    /// Removing commit.pending fails and leaves the file intact.
    Clear,
    /// ReserveWrite, then the removal of the torn reservation fails too.
    ReserveWriteThenClear,
    /// The first reservation write fails with nothing written. Removal fails.
    ReserveNothingThenClear,
    /// Three bytes reach the file but only two are reported. Removal fails.
    ReserveUnreportedThenClear,
    /// ReserveWriteThenClear, while the sibling commit.log grows by one byte.
    ReserveLogGrownThenClear,
    /// The complete reservation is written, then its sync fails.
    ReserveSync,
    /// ReserveSync, then the removal of the complete reservation fails too.
    ReserveSyncThenClear,
    /// A file named `planted` becomes commit.pending just before creation.
    Appears,
    /// Linking the reservation to its preserved name fails.
    Preserve,
}
thread_local! { static FAULT: Cell<Option<Fault>> = const { Cell::new(None) }; }

pub(in crate::storage) fn inject(fault: Fault) {
    FAULT.with(|x| x.set(Some(fault)))
}
/// True once the armed failure has actually been delivered.
pub(in crate::storage) fn delivered() -> bool {
    FAULT.with(|x| x.get().is_none())
}
fn trip(point: Fault) -> bool {
    FAULT.with(|x| {
        let hit = x.get() == Some(point);
        if hit {
            x.set(None);
        }
        hit
    })
}
fn fail() -> Error {
    Error::other("os4-pending-injected")
}

pub(super) struct PendingFile {
    inner: std::fs::File,
    torn: bool,
    path: std::path::PathBuf,
}
impl PendingFile {
    pub(super) fn sync_all(&self) -> Result<()> {
        if trip(Fault::ReserveSync) {
            return Err(fail());
        }
        if trip(Fault::ReserveSyncThenClear) {
            inject(Fault::Clear);
            return Err(fail());
        }
        self.inner.sync_all()
    }
}
impl Write for PendingFile {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        if self.torn {
            return Err(fail());
        }
        if trip(Fault::ReserveWrite) {
            self.torn = true;
            return self.inner.write(&data[..3]);
        }
        if trip(Fault::ReserveWriteThenClear) {
            self.torn = true;
            inject(Fault::Clear);
            return self.inner.write(&data[..3]);
        }
        if trip(Fault::ReserveNothingThenClear) {
            self.torn = true;
            inject(Fault::Clear);
            return Err(fail());
        }
        if trip(Fault::ReserveUnreportedThenClear) {
            self.torn = true;
            inject(Fault::Clear);
            self.inner.write_all(&data[..3])?;
            return Ok(2);
        }
        if trip(Fault::ReserveLogGrownThenClear) {
            self.torn = true;
            inject(Fault::Clear);
            std::fs::OpenOptions::new()
                .append(true)
                .open(self.path.with_file_name("commit.log"))?
                .write_all(b"S")?;
            return self.inner.write(&data[..3]);
        }
        self.inner.write(data)
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.flush()
    }
}

pub(super) mod fs {
    use super::{fail, trip, Fault, PendingFile};
    pub(in super::super) use std::fs::{read, read_dir, rename};
    use std::io::Result;
    use std::path::Path;

    pub(in super::super) fn remove_file(path: impl AsRef<Path>) -> Result<()> {
        if trip(Fault::Clear) {
            return Err(fail());
        }
        std::fs::remove_file(path)
    }

    pub(in super::super) fn hard_link(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
        if trip(Fault::Preserve) {
            return Err(fail());
        }
        std::fs::hard_link(from, to)
    }

    pub(in super::super) struct OpenOptions(std::fs::OpenOptions);
    impl OpenOptions {
        pub(in super::super) fn new() -> Self {
            Self(std::fs::OpenOptions::new())
        }
        pub(in super::super) fn create_new(&mut self, yes: bool) -> &mut Self {
            self.0.create_new(yes);
            self
        }
        pub(in super::super) fn write(&mut self, yes: bool) -> &mut Self {
            self.0.write(yes);
            self
        }
        pub(in super::super) fn open(&self, path: impl AsRef<Path>) -> Result<PendingFile> {
            let path = path.as_ref();
            if trip(Fault::Appears) {
                std::fs::rename(path.with_file_name("planted"), path)?;
            }
            Ok(PendingFile {
                inner: self.0.open(path)?,
                torn: false,
                path: path.to_path_buf(),
            })
        }
    }
}
