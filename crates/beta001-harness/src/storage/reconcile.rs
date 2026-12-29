//! Read-only reconciliation on a quiescent, exclusively owned storage directory.
//! A clean EOF alone cannot distinguish non-application from a lost suffix.
use super::*;
use crate::state::{compute_delta_digest, compute_transition_root};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Seek};

const PENDING: &str = "commit.pending";

/// Verified record of application. This does not establish sync completion
/// or whether the original caller received a durability acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveredResult {
    pub execution_id: ExecutionId,
    /// BLAKE3 checksum of the verified frame header and canonical payload.
    pub digest: [u8; 32],
    pub sequence_tick: u64,
    /// Start of this frame in the complete log replayed from genesis.
    pub file_offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reconciliation {
    Applied(RecoveredResult),
    Absent,
    OutcomeUnknown,
}

fn io(e: std::io::Error) -> EngineError {
    EngineError::IoError(e.to_string())
}

/// Hashes exactly the bytes the file reports as written.
struct Recorded<W> {
    file: W,
    written: blake3::Hasher,
}
impl<W: std::io::Write> std::io::Write for Recorded<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(data)?;
        self.written.update(&data[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

// Reserve the identity before the first possible log write. Never overwrite
// another attempt. A torn reservation blocks reopening rather than granting it.
// The error carries a digest of the reported bytes only when this call created
// the file and then failed to remove it. A file it did not create has none.
pub(super) fn reserve(
    dir: &Path,
    tick: u64,
    p: &CommitRecordPayload,
) -> Result<(), (EngineError, Option<Box<blake3::Hash>>)> {
    let path = dir.join(PENDING);
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|e| (io(e), None))?;
    let mut file = Recorded {
        file,
        written: blake3::Hasher::new(),
    };
    let frame = CommitLogFrame {
        sequence_tick: tick,
        payload: p.clone(),
        checksum: CommitLogFrame::compute_checksum(tick, &p.encode_canonical()),
    };
    let result = (|| -> Result<(), EngineError> {
        frame.write_to(&mut file)?;
        file.file.sync_all().map_err(io)?;
        StorageEngine::sync_directory(dir).map_err(io)
    })();
    let written = file.written.finalize();
    drop(file.file);
    result.map_err(|cause| {
        (
            cause,
            fs::remove_file(path).err().map(|_| Box::new(written)),
        )
    })
}

pub(super) fn clear(dir: &Path) -> Result<(), std::io::Error> {
    fs::remove_file(dir.join(PENDING))
}

fn digest(path: &Path) -> std::io::Result<(u64, blake3::Hash)> {
    let mut hasher = blake3::Hasher::new();
    let len = std::io::copy(&mut File::open(path)?, &mut hasher)?;
    Ok((len, hasher.finalize()))
}

/// Held only by the engine that created the reservation, whose append either
/// returned an error with no log byte accepted or was never attempted, and whose
/// cleanup then failed. A leftover file proves nothing.
pub(super) struct Rejected {
    execution_id: ExecutionId,
    sequence_tick: u64,
    reservation: std::io::Result<blake3::Hash>,
    log: std::io::Result<blake3::Hash>,
}

impl Rejected {
    /// `log_len` is the length observed before the rejected append.
    pub(super) fn new(
        log_path: &Path,
        log_len: std::io::Result<u64>,
        sequence_tick: u64,
        payload: &CommitRecordPayload,
    ) -> Self {
        let mut expected = blake3::Hasher::new();
        let reservation = CommitLogFrame {
            sequence_tick,
            payload: payload.clone(),
            checksum: CommitLogFrame::compute_checksum(sequence_tick, &payload.encode_canonical()),
        }
        .write_to(&mut expected)
        .map(|_| expected.finalize())
        .map_err(std::io::Error::other);
        Self::with(log_path, log_len, sequence_tick, payload, reservation)
    }

    /// `reservation` covers the exact bytes this engine put in the file.
    pub(super) fn with(
        log_path: &Path,
        log_len: std::io::Result<u64>,
        sequence_tick: u64,
        payload: &CommitRecordPayload,
        reservation: std::io::Result<blake3::Hash>,
    ) -> Self {
        let log = log_len.and_then(|before| match digest(log_path)? {
            (len, hash) if len == before => Ok(hash),
            _ => Err(std::io::Error::other("commit log length changed")),
        });
        Self {
            execution_id: payload.execution_id.clone(),
            sequence_tick,
            reservation,
            log,
        }
    }

    /// Call under the write gate. An error means the fence must remain.
    pub(super) fn preserve(self, dir: &Path, log_path: &Path) -> Result<(), EngineError> {
        let (id, tick) = (self.execution_id, self.sequence_tick);
        let keep = || -> std::io::Result<()> {
            let (reservation, log) = (self.reservation?, self.log?);
            let pending = dir.join(PENDING);
            let verify = |path: &Path| {
                if digest(path)?.1 != reservation {
                    return Err(std::io::Error::other("reservation changed"));
                }
                if digest(log_path)?.1 != log {
                    return Err(std::io::Error::other("commit log changed"));
                }
                Ok(())
            };
            verify(&pending)?;
            // A hard link refuses an existing name, so earlier evidence stays.
            let name = format!("commit.rejected-{tick:020}-{}", reservation.to_hex());
            let mut n = 0_u64;
            let kept = loop {
                let path = dir.join(format!("{name}.{n}"));
                match fs::hard_link(&pending, &path) {
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                    result => break result.map(|()| path)?,
                }
            };
            StorageEngine::sync_directory(dir)?;
            verify(&kept)?;
            verify(&pending)?;
            fs::remove_file(pending)
        };
        keep().map_err(|e| {
            EngineError::IoError(format!(
                "Rejected reservation for {} not preserved, writes remain fenced: {e}",
                id.as_str()
            ))
        })
    }
}

fn read_frame(reader: &mut BufReader<File>) -> Option<CommitLogFrame> {
    let start = reader.stream_position().ok()?;
    let frame = CommitLogFrame::read_from(&mut *reader, DEFAULT_MAX_FRAME_PAYLOAD_BYTES).ok()?;
    let bytes = frame.payload.encode_canonical();
    let size = CommitLogFrame::HEADER_SIZE + bytes.len() + CommitLogFrame::CHECKSUM_SIZE;
    (reader.stream_position().ok()?.checked_sub(start)? == size as u64
        && frame.checksum == CommitLogFrame::compute_checksum(frame.sequence_tick, &bytes))
    .then_some(frame)
}

fn pending(dir: &Path) -> Result<Option<CommitLogFrame>, EngineError> {
    let file = match File::open(dir.join(PENDING)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io(e)),
    };
    let len = file.metadata().map_err(io)?.len();
    let mut r = BufReader::new(file);
    let frame = read_frame(&mut r).ok_or(EngineError::ReconciliationRequired)?;
    if r.stream_position().map_err(io)? != len {
        return Err(EngineError::ReconciliationRequired);
    }
    Ok(Some(frame))
}

pub(super) fn check_open(dir: &Path) -> Result<Option<ExecutionId>, EngineError> {
    let Some(frame) = pending(dir)? else {
        return Ok(None);
    };
    if !matches!(
        StorageEngine::reconcile(dir, frame.sequence_tick, &frame.payload),
        Reconciliation::Applied(_)
    ) {
        return Err(EngineError::ReconciliationRequired);
    }
    // Recovered reads are safe. Do not silently release the persistent fence.
    Ok(Some(frame.payload.execution_id))
}

pub(super) fn check_idle(dir: &Path) -> Result<(), EngineError> {
    if let Some(frame) = pending(dir)? {
        return Err(EngineError::WriteFenced {
            execution_id: frame.payload.execution_id,
        });
    }
    Ok(())
}

// A deduplication set, not proof that a specific transaction applied.
// Bind the ID hashes to the exact snapshot and publish before pruning.
pub(super) type Ids = HashSet<[u8; 32]>;
pub(super) fn key(id: &ExecutionId) -> [u8; 32] {
    *blake3::hash(id.as_str().as_bytes()).as_bytes()
}
fn id_path(dir: &Path, tick: u64) -> PathBuf {
    dir.join(format!("state_seq_{tick:020}.ids"))
}
pub(super) fn save_ids(dir: &Path, m: &SnapshotManifest, ids: &Ids) -> Result<(), EngineError> {
    if ids.len() as u64 != m.sequence_tick {
        return Err(EngineError::ReconciliationRequired);
    }
    let mut ordered = ids.iter().collect::<Vec<_>>();
    ordered.sort_unstable();
    let mut bytes = m.checksum.to_vec();
    for k in ordered {
        bytes.extend_from_slice(k)
    }
    bytes.extend_from_slice(blake3::hash(&bytes).as_bytes());
    let path = id_path(dir, m.sequence_tick);
    let tmp = path.with_extension("ids.tmp");
    let mut file = File::create(&tmp).map_err(io)?;
    file.write_all(&bytes).map_err(io)?;
    file.sync_all().map_err(io)?;
    drop(file);
    fs::rename(tmp, path).map_err(io)?;
    StorageEngine::sync_directory(dir).map_err(io)
}

pub(super) fn retained_ids(dir: &Path, final_tick: u64) -> Result<Ids, EngineError> {
    let mut ids = Ids::new();
    let mut reader = BufReader::new(File::open(dir.join("commit.log")).map_err(io)?);
    let end = reader.get_ref().metadata().map_err(io)?.len();
    let mut prefix = final_tick;
    while reader.stream_position().map_err(io)? < end {
        let f = read_frame(&mut reader).ok_or(EngineError::ReconciliationRequired)?;
        if ids.is_empty() {
            prefix = f
                .sequence_tick
                .checked_sub(1)
                .ok_or(EngineError::ReconciliationRequired)?
        }
        if f.sequence_tick
            != prefix
                .checked_add(ids.len() as u64 + 1)
                .ok_or(EngineError::ReconciliationRequired)?
            || !ids.insert(key(&f.payload.execution_id))
        {
            return Err(EngineError::ReconciliationRequired);
        }
    }
    if prefix > 0 {
        let path = id_path(dir, prefix);
        // Legacy snapshots can hydrate reads but cannot authorize new writes
        // without a complete ID set. begin_write checks the cardinality.
        if !path.try_exists().map_err(io)? {
            return Ok(ids);
        }
        let (_, m) = StateSnapshot::load_and_verify(path.with_extension("snap"))?;
        let bytes = fs::read(path).map_err(io)?;
        if m.sequence_tick != prefix
            || bytes.len() < 64
            || !bytes.len().is_multiple_of(32)
            || (bytes.len() / 32 - 2) as u64 != prefix
            || bytes[..32] != m.checksum
        {
            return Err(EngineError::ReconciliationRequired);
        }
        let (body, checksum) = bytes.split_at(bytes.len() - 32);
        if blake3::hash(body).as_bytes() != checksum {
            return Err(EngineError::ReconciliationRequired);
        }
        for chunk in body[32..].chunks_exact(32) {
            if !ids.insert(chunk.try_into().expect("fixed chunk size")) {
                return Err(EngineError::ReconciliationRequired);
            }
        }
    }
    if ids.len() as u64 != final_tick {
        return Err(EngineError::ReconciliationRequired);
    }
    Ok(ids)
}
impl StorageEngine {
    /// Match the caller's original tick, ID and full canonical transaction.
    /// Does not create files, open a writer, repair tails, retry or acknowledge.
    pub fn reconcile(dir: &Path, tick: u64, expected: &CommitRecordPayload) -> Reconciliation {
        inspect(dir, tick, expected).unwrap_or(Reconciliation::OutcomeUnknown)
    }
}

fn apply(tree: &mut StateTree, prior: &str, p: &CommitRecordPayload) -> Option<()> {
    if tree.revision() != p.pre_revision
        || tree.compute_state_root() != p.pre_state_root
        || prior != p.prior_transition_root
    {
        return None;
    }
    tree.apply_raw_mutations(&p.mutations);
    let root = compute_transition_root(
        prior,
        &p.pre_state_root,
        &p.post_state_root,
        p.package_digest.as_str(),
        p.execution_id.as_str(),
        &compute_delta_digest(&p.mutations),
    );
    (tree.revision() == p.post_revision
        && tree.compute_state_root() == p.post_state_root
        && root == p.transition_root)
        .then_some(())
}

fn inspect(dir: &Path, tick: u64, expected: &CommitRecordPayload) -> Option<Reconciliation> {
    let intent = pending(dir).ok()?;
    if let Some(ref f) = intent {
        if f.sequence_tick != tick || &f.payload != expected {
            return None;
        }
    }
    // Require complete canonical history from genesis. Snapshots alone do
    // not name the original execution. Check every snapshot against replay.
    let mut snapshots = HashMap::new();
    for entry in fs::read_dir(dir).ok()? {
        let path = entry.ok()?.path();
        if path.extension().is_some_and(|ext| ext == "snap") {
            let (state, m) = StateSnapshot::load_and_verify(path).ok()?;
            if snapshots
                .insert(m.sequence_tick, (state, m.transition_root))
                .is_some()
            {
                return None;
            }
        }
    }
    let file = File::open(dir.join("commit.log")).ok()?;
    let end = file.metadata().ok()?.len();
    let mut reader = BufReader::new(file);
    let mut tree = StateTree::new();
    let mut root = compute_genesis_transition_root();
    let mut seq = 0_u64;
    let mut seen = HashSet::new();
    let mut result = None;
    loop {
        if let Some((state, transition)) = snapshots.remove(&seq) {
            if tree != state || root != transition {
                return None;
            }
        }
        let file_offset = reader.stream_position().ok()?;
        if file_offset == end {
            break;
        }
        let f = read_frame(&mut reader)?;
        seq = seq.checked_add(1)?;
        let p = &f.payload;
        if f.sequence_tick != seq || !seen.insert(p.execution_id.as_str().to_owned()) {
            return None;
        }
        if seq == tick {
            apply(&mut tree.clone(), &root, expected)?;
            result = Some(
                if p == expected
                    && f.checksum
                        == CommitLogFrame::compute_checksum(tick, &expected.encode_canonical())
                {
                    Reconciliation::Applied(RecoveredResult {
                        execution_id: p.execution_id.clone(),
                        digest: f.checksum,
                        sequence_tick: f.sequence_tick,
                        file_offset,
                    })
                } else if p.execution_id != expected.execution_id && intent.is_none() {
                    // Positive exclusion: a different valid transaction owns the
                    // exact slot on this lineage, and no unresolved intent exists.
                    Reconciliation::Absent
                } else {
                    return None;
                },
            );
        } else if p.execution_id == expected.execution_id {
            return None;
        }
        apply(&mut tree, &root, p)?;
        root = p.transition_root.clone();
    }
    if !snapshots.is_empty() || reader.get_ref().metadata().ok()?.len() != end {
        return None;
    }
    result
}

#[cfg(test)]
#[path = "test_pending_io.rs"]
pub(super) mod test_pending_io;
#[cfg(test)]
use test_pending_io::fs;
