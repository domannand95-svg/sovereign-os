//! Snapshot primitives for ledger checkpoint metadata.

use crate::{
    checksum::crc32c,
    error::{RejectedSnapshot, RejectionReason},
    state_root::compute_state_root_from_encoded,
    LedgerConfig, LedgerError, Lsn,
};
use sovereign_core_asm::state::StateVector;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::segment::sync_directory;
mod buffer;
pub(crate) use buffer::Budget;
#[cfg(test)]
pub(crate) use buffer::LIVE;
use buffer::{io_error, Block, Charge, ENVELOPE};
mod lists;
#[cfg(test)]
pub(crate) use lists::{fixtures, trace};
use lists::{ListAccount, ListCharge};
pub(crate) use lists::{ListLimits, ValidationAccount, LIMITS};

pub const SNAPSHOT_MAGIC: [u8; 4] = *b"SOSN";
pub const SNAPSHOT_FORMAT_VERSION: u16 = 1;
pub const LEGACY_SNAPSHOT_FORMAT_VERSION: u16 = 0;
pub const LEGACY_SNAPSHOT_HEADER_LEN: usize = 44;
pub const SNAPSHOT_HEADER_LEN: usize = 52;
pub const SNAPSHOT_CHECKSUM_LEN: usize = 4;

static NEXT_PENDING_SNAPSHOT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SnapshotHeader {
    pub format_version: u16,
    pub associated_lsn: Lsn,
    pub state_root_hash: [u8; 32],
    pub payload_len: u32,
}

/// A snapshot that passed filename, envelope-length, and CRC validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotCandidate {
    pub lsn: Lsn,
    pub header: SnapshotHeader,
    pub payload: Vec<u8>,
}

/// Snapshot candidates and the recoverable rejections observed during discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotDiscovery {
    pub candidates: Vec<SnapshotCandidate>,
    /// Details of the first rejections in directory order. This list is capped,
    /// so its length is not the total. Add `rejections_omitted` for that.
    pub rejected: Vec<RejectedSnapshot>,
    /// Rejections classified but left out of `rejected` only because of the cap.
    ///
    /// Zero can also mean that discovery did not run, or found no readable storage
    /// folder. Files that discovery skips without classifying them are not
    /// included: entries whose metadata cannot be read, entries that are not
    /// regular files, names that are not valid UTF-8, and names that do not end
    /// in `.snap`, ignoring case.
    pub rejections_omitted: u64,
}

impl SnapshotDiscovery {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether there are no candidates. Rejections are not considered.
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Number of candidates. Rejections are not counted.
    pub fn len(&self) -> usize {
        self.candidates.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshotManager;

impl LedgerSnapshotManager {
    pub fn write_snapshot(
        config: &LedgerConfig,
        associated_lsn: Lsn,
        state_root_hash: [u8; 32],
        payload: &[u8],
    ) -> Result<PathBuf, LedgerError> {
        Self::write_snapshot_with_directory_sync(
            config,
            associated_lsn,
            state_root_hash,
            payload,
            sync_directory,
        )
    }

    fn write_snapshot_with_directory_sync<S>(
        config: &LedgerConfig,
        associated_lsn: Lsn,
        state_root_hash: [u8; 32],
        payload: &[u8],
        mut sync_directory: S,
    ) -> Result<PathBuf, LedgerError>
    where
        S: FnMut(&Path) -> std::io::Result<()>,
    {
        config.validate()?;
        fs::create_dir_all(&config.storage_root).map_err(|_| LedgerError::WriteViolation)?;

        if payload.len() > 64 * 1024 * 1024 - SNAPSHOT_HEADER_LEN - SNAPSHOT_CHECKSUM_LEN {
            return Err(LedgerError::StorageExhausted);
        }
        let payload_len: u32 = payload
            .len()
            .try_into()
            .map_err(|_| LedgerError::StorageExhausted)?;

        let path = config
            .storage_root
            .join(format!("{:016x}.snap", associated_lsn.get()));
        if path.exists() {
            return Err(LedgerError::WriteViolation);
        }

        let mut header = [0_u8; SNAPSHOT_HEADER_LEN];
        header[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
        header[4..6].copy_from_slice(&SNAPSHOT_FORMAT_VERSION.to_be_bytes());
        // Bytes 6..8 are reserved and must remain zero.
        header[8..16].copy_from_slice(&associated_lsn.get().to_be_bytes());
        header[16..48].copy_from_slice(&state_root_hash);
        header[48..52].copy_from_slice(&payload_len.to_be_bytes());

        let checksum = ::crc32c::crc32c_append(crc32c(&header), payload);
        let checksum_bytes = checksum.to_be_bytes();

        let (pending_path, mut pending) = loop {
            let id = NEXT_PENDING_SNAPSHOT_ID.fetch_add(1, Ordering::Relaxed);
            let pending_path = config.storage_root.join(format!(
                ".{:016x}.{}.{}.snap.pending",
                associated_lsn.get(),
                std::process::id(),
                id
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending_path)
            {
                Ok(file) => break (pending_path, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(LedgerError::WriteViolation),
            }
        };

        let mut canonical_published = false;
        let result = (|| {
            pending
                .write_all(&header)
                .map_err(|_| LedgerError::StorageExhausted)?;
            pending
                .write_all(payload)
                .map_err(|_| LedgerError::StorageExhausted)?;
            pending
                .write_all(&checksum_bytes)
                .map_err(|_| LedgerError::StorageExhausted)?;
            pending
                .sync_all()
                .map_err(|_| LedgerError::WriteViolation)?;
            drop(pending);

            // Publish the fully synchronized inode without replacing an existing
            // snapshot. This preserves immutability under concurrent writers.
            fs::hard_link(&pending_path, &path).map_err(|_| LedgerError::WriteViolation)?;
            canonical_published = true;

            // The canonical name now owns the synchronized inode. A stale pending
            // link is harmless and ignored by discovery if cleanup is interrupted.
            let _ = fs::remove_file(&pending_path);

            sync_directory(&config.storage_root).map_err(|_| LedgerError::CommitAmbiguous)?;
            Ok(path.clone())
        })();

        if result.is_err() {
            let _ = fs::remove_file(&pending_path);
            if canonical_published {
                let _ = fs::remove_file(&path);
                let _ = sync_directory(&config.storage_root);
            }
        }

        result
    }

    pub fn read_snapshot(
        config: &LedgerConfig,
        associated_lsn: Lsn,
    ) -> Result<(SnapshotHeader, Vec<u8>), LedgerError> {
        let budget = Budget::single();
        let (header, payload) = Self::read_charged(config, associated_lsn, &budget, ENVELOPE)?;
        // Ownership escapes. Only accounting ends here.
        Ok((header, payload.bytes))
    }

    fn read_charged<'a>(
        config: &LedgerConfig,
        associated_lsn: Lsn,
        budget: &'a Budget,
        retained: usize,
    ) -> Result<(SnapshotHeader, Block<'a>), LedgerError> {
        config.validate()?;

        let path = config
            .storage_root
            .join(format!("{:016x}.snap", associated_lsn.get()));

        let envelope = buffer::read(&path, budget, ENVELOPE)?;
        let bytes = &envelope.bytes;
        let is_versioned = bytes.starts_with(&SNAPSHOT_MAGIC);
        let (format_version, header_len, lsn_range, root_range, payload_len_range) = if is_versioned
        {
            if bytes.len() < SNAPSHOT_HEADER_LEN + SNAPSHOT_CHECKSUM_LEN {
                return Err(LedgerError::SegmentCorrupted);
            }

            let version = u16::from_be_bytes(
                bytes[4..6]
                    .try_into()
                    .map_err(|_| LedgerError::SegmentCorrupted)?,
            );
            if version != SNAPSHOT_FORMAT_VERSION {
                return Err(LedgerError::UnsupportedVersion);
            }
            if bytes[6..8] != [0, 0] {
                return Err(LedgerError::SegmentCorrupted);
            }

            (version, SNAPSHOT_HEADER_LEN, 8..16, 16..48, 48..52)
        } else {
            if bytes.len() < LEGACY_SNAPSHOT_HEADER_LEN + SNAPSHOT_CHECKSUM_LEN {
                return Err(LedgerError::SegmentCorrupted);
            }

            (
                LEGACY_SNAPSHOT_FORMAT_VERSION,
                LEGACY_SNAPSHOT_HEADER_LEN,
                0..8,
                8..40,
                40..44,
            )
        };

        let parsed_lsn = Lsn(u64::from_be_bytes(
            bytes[lsn_range]
                .try_into()
                .map_err(|_| LedgerError::SegmentCorrupted)?,
        ));

        if parsed_lsn != associated_lsn {
            return Err(LedgerError::SegmentCorrupted);
        }

        let mut state_root_hash = [0_u8; 32];
        state_root_hash.copy_from_slice(&bytes[root_range]);

        let payload_len = u32::from_be_bytes(
            bytes[payload_len_range]
                .try_into()
                .map_err(|_| LedgerError::SegmentCorrupted)?,
        ) as usize;

        let expected_len = header_len
            .checked_add(payload_len)
            .and_then(|n| n.checked_add(SNAPSHOT_CHECKSUM_LEN))
            .ok_or(LedgerError::SegmentCorrupted)?;

        if bytes.len() != expected_len {
            return Err(LedgerError::SegmentCorrupted);
        }

        let payload_start = header_len;
        let payload_end = payload_start + payload_len;

        let embedded_checksum = u32::from_be_bytes(
            bytes[payload_end..payload_end + SNAPSHOT_CHECKSUM_LEN]
                .try_into()
                .map_err(|_| LedgerError::SegmentCorrupted)?,
        );

        let computed_checksum = ::crc32c::crc32c_append(
            crc32c(&bytes[..header_len]),
            &bytes[payload_start..payload_end],
        );

        if computed_checksum != embedded_checksum {
            return Err(LedgerError::InvalidChecksum);
        }

        if payload_len > retained {
            return Err(LedgerError::SnapshotResourceRefused);
        }
        let mut payload = Block::new(budget, payload_len)?;
        payload
            .bytes
            .copy_from_slice(&bytes[payload_start..payload_end]);
        Ok((
            SnapshotHeader {
                format_version,
                associated_lsn: parsed_lsn,
                state_root_hash,
                payload_len: payload_len as u32,
            },
            payload,
        ))
    }
}

/// Discovers snapshot envelopes newest-first without decoding state payloads.
///
/// Returns [`LedgerError::SnapshotCandidateLimitReached`] when more than 2,048
/// envelopes are valid, whatever else the folder holds.
pub fn snapshot_candidates_descending(
    config: &LedgerConfig,
) -> Result<SnapshotDiscovery, LedgerError> {
    let budget = Budget::discovery();
    let tracked = discover(config, &budget)?;
    Ok(tracked.discovery)
}

// Each owner drops payload storage before its corresponding charge, including
// on early exit. The iterator takes over the existing vector without collecting.
pub(crate) struct Tracked<'a> {
    pub(crate) discovery: SnapshotDiscovery,
    retained: Charge<'a>,
    lists: ListAccount,
    /// Every filename mismatch, including those left out of the stored list.
    pub(crate) filename_mismatch: u64,
}

pub(crate) struct Held<'a> {
    pub(crate) candidate: SnapshotCandidate,
    _charge: Charge<'a>,
}

struct Candidates<'a> {
    iter: std::vec::IntoIter<SnapshotCandidate>,
    retained: Charge<'a>,
    _list: ListCharge, // the whole list, until the iterator is dropped
}

impl<'a> Iterator for Candidates<'a> {
    type Item = Held<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let candidate = self.iter.next()?;
        let charge = self.retained.split(candidate.payload.capacity());
        Some(Held {
            candidate,
            _charge: charge,
        })
    }
}

impl<'a> Tracked<'a> {
    pub(crate) fn into_candidates(self) -> impl Iterator<Item = Held<'a>> {
        Candidates {
            iter: self.discovery.candidates.into_iter(),
            retained: self.retained,
            _list: self.lists.candidates,
        }
    }

    pub(crate) fn validation_account(&mut self) -> ValidationAccount {
        self.lists.validation()
    }

    // Every rejection goes through here, whether it is stored or only counted.
    fn reject(&mut self, lsn: Option<Lsn>, reason: RejectionReason) -> Result<(), LedgerError> {
        if reason == RejectionReason::FilenameMismatch {
            lists::count(&mut self.filename_mismatch)?;
            #[cfg(test)]
            trace::filename_mismatch(self.filename_mismatch);
        }
        let discovery = &mut self.discovery;
        self.lists.reject(
            &mut discovery.rejected,
            &mut discovery.rejections_omitted,
            RejectedSnapshot { lsn, reason },
        )
    }
}

// Preserve the old exists/is_file treatment of ordinary metadata failures.
fn metadata(path: &Path) -> Result<Option<fs::Metadata>, LedgerError> {
    match path.metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::OutOfMemory => {
            Err(LedgerError::SnapshotResourceRefused)
        }
        Err(_) => Ok(None),
    }
}

pub(crate) fn discover<'a>(
    config: &LedgerConfig,
    budget: &'a Budget,
) -> Result<Tracked<'a>, LedgerError> {
    discover_with(config, budget, LIMITS, list_paths)
}

pub(crate) fn list_paths(root: &Path) -> io::Result<impl Iterator<Item = io::Result<PathBuf>>> {
    Ok(fs::read_dir(root)?.map(|entry| entry.map(|entry| entry.path())))
}

// Limits and listing are parameters so tests can reduce or order them.
pub(crate) fn discover_with<'a, Paths>(
    config: &LedgerConfig,
    budget: &'a Budget,
    limits: ListLimits,
    list_paths: impl FnOnce(&Path) -> io::Result<Paths>,
) -> Result<Tracked<'a>, LedgerError>
where
    Paths: Iterator<Item = io::Result<PathBuf>>,
{
    config.validate()?;
    let mut tracked = Tracked {
        discovery: SnapshotDiscovery::new(),
        retained: Charge::empty(budget),
        lists: ListAccount::new(limits),
        filename_mismatch: 0,
    };
    #[cfg(test)]
    trace::seed(
        &mut tracked.discovery.rejections_omitted,
        &mut tracked.filename_mismatch,
    );
    if metadata(&config.storage_root)?.is_none() {
        return Ok(tracked);
    }
    #[cfg(not(test))]
    let (mut remaining, mut retained) = (buffer::TOTAL, buffer::TOTAL);
    #[cfg(test)]
    let (mut remaining, mut retained) = (budget.first, budget.retention);
    let paths = list_paths(&config.storage_root).map_err(io_error)?;
    for path in paths {
        let path = path.map_err(io_error)?;
        if !metadata(&path)?.is_some_and(|meta| meta.is_file()) {
            continue;
        }

        let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };

        if !filename.to_ascii_lowercase().ends_with(".snap") {
            continue;
        }

        let stem = match filename.strip_suffix(".snap") {
            Some(stem)
                if stem.len() == 16
                    && stem
                        .chars()
                        .all(|character| matches!(character, '0'..='9' | 'a'..='f')) =>
            {
                stem
            }
            _ => {
                tracked.reject(None, RejectionReason::FilenameMismatch)?;
                continue;
            }
        };

        let lsn = match u64::from_str_radix(stem, 16) {
            Ok(value) => Lsn(value),
            Err(_) => {
                tracked.reject(None, RejectionReason::FilenameMismatch)?;
                continue;
            }
        };

        // Only the first read consumes the cumulative input budget.
        let embedded_lsn = {
            let first = buffer::read(&path, budget, remaining)?;
            let bytes = &first.bytes;
            remaining -= bytes.len();
            let lsn_bytes = if bytes.starts_with(&SNAPSHOT_MAGIC) {
                bytes.get(8..16)
            } else {
                bytes.get(0..8)
            };
            let Some(lsn_bytes) = lsn_bytes else {
                tracked.reject(Some(lsn), RejectionReason::Malformed)?;
                continue;
            };
            Lsn(u64::from_be_bytes(
                lsn_bytes
                    .try_into()
                    .map_err(|_| LedgerError::SegmentCorrupted)?,
            ))
        };

        if embedded_lsn != lsn {
            tracked.reject(Some(lsn), RejectionReason::FilenameMismatch)?;
            continue;
        }

        match LedgerSnapshotManager::read_charged(config, lsn, budget, retained) {
            Ok((header, block)) => {
                // Any refusal comes before the payload charge moves, while the
                // block still owns both its bytes and their charge.
                tracked
                    .lists
                    .candidate_slot(&mut tracked.discovery.candidates)?;
                tracked.retained.absorb(block.charge);
                let payload = block.bytes;
                retained -= payload.len();
                tracked.discovery.candidates.push(SnapshotCandidate {
                    lsn,
                    header,
                    payload,
                });
            }
            Err(LedgerError::UnsupportedVersion) => {
                tracked.reject(Some(lsn), RejectionReason::UnsupportedVersion)?;
            }
            Err(LedgerError::InvalidChecksum) => {
                tracked.reject(Some(lsn), RejectionReason::ChecksumMismatch)?;
            }
            Err(LedgerError::SegmentCorrupted) => {
                tracked.reject(Some(lsn), RejectionReason::Malformed)?;
            }
            Err(error) => return Err(error),
        }
    }

    // Each accepted name maps to one LSN, so there are no ties for an unstable
    // sort to reorder. It works in place, without a scratch allocation.
    tracked
        .discovery
        .candidates
        .sort_unstable_by_key(|candidate| std::cmp::Reverse(candidate.lsn));
    Ok(tracked)
}

/// Encodes a state vector, computes its ADR 0001 root, and writes the snapshot.
pub fn write_snapshot_with_root(
    config: &LedgerConfig,
    associated_lsn: Lsn,
    state: &StateVector,
) -> Result<PathBuf, LedgerError> {
    let payload = sovereign_core_asm::snapshot::encode(state);
    let state_root_hash = compute_state_root_from_encoded(&payload);
    LedgerSnapshotManager::write_snapshot(config, associated_lsn, state_root_hash, &payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config(name: &str) -> LedgerConfig {
        let path =
            std::env::temp_dir().join(format!("sovereign_snapshot_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);

        let mut config = LedgerConfig::new(path);
        config.max_segment_size = 4096 * 4;
        config.max_record_payload_size = 4096;
        config
    }

    fn write_legacy_snapshot(
        config: &LedgerConfig,
        associated_lsn: Lsn,
        state_root_hash: [u8; 32],
        payload: &[u8],
    ) -> PathBuf {
        fs::create_dir_all(&config.storage_root).unwrap();
        let payload_len = u32::try_from(payload.len()).unwrap();
        let mut header = [0_u8; LEGACY_SNAPSHOT_HEADER_LEN];
        header[0..8].copy_from_slice(&associated_lsn.get().to_be_bytes());
        header[8..40].copy_from_slice(&state_root_hash);
        header[40..44].copy_from_slice(&payload_len.to_be_bytes());

        let checksum = ::crc32c::crc32c_append(crc32c(&header), payload);
        let path = config
            .storage_root
            .join(format!("{:016x}.snap", associated_lsn.get()));
        let mut bytes =
            Vec::with_capacity(LEGACY_SNAPSHOT_HEADER_LEN + payload.len() + SNAPSHOT_CHECKSUM_LEN);
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&checksum.to_be_bytes());
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn os5_sv2_sv3_maximum_envelope_and_trailing_data() {
        let cfg = test_config("sv2");
        let data = vec![42; ENVELOPE - SNAPSHOT_HEADER_LEN - SNAPSHOT_CHECKSUM_LEN];
        let path = LedgerSnapshotManager::write_snapshot(&cfg, Lsn(1), [0; 32], &data).unwrap();
        assert_eq!(path.metadata().unwrap().len(), ENVELOPE as u64);
        assert_eq!(
            LedgerSnapshotManager::read_snapshot(&cfg, Lsn(1))
                .unwrap()
                .1,
            data
        );
        let path = LedgerSnapshotManager::write_snapshot(&cfg, Lsn(2), [0; 32], b"abc").unwrap();
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(b"!")
            .unwrap();
        assert_eq!(
            LedgerSnapshotManager::read_snapshot(&cfg, Lsn(2)),
            Err(LedgerError::SegmentCorrupted)
        );
        fs::remove_dir_all(cfg.storage_root).unwrap();
    }

    /// The largest versioned snapshot. A legacy header is 8 bytes shorter, so
    /// that format's peak would be 8 bytes higher. This does not measure it.
    #[test]
    fn os5_re4_largest_versioned_snapshot_and_peak() {
        struct Folder(PathBuf);
        impl Drop for Folder {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let cfg = test_config("re4");
        let _folder = Folder(cfg.storage_root.clone());
        let size = ENVELOPE - SNAPSHOT_HEADER_LEN - SNAPSHOT_CHECKSUM_LEN;
        let data: Vec<u8> = (0..size).map(|n| (n % 251) as u8).collect();
        let path = LedgerSnapshotManager::write_snapshot(&cfg, Lsn(1), [3; 32], &data).unwrap();
        let length = || {
            let meta = path.symlink_metadata().unwrap();
            assert!(meta.is_file());
            meta.len()
        };
        let initial = length();
        assert_eq!(initial, ENVELOPE as u64);
        io::Read::read_exact(&mut fs::File::open(&path).unwrap(), &mut [0]).unwrap();

        let budget = Budget::single();
        assert_eq!(LIVE.get(), 0);
        let (header, payload) =
            LedgerSnapshotManager::read_charged(&cfg, Lsn(1), &budget, ENVELOPE).unwrap();
        println!(
            "RE4 versioned: initial {initial}, final {}, totals {:?}, growth none, position: not observable",
            length(),
            budget.events.borrow()
        );
        assert_eq!(
            header,
            SnapshotHeader {
                format_version: SNAPSHOT_FORMAT_VERSION,
                associated_lsn: Lsn(1),
                state_root_hash: [3; 32],
                payload_len: size as u32,
            }
        );
        assert!(payload.bytes == data);
        assert_eq!(
            *budget.events.borrow(),
            [67_108_864, 134_217_672, 67_108_808]
        );
        drop(payload);
        assert_eq!(
            *budget.events.borrow(),
            [67_108_864, 134_217_672, 67_108_808, 0]
        );
        assert_eq!(length(), ENVELOPE as u64);
    }

    #[test]
    fn os5_sv5_sv8_sv12_envelope_overlap_and_transfer() {
        let cfg = test_config("sv5");
        for n in 1..=2 {
            LedgerSnapshotManager::write_snapshot(&cfg, Lsn(n), [0; 32], b"data").unwrap();
        }
        let mut b = Budget::discovery();
        b.first = 120; // exactly two 60-byte first reads
        let tracked = discover(&cfg, &b).unwrap();
        assert_eq!(*b.events.borrow(), [60, 0, 60, 64, 4, 64, 4, 64, 68, 8]);
        let mut iter = tracked.into_candidates();
        let first = iter.next().unwrap();
        assert_eq!(first.candidate.lsn, Lsn(2));
        assert_eq!(LIVE.get(), 8);
        drop(first);
        assert_eq!(LIVE.get(), 4);
        drop(iter);
        assert_eq!(LIVE.get(), 0);
        let list = snapshot_candidates_descending(&cfg).unwrap();
        assert_eq!(LIVE.get(), 0);
        let (_, data) = LedgerSnapshotManager::read_snapshot(&cfg, Lsn(1)).unwrap();
        assert_eq!(LIVE.get(), 0);
        assert_eq!(list.candidates[1].payload, b"data");
        assert_eq!(data, b"data");
        fs::remove_dir_all(cfg.storage_root).unwrap();
    }

    #[test]
    fn os5_sv6_sv7_checksum_before_retention_before_copy() {
        let cfg = test_config("sv7");
        let path = LedgerSnapshotManager::write_snapshot(&cfg, Lsn(0), [0; 32], b"data").unwrap();
        let mut b = Budget::discovery();
        b.retention = 3;
        assert!(matches!(
            discover(&cfg, &b),
            Err(LedgerError::SnapshotResourceRefused)
        ));
        assert_eq!(*b.events.borrow(), [60, 0, 60, 0]);
        let mut bytes = fs::read(&path).unwrap();
        bytes[SNAPSHOT_HEADER_LEN] ^= 1;
        fs::write(path, bytes).unwrap();
        let result = discover(&cfg, &b).unwrap();
        assert_eq!(
            result.discovery.rejected[0].reason,
            RejectionReason::ChecksumMismatch
        );
        assert_eq!(*b.events.borrow(), [60, 0, 60, 0, 60, 0, 60, 0]);
        fs::remove_dir_all(cfg.storage_root).unwrap();
    }

    #[test]
    fn os5_sv9_first_second_and_copy_refusals() {
        let cfg = test_config("sv9");
        for n in 1..=2 {
            LedgerSnapshotManager::write_snapshot(&cfg, Lsn(n), [0; 32], b"data").unwrap();
        }
        for event in [1, 3, 4, 6, 8, 9] {
            let b = Budget::discovery();
            b.fail_at.set(Some(event));
            assert!(matches!(
                discover(&cfg, &b),
                Err(LedgerError::SnapshotResourceRefused)
            ));
            assert_eq!(LIVE.get(), 0);
        }
        fs::remove_dir_all(cfg.storage_root).unwrap();
    }

    #[test]
    fn os5_sv15_valid_accumulation() {
        let cfg = test_config("sv15");
        let state = StateVector::new();
        let size = sovereign_core_asm::snapshot::encode(&state).len()
            + SNAPSHOT_HEADER_LEN
            + SNAPSHOT_CHECKSUM_LEN;
        let mut b = Budget::discovery();
        b.first = 2 * size;
        for n in 0..2 {
            write_snapshot_with_root(&cfg, Lsn(n), &state).unwrap();
        }
        assert_eq!(discover(&cfg, &b).unwrap().discovery.len(), 2);
        write_snapshot_with_root(&cfg, Lsn(2), &state).unwrap();
        assert_eq!(snapshot_candidates_descending(&cfg).unwrap().len(), 3);
        assert!(matches!(
            discover(&cfg, &b),
            Err(LedgerError::SnapshotResourceRefused)
        ));
        assert_eq!(LIVE.get(), 0);
        println!(
            "canonical envelope bytes {size}, first excess count {}",
            buffer::TOTAL / size + 1
        );
        fs::remove_dir_all(cfg.storage_root).unwrap();
    }
    #[test]
    fn snapshot_round_trip_succeeds() {
        let config = test_config("round_trip");
        let hash = [0xAB_u8; 32];
        let payload = b"snapshot_payload";

        LedgerSnapshotManager::write_snapshot(&config, Lsn(10), hash, payload).unwrap();

        let (header, restored) = LedgerSnapshotManager::read_snapshot(&config, Lsn(10)).unwrap();

        assert_eq!(header.format_version, SNAPSHOT_FORMAT_VERSION);
        assert_eq!(header.associated_lsn, Lsn(10));
        assert_eq!(header.state_root_hash, hash);
        assert_eq!(restored, payload);

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn new_snapshot_uses_versioned_envelope() {
        let config = test_config("versioned_envelope");

        let path =
            LedgerSnapshotManager::write_snapshot(&config, Lsn(12), [0x12; 32], b"versioned")
                .unwrap();
        let bytes = fs::read(path).unwrap();

        assert_eq!(&bytes[0..4], &SNAPSHOT_MAGIC);
        assert_eq!(
            u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
            SNAPSHOT_FORMAT_VERSION
        );
        assert_eq!(&bytes[6..8], &[0, 0]);

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn legacy_versionless_snapshot_remains_readable() {
        let config = test_config("legacy_read");
        let hash = [0x34; 32];
        let payload = b"legacy";
        write_legacy_snapshot(&config, Lsn(13), hash, payload);

        let (header, restored) = LedgerSnapshotManager::read_snapshot(&config, Lsn(13)).unwrap();

        assert_eq!(header.format_version, LEGACY_SNAPSHOT_FORMAT_VERSION);
        assert_eq!(header.associated_lsn, Lsn(13));
        assert_eq!(header.state_root_hash, hash);
        assert_eq!(restored, payload);

        let discovery = snapshot_candidates_descending(&config).unwrap();
        assert_eq!(discovery.candidates.len(), 1);
        assert_eq!(
            discovery.candidates[0].header.format_version,
            LEGACY_SNAPSHOT_FORMAT_VERSION
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn unknown_snapshot_version_is_rejected_without_aborting_discovery() {
        let config = test_config("unknown_version");
        let path =
            LedgerSnapshotManager::write_snapshot(&config, Lsn(14), [0x56; 32], b"future").unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[4..6].copy_from_slice(&(SNAPSHOT_FORMAT_VERSION + 1).to_be_bytes());
        fs::write(&path, bytes).unwrap();

        assert_eq!(
            LedgerSnapshotManager::read_snapshot(&config, Lsn(14)).unwrap_err(),
            LedgerError::UnsupportedVersion
        );

        let discovery = snapshot_candidates_descending(&config).unwrap();
        assert!(discovery.candidates.is_empty());
        assert_eq!(
            discovery.rejected,
            vec![RejectedSnapshot {
                lsn: Some(Lsn(14)),
                reason: RejectionReason::UnsupportedVersion,
            }]
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn snapshot_publication_leaves_no_pending_file() {
        let config = test_config("no_pending_file");

        LedgerSnapshotManager::write_snapshot(&config, Lsn(3), [3; 32], b"complete").unwrap();

        let entries: Vec<_> = fs::read_dir(&config.storage_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("0000000000000003.snap")]
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn duplicate_snapshot_write_preserves_original() {
        let config = test_config("duplicate_preserves_original");
        let original_hash = [0x11; 32];
        let original_payload = b"original";

        LedgerSnapshotManager::write_snapshot(&config, Lsn(4), original_hash, original_payload)
            .unwrap();

        assert_eq!(
            LedgerSnapshotManager::write_snapshot(&config, Lsn(4), [0x22; 32], b"replacement")
                .unwrap_err(),
            LedgerError::WriteViolation
        );

        let (header, payload) = LedgerSnapshotManager::read_snapshot(&config, Lsn(4)).unwrap();
        assert_eq!(header.state_root_hash, original_hash);
        assert_eq!(payload, original_payload);

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn directory_sync_failure_rolls_back_snapshot_visibility() {
        let config = test_config("directory_sync_failure");
        let canonical = config.storage_root.join("0000000000000005.snap");
        let mut sync_attempts = 0_u8;

        let result = LedgerSnapshotManager::write_snapshot_with_directory_sync(
            &config,
            Lsn(5),
            [5; 32],
            b"ambiguous",
            |_| {
                sync_attempts += 1;
                if sync_attempts == 1 {
                    Err(std::io::Error::other("injected directory sync failure"))
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(result.unwrap_err(), LedgerError::CommitAmbiguous);
        assert!(!canonical.exists());
        assert_eq!(sync_attempts, 2);
        assert!(fs::read_dir(&config.storage_root)
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".pending")));

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn missing_snapshot_fails_closed() {
        let config = test_config("missing");

        assert_eq!(
            LedgerSnapshotManager::read_snapshot(&config, Lsn(1)).unwrap_err(),
            LedgerError::SegmentCorrupted
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn corrupted_snapshot_checksum_fails_closed() {
        let config = test_config("corrupt");
        let hash = [0xCD_u8; 32];

        let path =
            LedgerSnapshotManager::write_snapshot(&config, Lsn(7), hash, b"payload").unwrap();

        let mut bytes = fs::read(&path).unwrap();
        bytes[SNAPSHOT_HEADER_LEN] ^= 0xFF;
        fs::write(&path, bytes).unwrap();

        assert_eq!(
            LedgerSnapshotManager::read_snapshot(&config, Lsn(7)).unwrap_err(),
            LedgerError::InvalidChecksum
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn discovery_returns_valid_candidates_newest_first() {
        let config = test_config("discovery_order");
        LedgerSnapshotManager::write_snapshot(&config, Lsn(2), [2; 32], b"two").unwrap();
        LedgerSnapshotManager::write_snapshot(&config, Lsn(9), [9; 32], b"nine").unwrap();
        fs::write(config.storage_root.join("notes.txt"), b"ignored").unwrap();

        let discovery = snapshot_candidates_descending(&config).unwrap();

        assert_eq!(discovery.len(), 2);
        assert_eq!(discovery.candidates[0].lsn, Lsn(9));
        assert_eq!(discovery.candidates[1].lsn, Lsn(2));
        assert!(discovery.rejected.is_empty());

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn discovery_records_filename_and_integrity_rejections() {
        let config = test_config("discovery_rejections");
        fs::create_dir_all(&config.storage_root).unwrap();
        fs::write(
            config.storage_root.join("0000000000000001.SNAP"),
            b"bad name",
        )
        .unwrap();

        let corrupt =
            LedgerSnapshotManager::write_snapshot(&config, Lsn(7), [7; 32], b"payload").unwrap();
        let mut bytes = fs::read(&corrupt).unwrap();
        bytes[SNAPSHOT_HEADER_LEN] ^= 0xFF;
        fs::write(&corrupt, bytes).unwrap();

        fs::write(config.storage_root.join("0000000000000008.snap"), b"short").unwrap();

        let discovery = snapshot_candidates_descending(&config).unwrap();

        assert!(discovery.is_empty());
        assert!(discovery.rejected.contains(&RejectedSnapshot {
            lsn: None,
            reason: RejectionReason::FilenameMismatch,
        }));
        assert!(discovery.rejected.contains(&RejectedSnapshot {
            lsn: Some(Lsn(7)),
            reason: RejectionReason::ChecksumMismatch,
        }));
        assert!(discovery.rejected.contains(&RejectedSnapshot {
            lsn: Some(Lsn(8)),
            reason: RejectionReason::Malformed,
        }));

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn discovery_missing_directory_is_empty() {
        let config = test_config("discovery_missing");

        let discovery = snapshot_candidates_descending(&config).unwrap();

        assert!(discovery.is_empty());
        assert!(discovery.rejected.is_empty());
    }

    #[test]
    fn write_snapshot_with_root_uses_normative_hash() {
        let config = test_config("with_root");
        let state = StateVector::new();

        write_snapshot_with_root(&config, Lsn(11), &state).unwrap();
        let (header, payload) = LedgerSnapshotManager::read_snapshot(&config, Lsn(11)).unwrap();

        assert_eq!(
            header.state_root_hash,
            compute_state_root_from_encoded(&payload)
        );
        assert_eq!(payload, sovereign_core_asm::snapshot::encode(&state));

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn discovery_rejects_header_lsn_that_differs_from_filename() {
        let config = test_config("header_filename_lsn_mismatch");
        let state = StateVector::new();
        let original = write_snapshot_with_root(&config, Lsn(5), &state).unwrap();
        let renamed = config.storage_root.join(format!("{:016x}.snap", 7));
        fs::rename(original, renamed).unwrap();

        let discovery = snapshot_candidates_descending(&config).unwrap();

        assert!(discovery.candidates.is_empty());
        assert!(discovery.rejected.iter().any(|rejected| {
            rejected.lsn == Some(Lsn(7)) && rejected.reason == RejectionReason::FilenameMismatch
        }));
    }
}
