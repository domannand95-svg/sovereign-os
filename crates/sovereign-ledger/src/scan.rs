//! Shared internal helpers for strict ledger segment scanning.

use crate::record::{
    EventRecord, PAYLOAD_LEN_OFFSET, PAYLOAD_OFFSET, RECORD_CHECKSUM_LEN, RECORD_HEADER_LEN,
};
use crate::{LedgerConfig, LedgerError, Lsn};
use std::fs;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};

pub(crate) struct RecordCursor {
    config: LedgerConfig,
    data: crate::segment_buffer::SegmentBuffer,
    offset: usize,
    expected_lsn: Lsn,
    max_record_payload_size: usize,
    terminated: bool,
}

impl RecordCursor {
    pub(crate) fn open(
        path: &Path,
        config: &LedgerConfig,
        expected_lsn: Lsn,
    ) -> Result<Self, LedgerError> {
        let mut data = crate::segment_buffer::SegmentBuffer::new(config.max_segment_size)?;
        data.load(path)?;
        Ok(Self {
            config: config.clone(),
            data,
            offset: 0,
            expected_lsn,
            max_record_payload_size: config.max_record_payload_size,
            terminated: false,
        })
    }

    pub(crate) fn next_record(&mut self) -> Option<Result<EventRecord<'_>, LedgerError>> {
        if self.terminated {
            return None;
        }
        if self.offset >= self.data.len() {
            self.terminated = true;
            return None;
        }

        let remaining = self.data.len() - self.offset;
        if remaining < RECORD_HEADER_LEN + RECORD_CHECKSUM_LEN {
            self.terminated = true;
            return Some(Err(LedgerError::SegmentCorrupted));
        }

        let payload_len = u32::from_be_bytes(
            self.data[self.offset + PAYLOAD_LEN_OFFSET..self.offset + PAYLOAD_OFFSET]
                .try_into()
                .ok()?,
        ) as usize;
        if payload_len > self.max_record_payload_size {
            self.terminated = true;
            return Some(Err(LedgerError::SegmentCorrupted));
        }

        let record_len = RECORD_HEADER_LEN
            .checked_add(payload_len)?
            .checked_add(RECORD_CHECKSUM_LEN)?;
        if remaining < record_len {
            self.terminated = true;
            return Some(Err(LedgerError::SegmentCorrupted));
        }

        let record_end = self.offset + record_len;
        match EventRecord::decode(&self.data[self.offset..record_end]) {
            Ok(record) => {
                if record.lsn != self.expected_lsn {
                    self.terminated = true;
                    return Some(Err(LedgerError::LsnSequenceGap));
                }
                if let Err(e) = crate::witness::verify(
                    &self.config,
                    record.lsn,
                    &self.data[self.offset..record_end],
                ) {
                    self.terminated = true;
                    return Some(Err(e));
                }
                self.offset = record_end;
                self.expected_lsn = match record.lsn.next() {
                    Ok(next) => next,
                    Err(err) => {
                        self.terminated = true;
                        return Some(Err(err));
                    }
                };
                Some(Ok(record))
            }
            Err(err) => {
                self.terminated = true;
                Some(Err(err))
            }
        }
    }
}

fn visit_segments_strict(
    config: &LedgerConfig,
    mut visit: impl FnMut(Lsn, PathBuf),
) -> Result<(), LedgerError> {
    if !config.storage_root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&config.storage_root).map_err(|_| LedgerError::SegmentCorrupted)? {
        let path = entry.map_err(|_| LedgerError::SegmentCorrupted)?.path();
        if !path.is_file() {
            continue;
        }
        if let Some(base) = strict_segment_base(&path)? {
            visit(base, path);
        }
    }
    Ok(())
}

pub(crate) fn enumerate_segments_strict(
    config: &LedgerConfig,
) -> Result<Vec<(Lsn, PathBuf)>, LedgerError> {
    let mut segments = Vec::new();
    visit_segments_strict(config, |base, path| segments.push((base, path)))?;
    segments.sort_by_key(|(lsn, _)| *lsn);
    Ok(segments)
}

/// The highest base LSN from the same complete listing, keeping no paths.
pub(crate) fn highest_segment_strict(config: &LedgerConfig) -> Result<Option<Lsn>, LedgerError> {
    let mut highest = None;
    visit_segments_strict(config, |base, _| highest = highest.max(Some(base)))?;
    Ok(highest)
}

/// Applies the strict segment naming rules to one regular file.
///
/// Returns `None` for a file that does not claim to be a segment.
fn strict_segment_base(path: &Path) -> Result<Option<Lsn>, LedgerError> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(LedgerError::SegmentCorrupted)?;
    if !filename.to_ascii_lowercase().ends_with(".seg") {
        return Ok(None);
    }
    if !filename.ends_with(".seg") {
        return Err(LedgerError::SegmentCorrupted);
    }
    let stem = filename
        .strip_suffix(".seg")
        .ok_or(LedgerError::SegmentCorrupted)?;
    if stem.len() != 16 || !stem.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return Err(LedgerError::SegmentCorrupted);
    }
    let base = u64::from_str_radix(stem, 16).map_err(|_| LedgerError::SegmentCorrupted)?;
    if filename != format!("{base:016x}.seg") {
        return Err(LedgerError::SegmentCorrupted);
    }
    Ok(Some(Lsn(base)))
}

/// The one segment path a canonical traversal may own at a time.
pub(crate) struct SegmentPath(PathBuf);

impl SegmentPath {
    fn new(path: PathBuf) -> Self {
        #[cfg(test)]
        checks::path_created();
        Self(path)
    }
}

impl Deref for SegmentPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for SegmentPath {
    fn drop(&mut self) {
        checks::path_dropped();
    }
}

/// Which metadata observation is being made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    /// The storage root, before a census that treats a missing root as empty.
    CensusRoot,
    /// One listed entry.
    CensusEntry,
    /// The next expected segment, following links as the census does.
    Lookup,
    /// The same name without following links, after a lookup found nothing.
    LookupLeaf,
    /// The storage root, after a lookup found nothing.
    LookupRoot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Directory,
    Other,
}

fn observe(observation: Observation, path: &Path) -> io::Result<EntryKind> {
    #[cfg(test)]
    if let Some(outcome) = checks::synthetic(observation, path) {
        return outcome;
    }
    let metadata = match observation {
        Observation::LookupLeaf => fs::symlink_metadata(path)?,
        _ => fs::metadata(path)?,
    };
    Ok(if metadata.is_file() {
        EntryKind::File
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    })
}

fn metadata_error(error: io::Error) -> LedgerError {
    match error.kind() {
        io::ErrorKind::OutOfMemory => LedgerError::SegmentResourceRefused,
        _ => LedgerError::SegmentCorrupted,
    }
}

/// Whether an entry that could not be classified might be a segment.
///
/// The walk builds only ASCII names, so a name that is not UTF-8 never is one.
fn claims_segment_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(".seg"))
}

/// Visits every segment by its expected canonical name, storing no path list.
///
/// A census counts the strictly named segments once. Each successful visit
/// moves to a higher LSN, so a walk that uses up the count has opened exactly
/// the counted entries. This needs stable contents, a listing that returns each
/// entry once, canonical names that reach only their own entry, and successful
/// metadata calls that classify an entry consistently.
pub(crate) struct SegmentWalk {
    /// Counted segments not yet finished, including any that is loaded.
    remaining: usize,
}

impl SegmentWalk {
    /// Takes the census. A missing storage root is an error.
    pub(crate) fn census(config: &LedgerConfig) -> Result<Self, LedgerError> {
        let mut remaining = 0_usize;
        for entry in
            fs::read_dir(&config.storage_root).map_err(|_| LedgerError::SegmentCorrupted)?
        {
            let path = SegmentPath::new(entry.map_err(|_| LedgerError::SegmentCorrupted)?.path());
            match observe(Observation::CensusEntry, &path) {
                Ok(EntryKind::File) => {
                    if strict_segment_base(&path)?.is_some() {
                        remaining = remaining
                            .checked_add(1)
                            .ok_or(LedgerError::SegmentResourceRefused)?;
                    }
                }
                Ok(_) => {}
                // Skipping this entry could let the walk open a file that was
                // never counted, and leave a counted one unopened.
                Err(error) if claims_segment_name(&path) => return Err(metadata_error(error)),
                Err(_) => {}
            }
        }
        Ok(Self { remaining })
    }

    /// Takes the census. A missing storage root is an empty ledger.
    pub(crate) fn census_or_empty(config: &LedgerConfig) -> Result<Self, LedgerError> {
        match observe(Observation::CensusRoot, &config.storage_root) {
            Ok(_) => Self::census(config),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self { remaining: 0 }),
            Err(error) => Err(metadata_error(error)),
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    /// Finds the segment whose first record must be `expected`.
    pub(crate) fn locate(
        &self,
        config: &LedgerConfig,
        expected: Lsn,
    ) -> Result<SegmentPath, LedgerError> {
        let root = &config.storage_root;
        let path = SegmentPath::new(root.join(format!("{:016x}.seg", expected.get())));
        let error = match observe(Observation::Lookup, &path) {
            Ok(EntryKind::File) => return Ok(path),
            Ok(_) => return Err(LedgerError::LsnSequenceGap),
            Err(error) => error,
        };
        if error.kind() != io::ErrorKind::NotFound {
            return Err(metadata_error(error));
        }
        // "Not found" also covers a broken link or a missing root. Only an
        // absent name inside a present directory is a gap in the ledger.
        match observe(Observation::LookupLeaf, &path) {
            Ok(_) => return Err(LedgerError::SegmentCorrupted),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(metadata_error(error)),
        }
        match observe(Observation::LookupRoot, root) {
            Ok(EntryKind::Directory) => Err(LedgerError::LsnSequenceGap),
            Ok(_) => Err(LedgerError::SegmentCorrupted),
            Err(error) => Err(metadata_error(error)),
        }
    }

    /// Records that the current segment is finished. Only the last may be empty.
    pub(crate) fn finish_segment(&mut self, was_empty: bool) -> Result<(), LedgerError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(LedgerError::SegmentCorrupted)?;
        if was_empty && self.remaining != 0 {
            return Err(LedgerError::SegmentCorrupted);
        }
        Ok(())
    }
}

pub(crate) fn scan_segment_records(
    path: &Path,
    config: &LedgerConfig,
    start_lsn: Lsn,
) -> Result<(Option<Lsn>, usize), LedgerError> {
    let mut cursor = RecordCursor::open(path, config, start_lsn)?;
    let mut last = None;
    let mut count = 0;
    while let Some(result) = cursor.next_record() {
        let record = result?;
        last = Some(record.lsn);
        count += 1;
    }
    Ok((last, count))
}

#[cfg(test)]
pub(crate) mod checks;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventType, LedgerAppendEngine, ReplayIterator};

    fn config(name: &str) -> LedgerConfig {
        let root =
            std::env::temp_dir().join(format!("sovereign_scan_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut config = LedgerConfig::new(root);
        config.max_segment_size = 4096 * 4;
        config.max_record_payload_size = 4096;
        config
    }

    fn segment(config: &LedgerConfig) -> PathBuf {
        enumerate_segments_strict(config).unwrap()[0].1.clone()
    }

    fn parity(config: &LedgerConfig, path: &Path, start: Lsn) {
        let mut cursor = RecordCursor::open(path, config, start).unwrap();
        let mut replay = ReplayIterator::bootstrap(config.clone(), start).unwrap();
        loop {
            match (cursor.next_record(), replay.next_record()) {
                (Some(Ok(a)), Some(Ok(b))) => {
                    assert_eq!(a.lsn, b.lsn);
                    assert_eq!(a.event_type, b.event_type);
                    assert_eq!(a.payload, b.payload);
                }
                (Some(Err(a)), Some(Err(b))) => {
                    assert_eq!(a, b);
                    break;
                }
                (None, None) => break,
                (a, b) => panic!("cursor/replay divergence: {a:?} / {b:?}"),
            }
        }
        assert!(cursor.next_record().is_none());
        assert!(replay.next_record().is_none());
    }

    #[test]
    fn valid_records_match_replay() {
        let config = config("valid");
        let mut writer = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        writer.append(EventType::KernelDirective, b"zero").unwrap();
        writer.flush().unwrap();
        parity(&config, &segment(&config), Lsn(0));
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn checksum_error_matches_replay_and_terminates() {
        let config = config("checksum");
        let mut writer = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        writer.append(EventType::KernelDirective, b"data").unwrap();
        writer.flush().unwrap();
        let path = segment(&config);
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&path, bytes).unwrap();
        parity(&config, &path, Lsn(0));
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn truncation_matches_replay() {
        let config = config("truncated");
        fs::create_dir_all(&config.storage_root).unwrap();
        let path = config.storage_root.join("0000000000000000.seg");
        fs::write(&path, [0_u8; 10]).unwrap();
        parity(&config, &path, Lsn(0));
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn lsn_gap_matches_replay() {
        let config = config("gap");
        fs::create_dir_all(&config.storage_root).unwrap();
        let first = EventRecord {
            lsn: Lsn(0),
            event_type: EventType::KernelDirective,
            payload: b"first",
            checksum: 0,
        };
        let third = EventRecord {
            lsn: Lsn(2),
            event_type: EventType::KernelDirective,
            payload: b"third",
            checksum: 0,
        };
        let mut a = [0_u8; 128];
        let mut b = [0_u8; 128];
        let wa = first.encode_into(&mut a).unwrap();
        let wb = third.encode_into(&mut b).unwrap();
        let mut bytes = Vec::with_capacity(wa + wb);
        bytes.extend_from_slice(&a[..wa]);
        bytes.extend_from_slice(&b[..wb]);
        let path = config.storage_root.join("0000000000000000.seg");
        fs::write(&path, bytes).unwrap();
        parity(&config, &path, Lsn(0));
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn strict_enumeration_rejects_case_and_malformed_names() {
        for (name, filename) in [
            ("upper", "0000000000000000.SEG"),
            ("mixed", "0000000000000000.SeG"),
            ("badhex", "000000000000000g.seg"),
        ] {
            let config = config(name);
            fs::create_dir_all(&config.storage_root).unwrap();
            fs::write(config.storage_root.join(filename), []).unwrap();
            assert_eq!(
                enumerate_segments_strict(&config),
                Err(LedgerError::SegmentCorrupted)
            );
            let _ = fs::remove_dir_all(&config.storage_root);
        }
    }

    #[test]
    fn missing_directory_and_empty_segment_are_empty() {
        let config = config("empty");
        assert!(enumerate_segments_strict(&config).unwrap().is_empty());
        fs::create_dir_all(&config.storage_root).unwrap();
        let path = config.storage_root.join("0000000000000000.seg");
        fs::write(&path, []).unwrap();
        assert_eq!(
            scan_segment_records(&path, &config, Lsn(0)).unwrap(),
            (None, 0)
        );
        let _ = fs::remove_dir_all(&config.storage_root);
    }
}
