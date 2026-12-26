//! Operator recovery for an append that stopped before its commitment was written.
//!
//! An append makes its record durable, then writes the commitment, then acknowledges it. A stop
//! in between leaves one record that the trusted history does not cover, and every startup is
//! refused. That record was never acknowledged, so setting it aside loses no committed data.
//!
//! There is no function for the opposite case, [`LedgerError::CommittedHistoryMissing`]. Those
//! records were committed. Restore the original segment files; they are checked against the
//! history as usual. Never shorten the history to make a ledger start.

use crate::scan::{scan_segment_records, SegmentWalk};
use crate::segment::sync_directory;
use crate::{EventRecord, LedgerConfig, LedgerError, Lsn, RECORD_CHECKSUM_LEN, RECORD_HEADER_LEN};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Moves the unacknowledged record `lsn` out of the ledger, and returns its new path.
///
/// Call this only on an operator's explicit decision, with every writer stopped: the final
/// segment of a running append looks the same. The caller needs write access to the protected
/// folder that holds the trusted history, which is where the file is kept as evidence, so a
/// party that can write only segments cannot do this.
///
/// It refuses, and changes nothing, unless the history covers exactly the records before `lsn`,
/// all of those are present and match it, and `lsn` is the single remaining segment, a regular
/// file holding that one record.
///
/// An absent history counts as covering nothing. Before setting aside record 0, confirm that
/// the history was never written, rather than lost or left out of a restore.
///
/// The ledger and the protected folder must be on one filesystem. Otherwise the move fails.
pub fn set_aside_unacknowledged_record(
    config: &LedgerConfig,
    lsn: Lsn,
) -> Result<PathBuf, LedgerError> {
    config.validate()?;
    crate::segment_buffer::allowance(config.max_segment_size)?;
    crate::witness::require_count(config, lsn.get())?;
    let mut walk = SegmentWalk::census_or_empty(config)?;
    let mut next = Lsn::GENESIS;
    while next != lsn {
        if walk.remaining() <= 1 {
            return Err(LedgerError::LsnSequenceGap);
        }
        let path = walk.locate(config, next)?;
        let (last, _) = scan_segment_records(&path, config, next)?;
        next = last.ok_or(LedgerError::SegmentCorrupted)?.next()?;
        if next > lsn {
            return Err(LedgerError::LsnSequenceGap);
        }
        walk.finish_segment(false)?;
    }
    if walk.remaining() != 1 {
        return Err(LedgerError::LsnSequenceGap);
    }
    let segment = walk.locate(config, lsn)?;
    require_one_record(config, &segment, lsn)?;
    let kept = unused_name(config, lsn)?;
    fs::rename(&*segment, &kept).map_err(|_| LedgerError::WriteViolation)?;
    let parent = kept.parent().filter(|path| !path.as_os_str().is_empty());
    sync_directory(parent.unwrap_or(Path::new(".")))
        .and_then(|()| sync_directory(&config.storage_root))
        .map_err(|_| LedgerError::CommitAmbiguous)?;
    Ok(kept)
}

/// An interrupted append leaves exactly one complete record in a regular file.
fn require_one_record(config: &LedgerConfig, path: &Path, lsn: Lsn) -> Result<(), LedgerError> {
    let corrupted = |_| LedgerError::SegmentCorrupted;
    if !path.symlink_metadata().map_err(corrupted)?.is_file() {
        return Err(LedgerError::SegmentCorrupted);
    }
    let overhead = RECORD_HEADER_LEN + RECORD_CHECKSUM_LEN;
    let limit = config.max_record_payload_size.saturating_add(overhead) as u64;
    let mut bytes = Vec::new();
    let file = fs::File::open(path).map_err(corrupted)?;
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(corrupted)?;
    if bytes.len() as u64 > limit {
        return Err(LedgerError::SegmentCorrupted);
    }
    let record = EventRecord::decode(&bytes)?;
    if record.lsn != lsn || record.payload.len() + overhead != bytes.len() {
        return Err(LedgerError::SegmentCorrupted);
    }
    Ok(())
}

fn unused_name(config: &LedgerConfig, lsn: Lsn) -> Result<PathBuf, LedgerError> {
    let root = config.storage_root.file_name();
    let root = root.ok_or(LedgerError::WriteViolation)?;
    for attempt in 0..1000 {
        let mut name = root.to_owned();
        name.push(format!(".unacknowledged-{:016x}.{attempt}", lsn.get()));
        let path = config.storage_root.with_file_name(name);
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(path),
            _ => continue,
        }
    }
    Err(LedgerError::WriteViolation)
}
