//! The supervisor must protect the parent of storage_root independently.
//! Only the segment directory may be supplied by lower-trust storage.
//! The single writer appends one BLAKE3 commitment per canonical record.
use crate::{LedgerConfig, LedgerError, Lsn};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn witness(config: &LedgerConfig) -> Result<PathBuf, LedgerError> {
    // Reject roots without a stable lexical sibling or with an aliased leaf.
    if config.storage_root.is_symlink() {
        return Err(LedgerError::WriteViolation);
    }
    let mut name = config
        .storage_root
        .file_name()
        .ok_or(LedgerError::WriteViolation)?
        .to_owned();
    name.push(".trusted-history");
    let path = config.storage_root.with_file_name(name);
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(path),
        _ => Err(LedgerError::SegmentCorrupted),
    }
}

fn size(config: &LedgerConfig) -> Result<u64, LedgerError> {
    match witness(config)?.metadata() {
        Ok(m) => Ok(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        _ => Err(LedgerError::SegmentCorrupted),
    }
}

pub(crate) fn require_count(config: &LedgerConfig, count: u64) -> Result<(), LedgerError> {
    if Some(size(config)?) != count.checked_mul(32) {
        return Err(LedgerError::LsnSequenceGap);
    }
    Ok(())
}

/// Like `require_count`, for a complete scan at startup, where a longer history means that
/// committed records are gone.
pub(crate) fn require_all_present(config: &LedgerConfig, count: u64) -> Result<(), LedgerError> {
    let bytes = size(config)?;
    match count.checked_mul(32) {
        Some(expected) if bytes == expected => Ok(()),
        Some(expected) if bytes > expected && bytes % 32 == 0 => {
            Err(LedgerError::CommittedHistoryMissing)
        }
        _ => Err(LedgerError::LsnSequenceGap),
    }
}

pub(crate) fn commit(config: &LedgerConfig, lsn: Lsn, record: &[u8]) -> Result<(), LedgerError> {
    require_count(config, lsn.get())?;
    let path = witness(config)?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|_| LedgerError::CommitAmbiguous)?;
    file.write_all(blake3::hash(record).as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| {
            crate::segment::sync_directory(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )
        })
        .map_err(|_| LedgerError::CommitAmbiguous)
}

#[cfg(test)]
pub(crate) fn bounded(path: &Path, limit: usize) -> Result<Vec<u8>, LedgerError> {
    let invalid = |_| LedgerError::SegmentCorrupted;
    let meta = path.symlink_metadata().map_err(invalid)?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(LedgerError::SegmentCorrupted);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(invalid)?
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(invalid)?;
    if bytes.len() > limit {
        return Err(LedgerError::SegmentCorrupted);
    }
    Ok(bytes)
}

pub(crate) fn verify(config: &LedgerConfig, lsn: Lsn, bytes: &[u8]) -> Result<(), LedgerError> {
    let mut digest = [0; 32];
    let mut file = File::open(witness(config)?).map_err(|_| LedgerError::SegmentCorrupted)?;
    file.seek(SeekFrom::Start(
        lsn.get()
            .checked_mul(32)
            .ok_or(LedgerError::SegmentCorrupted)?,
    ))
    .and_then(|_| file.read_exact(&mut digest))
    .map_err(|_| LedgerError::SegmentCorrupted)?;
    if digest != *blake3::hash(bytes).as_bytes() {
        return Err(LedgerError::SegmentCorrupted);
    }
    Ok(())
}

#[test]
fn file_budget_precedes_allocation() {
    let path = std::env::temp_dir().join(format!("bounded-test-{}", std::process::id()));
    std::fs::write(&path, b"synthetic").unwrap();
    assert!(bounded(&path, 8).is_err());
    assert_eq!(bounded(&path, 9).unwrap(), b"synthetic");
    std::fs::remove_file(path).unwrap();
}
