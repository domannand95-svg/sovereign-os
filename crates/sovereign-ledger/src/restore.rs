//! Snapshot-coordinated ledger restoration.
//!
//! Every candidate is decoded and every replay is applied to a new, owned
//! `StateVector`. State is returned only after replay reaches the independently
//! discovered ledger tail.

use crate::domain_integration::LedgerEventMapper;
use crate::error::{
    FallbackReason, RejectedSnapshot, RejectionReason, RestorationError, RestorationResult,
};
use crate::replay::{LedgerStateReplayer, ReplayError, ReplayIterator};
use crate::snapshot::{discover_with, list_paths, Budget, ListLimits, LIMITS};
use crate::state_root::compute_state_root_from_encoded;
use crate::tail::discover_ledger_tail;
use crate::{LedgerConfig, Lsn};
use sovereign_core_asm::state::StateVector;

/// Result of a successful restoration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorationOutcome {
    pub state: StateVector,
    pub final_lsn: Option<Lsn>,
    pub source: RestorationSource,
    pub diagnostics: RestorationDiagnostics,
}

/// Source used to produce the restored state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestorationSource {
    Empty,
    FullReplay {
        final_lsn: Lsn,
    },
    SnapshotAtTail {
        checkpoint_lsn: Lsn,
        final_lsn: Lsn,
    },
    SnapshotWithDeltas {
        checkpoint_lsn: Lsn,
        deltas_applied: u64,
        final_lsn: Lsn,
    },
}

/// Diagnostics collected before a successful restoration is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorationDiagnostics {
    pub tail_lsn: Option<Lsn>,
    pub validation: SnapshotValidationCounters,
    pub deltas_attempted: u64,
    pub deltas_applied: u64,
    pub fallback_reason: Option<FallbackReason>,
}

/// Typed counters and rejection details from snapshot validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotValidationCounters {
    pub candidates_checked: u64,
    /// Every filename mismatch. This can exceed the entries in `rejections`.
    pub filename_mismatch: u64,
    pub envelope_valid: u64,
    pub payload_valid: u64,
    pub root_valid: u64,
    pub lsn_in_range: u64,
    pub selected: Option<Lsn>,
    /// Stored discovery rejections, then every validation rejection. The list is
    /// capped, so its length is not the total. Add `rejections_omitted` for that.
    pub rejections: Vec<RejectedSnapshot>,
    /// Discovery rejections left out of `rejections` only because of the cap.
    ///
    /// Zero can also mean that discovery did not run or found no readable storage
    /// folder. Files that discovery skips without classifying are not included.
    /// See [`SnapshotDiscovery::rejections_omitted`](crate::SnapshotDiscovery).
    pub rejections_omitted: u64,
}

fn map_replay_error<MapperError>(error: ReplayError<MapperError>) -> RestorationError<MapperError> {
    match error {
        ReplayError::Ledger(error) => RestorationError::Ledger(error),
        ReplayError::Mapping(error) => RestorationError::Mapping(error),
        ReplayError::StateApplication(error) => RestorationError::StateApplication(error),
    }
}

/// Restores state from the newest valid snapshot, or replays from genesis.
///
/// This function owns `mapper` until it returns, and uses the same mapper for
/// every pass that needs one:
///
/// - A snapshot that passes its own checks is compared with the ledger by
///   replaying the records up to its LSN through the mapper.
/// - If they match and the ledger has later records, restoration attempts to
///   replay those records through the mapper. It returns the updated state only
///   if that pass succeeds and reaches the expected tail.
/// - If they do not match, no older snapshot is tried. Full replay from the first
///   record is attempted only if restoration has not already failed.
///
/// The mapper may therefore see the same record more than once, with no reset
/// between passes. An error from it stops the restoration, including during the
/// snapshot comparison. See [`LedgerEventMapper`] for the rules it must follow
/// and for who accounts for its memory.
///
/// State changes are made only to temporary state vectors owned by this
/// function, so an error never exposes a partially restored state. Side effects
/// of the mapper itself are not undone.
pub fn initialize_from_snapshot_or_replay<M>(
    config: &LedgerConfig,
    mapper: M,
) -> RestorationResult<RestorationOutcome, M::Error>
where
    M: LedgerEventMapper,
{
    restore_with(config, mapper, LIMITS)
}

fn restore_with<M>(
    config: &LedgerConfig,
    mapper: M,
    limits: ListLimits,
) -> RestorationResult<RestorationOutcome, M::Error>
where
    M: LedgerEventMapper,
{
    let tail = discover_ledger_tail(config)
        .map_err(RestorationError::Ledger)?
        .tail_lsn;

    let Some(tail_lsn) = tail else {
        return Ok(RestorationOutcome {
            state: StateVector::new(),
            final_lsn: None,
            source: RestorationSource::Empty,
            diagnostics: RestorationDiagnostics {
                tail_lsn: None,
                validation: SnapshotValidationCounters::default(),
                deltas_attempted: 0,
                deltas_applied: 0,
                fallback_reason: None,
            },
        });
    };

    let budget = Budget::discovery();
    let mut tracked =
        discover_with(config, &budget, limits, list_paths).map_err(RestorationError::Ledger)?;
    // Declared before `validation`, so the list is always freed before its charge.
    let mut account = tracked.validation_account();
    let filename_mismatch = tracked.filename_mismatch;
    let discovery = &mut tracked.discovery;
    let had_snapshot_files = !discovery.candidates.is_empty()
        || !discovery.rejected.is_empty()
        || discovery.rejections_omitted != 0;
    let mut validation = SnapshotValidationCounters {
        filename_mismatch,
        envelope_valid: discovery.candidates.len() as u64,
        rejections: std::mem::take(&mut discovery.rejected),
        rejections_omitted: discovery.rejections_omitted,
        ..SnapshotValidationCounters::default()
    };
    let mut validation_fallback = None;
    let mut selected = None;
    let replayer = LedgerStateReplayer::new(mapper);

    for held in tracked.into_candidates() {
        let candidate = &held.candidate;
        validation.candidates_checked += 1;

        if candidate.lsn > tail_lsn {
            account
                .push(
                    &mut validation.rejections,
                    RejectedSnapshot {
                        lsn: Some(candidate.lsn),
                        reason: RejectionReason::BeyondTail,
                    },
                )
                .map_err(RestorationError::Ledger)?;
            validation_fallback.get_or_insert(FallbackReason::SnapshotBeyondTail {
                lsn: candidate.lsn,
                tail: tail_lsn,
            });
            continue;
        }
        validation.lsn_in_range += 1;

        let state = match sovereign_core_asm::snapshot::decode(&candidate.payload) {
            Ok(state) => state,
            Err(_) => {
                account
                    .push(
                        &mut validation.rejections,
                        RejectedSnapshot {
                            lsn: Some(candidate.lsn),
                            reason: RejectionReason::DecodeFailed,
                        },
                    )
                    .map_err(RestorationError::Ledger)?;
                validation_fallback
                    .get_or_insert(FallbackReason::SnapshotDecodeFailed { lsn: candidate.lsn });
                continue;
            }
        };
        validation.payload_valid += 1;

        if compute_state_root_from_encoded(&candidate.payload) != candidate.header.state_root_hash {
            account
                .push(
                    &mut validation.rejections,
                    RejectedSnapshot {
                        lsn: Some(candidate.lsn),
                        reason: RejectionReason::RootMismatch,
                    },
                )
                .map_err(RestorationError::Ledger)?;
            validation_fallback
                .get_or_insert(FallbackReason::StateRootMismatch { lsn: candidate.lsn });
            continue;
        }
        // An internally consistent snapshot is only a cache. Compare against
        // the committed prefix before selecting it, even at the exact tail.
        let mut prefix = StateVector::new();
        let mut records = ReplayIterator::bootstrap_canonical(config.clone())
            .map_err(RestorationError::Ledger)?;
        let replay = replayer
            .replay_through(&mut records, &mut prefix, Some(candidate.lsn))
            .map_err(map_replay_error)?;
        if replay.final_lsn != Some(candidate.lsn) || prefix != state {
            account
                .push(
                    &mut validation.rejections,
                    RejectedSnapshot {
                        lsn: Some(candidate.lsn),
                        reason: RejectionReason::RootMismatch,
                    },
                )
                .map_err(RestorationError::Ledger)?;
            validation_fallback
                .get_or_insert(FallbackReason::StateRootMismatch { lsn: candidate.lsn });
            break;
        }
        validation.root_valid += 1;
        validation.selected = Some(candidate.lsn);
        selected = Some((candidate.lsn, state));
        break;
    }

    if let Some((checkpoint_lsn, mut state)) = selected {
        let diagnostics = RestorationDiagnostics {
            tail_lsn: Some(tail_lsn),
            validation,
            deltas_attempted: 0,
            deltas_applied: 0,
            fallback_reason: None,
        };

        if checkpoint_lsn == tail_lsn {
            return Ok(RestorationOutcome {
                state,
                final_lsn: Some(tail_lsn),
                source: RestorationSource::SnapshotAtTail {
                    checkpoint_lsn,
                    final_lsn: tail_lsn,
                },
                diagnostics,
            });
        }

        let mut records = ReplayIterator::from_checkpoint_canonical(config.clone(), checkpoint_lsn)
            .map_err(RestorationError::Ledger)?;
        let summary = replayer
            .replay(&mut records, &mut state)
            .map_err(map_replay_error)?;

        if summary.final_lsn != Some(tail_lsn) {
            return Err(RestorationError::ReplayTailMismatch {
                expected: tail_lsn,
                actual: summary.final_lsn,
            });
        }

        let deltas_applied = summary.records_applied as u64;
        let mut diagnostics = diagnostics;
        diagnostics.deltas_attempted = deltas_applied;
        diagnostics.deltas_applied = deltas_applied;

        return Ok(RestorationOutcome {
            state,
            final_lsn: summary.final_lsn,
            source: RestorationSource::SnapshotWithDeltas {
                checkpoint_lsn,
                deltas_applied,
                final_lsn: tail_lsn,
            },
            diagnostics,
        });
    }

    let fallback_reason = if !had_snapshot_files {
        FallbackReason::NoSnapshotsFound
    } else {
        validation_fallback.unwrap_or(FallbackReason::NoValidSnapshotsFound)
    };
    let mut state = StateVector::new();
    let mut records =
        ReplayIterator::bootstrap_canonical(config.clone()).map_err(RestorationError::Ledger)?;
    let summary = replayer
        .replay(&mut records, &mut state)
        .map_err(map_replay_error)?;

    if summary.final_lsn != Some(tail_lsn) {
        return Err(RestorationError::ReplayTailMismatch {
            expected: tail_lsn,
            actual: summary.final_lsn,
        });
    }

    Ok(RestorationOutcome {
        state,
        final_lsn: summary.final_lsn,
        source: RestorationSource::FullReplay {
            final_lsn: tail_lsn,
        },
        diagnostics: RestorationDiagnostics {
            tail_lsn: Some(tail_lsn),
            validation,
            deltas_attempted: 0,
            deltas_applied: 0,
            fallback_reason: Some(fallback_reason),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain_integration::MappedLedgerWrite;
    use crate::snapshot::{
        write_snapshot_with_root, LedgerSnapshotManager, LEGACY_SNAPSHOT_HEADER_LEN,
        SNAPSHOT_FORMAT_VERSION,
    };
    use crate::state_root::compute_state_root_from_encoded;
    use crate::{EventRecord, EventType, LedgerAppendEngine};
    use sovereign_core_asm::state::StateCoordinate;
    use std::fs;

    #[derive(Debug, PartialEq, Eq)]
    struct MappingError;

    struct FixedMapper {
        coordinate: StateCoordinate,
    }

    impl LedgerEventMapper for FixedMapper {
        type Error = MappingError;

        fn map<'payload>(
            &self,
            event: &EventRecord<'payload>,
        ) -> Result<MappedLedgerWrite<'payload>, Self::Error> {
            Ok(MappedLedgerWrite::new(self.coordinate, event.payload))
        }
    }

    fn test_config(name: &str) -> LedgerConfig {
        let path =
            std::env::temp_dir().join(format!("sovereign_restore_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        let mut config = LedgerConfig::new(path);
        config.max_segment_size = 4096 * 4;
        config.max_record_payload_size = 4096;
        config
    }

    fn mapper() -> FixedMapper {
        FixedMapper {
            coordinate: StateCoordinate::new(7).unwrap(),
        }
    }

    fn append(config: &LedgerConfig, payloads: &[&[u8]]) {
        let mut engine = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        for payload in payloads {
            engine.append(EventType::RegistryMutation, payload).unwrap();
        }
        engine.flush().unwrap();
    }

    fn write_legacy_state_snapshot(config: &LedgerConfig, lsn: Lsn, state: &StateVector) {
        let payload = sovereign_core_asm::snapshot::encode(state);
        let root = compute_state_root_from_encoded(&payload);
        let payload_len = u32::try_from(payload.len()).unwrap();
        let mut header = [0_u8; LEGACY_SNAPSHOT_HEADER_LEN];
        header[0..8].copy_from_slice(&lsn.get().to_be_bytes());
        header[8..40].copy_from_slice(&root);
        header[40..44].copy_from_slice(&payload_len.to_be_bytes());
        let checksum =
            ::crc32c::crc32c_append(crate::checksum::crc32c(&header), &payload).to_be_bytes();

        let mut bytes = Vec::with_capacity(header.len() + payload.len() + checksum.len());
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&checksum);
        fs::write(
            config.storage_root.join(format!("{:016x}.snap", lsn.get())),
            bytes,
        )
        .unwrap();
    }

    #[test]
    fn os5_sv10_sv11_prefix_and_replay_lifetimes() {
        struct Observe<'a>(&'a std::cell::RefCell<Vec<(u64, usize)>>);
        impl LedgerEventMapper for Observe<'_> {
            type Error = MappingError;
            fn map<'p>(
                &self,
                event: &EventRecord<'p>,
            ) -> Result<MappedLedgerWrite<'p>, Self::Error> {
                self.0
                    .borrow_mut()
                    .push((event.lsn.get(), crate::snapshot::LIVE.get()));
                mapper().map(event)
            }
        }
        for valid in [true, false] {
            let cfg = test_config(if valid { "sv10_delta" } else { "sv11_full" });
            append(&cfg, &[b"first", b"second", b"third"]);
            let mut state = StateVector::new();
            let coord = StateCoordinate::new(7).unwrap();
            state.write(coord, b"first").unwrap();
            write_snapshot_with_root(&cfg, Lsn(0), &state).unwrap();
            let mut live = sovereign_core_asm::snapshot::encode(&state).len();
            if valid {
                state.write(coord, b"second").unwrap();
            }
            write_snapshot_with_root(&cfg, Lsn(1), &state).unwrap();
            live += sovereign_core_asm::snapshot::encode(&state).len();
            let records = std::cell::RefCell::new(Vec::new());
            let out = initialize_from_snapshot_or_replay(&cfg, Observe(&records)).unwrap();
            assert_eq!(out.diagnostics.validation.selected, valid.then_some(Lsn(1)));
            let mut expected = vec![(0, live), (1, live)];
            if !valid {
                expected.extend([(0, 0), (1, 0)]);
            }
            expected.push((2, 0));
            assert_eq!(records.into_inner(), expected);
            assert_eq!(out.state.get(coord).read_bytes(), b"third");
            fs::remove_dir_all(&cfg.storage_root).unwrap();
            fs::remove_file(cfg.storage_root.with_extension("trusted-history")).unwrap();
        }
    }
    #[test]
    fn empty_ledger_returns_empty_state() {
        let config = test_config("empty");
        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();

        assert_eq!(outcome.final_lsn, None);
        assert_eq!(outcome.source, RestorationSource::Empty);
        assert_eq!(outcome.diagnostics.tail_lsn, None);
    }

    #[test]
    fn no_snapshot_replays_from_genesis() {
        let config = test_config("genesis");
        append(&config, &[b"first", b"second"]);

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();
        let coordinate = StateCoordinate::new(7).unwrap();

        assert_eq!(outcome.final_lsn, Some(Lsn(1)));
        assert_eq!(outcome.state.get(coordinate).read_bytes(), b"second");
        assert_eq!(
            outcome.source,
            RestorationSource::FullReplay { final_lsn: Lsn(1) }
        );
        assert_eq!(
            outcome.diagnostics.fallback_reason,
            Some(FallbackReason::NoSnapshotsFound)
        );
    }

    #[test]
    fn snapshot_at_tail_needs_no_replay() {
        let config = test_config("snapshot_at_tail");
        append(&config, &[b"checkpoint"]);
        let coordinate = StateCoordinate::new(7).unwrap();
        let mut snapshot_state = StateVector::new();
        snapshot_state.write(coordinate, b"checkpoint").unwrap();
        write_snapshot_with_root(&config, Lsn(0), &snapshot_state).unwrap();

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();

        assert_eq!(outcome.state, snapshot_state);
        assert_eq!(
            outcome.source,
            RestorationSource::SnapshotAtTail {
                checkpoint_lsn: Lsn(0),
                final_lsn: Lsn(0),
            }
        );
        assert_eq!(outcome.diagnostics.validation.selected, Some(Lsn(0)));
    }

    #[test]
    fn legacy_snapshot_at_tail_remains_a_valid_recovery_source() {
        let config = test_config("legacy_snapshot_at_tail");
        append(&config, &[b"legacy-checkpoint"]);
        let coordinate = StateCoordinate::new(7).unwrap();
        let mut snapshot_state = StateVector::new();
        snapshot_state
            .write(coordinate, b"legacy-checkpoint")
            .unwrap();
        write_legacy_state_snapshot(&config, Lsn(0), &snapshot_state);

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();

        assert_eq!(outcome.state, snapshot_state);
        assert_eq!(
            outcome.source,
            RestorationSource::SnapshotAtTail {
                checkpoint_lsn: Lsn(0),
                final_lsn: Lsn(0),
            }
        );
    }

    #[test]
    fn snapshot_plus_deltas_matches_genesis_replay() {
        let config = test_config("snapshot_deltas");
        append(&config, &[b"checkpoint", b"delta-one", b"delta-two"]);
        let coordinate = StateCoordinate::new(7).unwrap();
        let mut snapshot_state = StateVector::new();
        snapshot_state.write(coordinate, b"checkpoint").unwrap();
        write_snapshot_with_root(&config, Lsn(0), &snapshot_state).unwrap();

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();

        assert_eq!(outcome.state.get(coordinate).read_bytes(), b"delta-two");
        assert_eq!(
            outcome.source,
            RestorationSource::SnapshotWithDeltas {
                checkpoint_lsn: Lsn(0),
                deltas_applied: 2,
                final_lsn: Lsn(2),
            }
        );
        assert_eq!(outcome.diagnostics.deltas_applied, 2);
    }

    #[test]
    fn invalid_root_falls_back_to_genesis() {
        let config = test_config("invalid_root");
        append(&config, &[b"ledger-state"]);
        let payload = sovereign_core_asm::snapshot::encode(&StateVector::new());
        LedgerSnapshotManager::write_snapshot(&config, Lsn(0), [0; 32], &payload).unwrap();

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();
        let coordinate = StateCoordinate::new(7).unwrap();

        assert_eq!(outcome.state.get(coordinate).read_bytes(), b"ledger-state");
        assert_eq!(
            outcome.diagnostics.fallback_reason,
            Some(FallbackReason::StateRootMismatch { lsn: Lsn(0) })
        );
        assert!(outcome
            .diagnostics
            .validation
            .rejections
            .iter()
            .any(|rejected| rejected.reason == RejectionReason::RootMismatch));
    }

    #[test]
    fn unknown_snapshot_version_falls_back_to_genesis() {
        let config = test_config("unknown_version_fallback");
        append(&config, &[b"authoritative-ledger-state"]);
        let path = write_snapshot_with_root(&config, Lsn(0), &StateVector::new()).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[4..6].copy_from_slice(&(SNAPSHOT_FORMAT_VERSION + 1).to_be_bytes());
        fs::write(path, bytes).unwrap();

        let outcome = initialize_from_snapshot_or_replay(&config, mapper()).unwrap();
        let coordinate = StateCoordinate::new(7).unwrap();

        assert_eq!(
            outcome.state.get(coordinate).read_bytes(),
            b"authoritative-ledger-state"
        );
        assert_eq!(
            outcome.source,
            RestorationSource::FullReplay { final_lsn: Lsn(0) }
        );
        assert_eq!(
            outcome.diagnostics.fallback_reason,
            Some(FallbackReason::NoValidSnapshotsFound)
        );
        assert!(outcome
            .diagnostics
            .validation
            .rejections
            .contains(&RejectedSnapshot {
                lsn: Some(Lsn(0)),
                reason: RejectionReason::UnsupportedVersion,
            }));
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use crate::domain_integration::MappedLedgerWrite;
    use crate::snapshot::fixtures::{legacy, Dir};
    use crate::snapshot::trace::{self, Event, Fault};
    use crate::snapshot::{snapshot_candidates_descending, write_snapshot_with_root, LIVE};
    use crate::{EventRecord, EventType, LedgerAppendEngine, LedgerError};
    use sovereign_core_asm::state::StateCoordinate;
    use std::cell::RefCell;
    use std::path::Path;

    /// Records each call as (LSN, charged list bytes, live payload bytes).
    #[derive(Default)]
    struct Observe {
        calls: RefCell<Vec<(u64, usize, usize)>>,
        fail_on: Option<usize>, // mapper call number, from 1
    }
    impl LedgerEventMapper for &Observe {
        type Error = ();
        fn map<'p>(&self, event: &EventRecord<'p>) -> Result<MappedLedgerWrite<'p>, ()> {
            let mut calls = self.calls.borrow_mut();
            calls.push((event.lsn.get(), trace::live(), LIVE.get()));
            if self.fail_on == Some(calls.len()) {
                return Err(());
            }
            Ok(MappedLedgerWrite::new(slot(), event.payload))
        }
    }
    /// A state is about 68 KiB, so results are boxed. Tests must fit the default
    /// test-thread stack.
    type Restored = RestorationResult<Box<RestorationOutcome>, ()>;
    type Run = (Restored, Vec<(u64, usize, usize)>);

    fn slot() -> StateCoordinate {
        StateCoordinate::new(7).unwrap()
    }
    fn state(data: &[u8]) -> StateVector {
        let mut state = StateVector::new();
        state.write(slot(), data).unwrap();
        state
    }
    fn ledger(name: &str, payloads: &[&[u8]]) -> Dir {
        let dir = Dir::new(name);
        let mut engine = LedgerAppendEngine::bootstrap(dir.0.clone()).unwrap();
        for payload in payloads {
            engine.append(EventType::RegistryMutation, payload).unwrap();
        }
        engine.flush().unwrap();
        dir
    }
    fn run_with(dir: &Dir, limits: (usize, usize), observe: Observe) -> Run {
        let limits = ListLimits::new(limits.0, limits.1);
        let out = restore_with(&dir.0, &observe, limits).map(Box::new);
        // Every exit, successful or not, leaves both accounts at zero.
        assert_eq!((trace::live(), LIVE.get()), (0, 0));
        (out, observe.calls.into_inner())
    }
    fn run(dir: &Dir, limits: (usize, usize)) -> Run {
        trace::reset();
        run_with(dir, limits, Observe::default())
    }
    fn failing(dir: &Dir, limits: (usize, usize), request: usize) -> Run {
        trace::reset();
        trace::fail(request, Fault::Reservation);
        run_with(dir, limits, Observe::default())
    }
    fn refused() -> Restored {
        Err(RestorationError::Ledger(
            LedgerError::SnapshotListStorageRefused,
        ))
    }
    fn total(validation: &SnapshotValidationCounters) -> u64 {
        validation.rejections.len() as u64 + validation.rejections_omitted
    }
    /// The outcome without the stored details that truncation may change.
    fn facts(mut out: Box<RestorationOutcome>) -> Box<RestorationOutcome> {
        out.diagnostics.validation.rejections.clear();
        out.diagnostics.validation.rejections_omitted = 0;
        out
    }

    #[test]
    fn os5_bv13_bv14_truncation_changes_only_the_details() {
        // Names and empty files are rejected in discovery. Every candidate then
        // fails: beyond the tail, undecodable, or with a wrong root.
        let dir = ledger("13", &[b"one", b"two", b"three"]);
        let mut paths = Vec::new();
        for n in 0..4 {
            paths.push(dir.bad_name(n));
            paths.push(dir.empty(100 + n));
        }
        dir.valid(9);
        dir.valid(2);
        let payload = sovereign_core_asm::snapshot::encode(&state(b"two"));
        dir.snap(1, &legacy(1, [0; 32], &payload));
        let (full, _) = run(&dir, (3, 20));
        let full = full.unwrap();
        let (cut, _) = run(&dir, (3, 5));
        let cut = cut.unwrap();

        let v = &cut.diagnostics.validation;
        assert_eq!((v.rejections.len(), v.rejections_omitted), (5, 6));
        let reasons: Vec<_> = v.rejections[2..].iter().map(|r| r.reason).collect();
        assert_eq!(
            reasons,
            [
                RejectionReason::BeyondTail,
                RejectionReason::DecodeFailed,
                RejectionReason::RootMismatch
            ]
        );
        assert_eq!((v.filename_mismatch, v.envelope_valid), (4, 3));
        assert_eq!(full.diagnostics.validation.rejections_omitted, 0);
        assert_eq!((total(v), total(&full.diagnostics.validation)), (11, 11));
        assert_eq!(
            cut.diagnostics.fallback_reason,
            Some(FallbackReason::SnapshotBeyondTail {
                lsn: Lsn(9),
                tail: Lsn(2)
            })
        );
        assert_eq!(cut.state, state(b"three"));
        assert_eq!(facts(cut), facts(full));

        // `filename_mismatch` can exceed the whole stored list.
        for path in paths {
            std::fs::remove_file(path).unwrap();
        }
        for n in 0..9 {
            dir.bad_name(n);
        }
        let v = run(&dir, (3, 4)).0.unwrap().diagnostics.validation;
        assert_eq!((v.filename_mismatch, v.rejections.len()), (9, 4));
    }

    #[test]
    fn os5_bv15_prefix_mismatch_ends_selection() {
        let dir = ledger("15", &[b"one", b"two"]);
        write_snapshot_with_root(&dir.0, Lsn(0), &state(b"one")).unwrap(); // usable
        write_snapshot_with_root(&dir.0, Lsn(1), &state(b"wrong")).unwrap();
        for n in 0..3 {
            dir.empty(10 + n);
        }
        let (full, full_calls) = run(&dir, (2, 9));
        let (cut, calls) = run(&dir, (2, 3));
        let (full, cut) = (full.unwrap(), cut.unwrap());
        assert_eq!(cut.diagnostics.validation.candidates_checked, 1);
        assert_eq!(cut.diagnostics.validation.rejections_omitted, 2);
        assert_eq!(
            cut.source,
            RestorationSource::FullReplay { final_lsn: Lsn(1) }
        );
        let order = |calls: &[(u64, usize, usize)]| calls.iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(order(&calls), [0, 1, 0, 1]);
        assert_eq!(order(&full_calls), order(&calls));
        assert_eq!(facts(cut), facts(full));
    }

    #[test]
    fn os5_bv16_rejections_alone_count_as_snapshot_files() {
        let dir = ledger("16", &[b"one"]);
        let reason = |dir: &Dir| {
            let out = run(dir, (1, 2)).0.unwrap();
            out.diagnostics.fallback_reason
        };
        assert_eq!(reason(&dir), Some(FallbackReason::NoSnapshotsFound));
        for n in 0..3 {
            dir.empty(n);
            assert_eq!(reason(&dir), Some(FallbackReason::NoValidSnapshotsFound));
        }
    }

    #[test]
    fn os5_bv12_bv19_bv20a_selection_and_lifetimes() {
        let dir = ledger("12", &[b"one", b"two", b"three"]);
        write_snapshot_with_root(&dir.0, Lsn(0), &state(b"one")).unwrap();
        write_snapshot_with_root(&dir.0, Lsn(1), &state(b"two")).unwrap();
        for bad in [0, 1, 2, 4] {
            if bad > 0 {
                dir.empty(20 + bad);
                dir.empty(30 + bad);
            }
            let (out, calls) = run(&dir, (2, 4));
            let out = out.unwrap();
            assert_eq!(out.diagnostics.validation.selected, Some(Lsn(1)));
            assert_eq!(out.state, state(b"three"));
            // One request for candidates, one if any rejection is stored: none
            // is added by validation, with or without truncation.
            assert_eq!(trace::requests(), 1 + usize::from(bad > 0));
            // Both candidate slots stay charged through prefix replay, and are
            // released before the delta. Only the rejection list remains.
            let rejections = if bad > 0 { 4 * 24 } else { 0 };
            let lists: Vec<_> = calls.iter().map(|c| (c.0, c.1)).collect();
            let whole = 2 * 80 + rejections;
            assert_eq!(lists, [(0, whole), (1, whole), (2, rejections)]);
            assert!(calls[0].2 > 0 && calls[2].2 == 0);
        }
    }

    #[test]
    fn os5_bv18_bv20a_charge_transfer_and_spare_capacity() {
        let dir = ledger("18", &[b"one"]);
        for n in 1..=3 {
            dir.valid(n); // beyond the tail
        }
        dir.empty(9);
        let out = run(&dir, (4, 8)).0.unwrap();
        assert_eq!(out.diagnostics.validation.rejections.len(), 4);
        assert_eq!(out.diagnostics.validation.rejections.capacity(), 4);
        // Both lists were charged once, in either listing order. Validation
        // used the spare slots, then candidates and rejections were released.
        assert_eq!((trace::requests(), trace::peak()), (2, 416));
        let events = trace::events();
        assert_eq!(
            events[events.len() - 2..],
            [Event::Release(96), Event::Release(0)]
        );
        let charges = events.iter().filter(|e| matches!(e, Event::Charge(_)));
        assert_eq!(charges.count(), 2);

        // Candidates are released before full replay in the same way.
        let (_, calls) = run(&dir, (4, 8));
        assert_eq!(calls, [(0, 96, 0)]);

        // No candidates at all, and no snapshot files at all.
        let empty = ledger("18e", &[b"one"]);
        assert_eq!(run(&empty, (4, 8)).1, [(0, 0, 0)]);
        assert_eq!(trace::events(), []);
        empty.empty(1);
        assert_eq!(run(&empty, (4, 8)).1, [(0, 96, 0)]);
    }

    #[test]
    fn os5_bv9b_validation_growth_uses_real_capacities() {
        // C = 4, J = 9, D = 5: five stored entries hold eight slots, and four
        // validation entries need the ninth.
        let dir = ledger("9v", &[b"one"]);
        for n in 1..=4 {
            dir.valid(n);
            dir.empty(10 + n);
        }
        dir.empty(20);
        let v = run(&dir, (4, 9)).0.unwrap().diagnostics.validation;
        assert_eq!((v.rejections.len(), v.rejections.capacity()), (9, 9));
        assert_eq!(trace::peak(), 728);
    }

    #[test]
    fn os5_bv4_bv17a_snapshot_after_truncation_is_selected() {
        let payloads: [&[u8]; 6] = [b"a", b"b", b"c", b"d", b"e", b"f"];
        let dir = ledger("17a", &payloads);
        for n in 0..5 {
            dir.empty(n);
        }
        // Observe the real listing, then put the snapshot in the last file it
        // reaches. Rewriting a file keeps its directory entry.
        let listing = || -> Vec<u64> {
            list_paths(&dir.0.storage_root)
                .unwrap()
                .map(|path| path.unwrap())
                .filter(|path| path.extension().is_some_and(|e| e == "snap"))
                .map(|path| {
                    let stem = path.file_stem().unwrap().to_str().unwrap();
                    u64::from_str_radix(stem, 16).unwrap()
                })
                .collect()
        };
        let order = listing();
        let last = order[4];
        let saved = state(payloads[last as usize]);
        let payload = sovereign_core_asm::snapshot::encode(&saved);
        let root = compute_state_root_from_encoded(&payload);
        dir.snap(last, &legacy(last, root, &payload));
        assert_eq!(listing(), order);

        // C = 1, J = 3, D = 2: four rejections come first, and two are omitted.
        let (cut, calls) = run(&dir, (1, 3));
        let cut = cut.unwrap();
        // This operation's own record: every omission precedes the first
        // candidate storage, so the snapshot was reached after truncation.
        let events = trace::events();
        let at = |event: Event| events.iter().position(|e| *e == event).unwrap();
        let candidate = Event::Request {
            element: 80,
            old: 0,
            new: 1,
        };
        assert!(at(Event::Omitted(1)) < at(Event::Omitted(2)));
        assert!(at(Event::Omitted(2)) < at(candidate));

        let v = &cut.diagnostics.validation;
        assert_eq!((v.selected, v.root_valid), (Some(Lsn(last)), 1));
        assert_eq!((v.rejections.len(), v.rejections_omitted), (2, 2));
        let stored: Vec<_> = v.rejections.iter().map(|r| r.lsn.unwrap().get()).collect();
        assert_eq!(stored, order[..2]);
        assert_eq!(
            cut.source,
            RestorationSource::SnapshotWithDeltas {
                checkpoint_lsn: Lsn(last),
                deltas_applied: 5 - last,
                final_lsn: Lsn(5),
            }
        );
        // The prefix, then only the deltas. Never a full replay.
        let replayed: Vec<_> = calls.iter().map(|c| c.0).collect();
        assert_eq!(replayed, (0..=5).collect::<Vec<_>>());
        assert_eq!(cut.state, state(b"f"));
        let full = run(&dir, (1, 9)).0.unwrap();
        assert_eq!(full.diagnostics.validation.rejections_omitted, 0);
        assert_eq!(facts(cut), facts(full));

        // B-V4 at the same reduced limit: one more valid envelope is refused,
        // although the usable snapshot is still there.
        dir.valid(order[0]);
        let limit = RestorationError::Ledger(LedgerError::SnapshotCandidateLimitReached);
        assert_eq!(run(&dir, (1, 3)), (Err(limit), vec![]));
    }

    #[test]
    fn os5_bv10_validation_replacement_refusals() {
        // C = 4, J = 9, D = 5. Six rejections, so one is omitted in discovery.
        // Four candidates beyond the tail then fill slots six to nine.
        let dir = ledger("10v", &[b"one"]);
        for n in 1..=4 {
            dir.valid(n);
        }
        for n in 10..16 {
            dir.empty(n);
        }
        let healthy = run(&dir, (4, 9)).0.unwrap().diagnostics.validation;
        assert_eq!(
            (healthy.rejections.len(), healthy.rejections_omitted),
            (9, 1)
        );
        let stored = [1, 2, 3, 4].map(Event::Stored);
        assert_eq!(trace::outcomes(), stored);

        for fault in [Fault::Reservation, Fault::Capacity] {
            trace::reset();
            trace::fail(4, fault);
            let out = run_with(&dir, (4, 9), Observe::default());
            // No state is returned, and the mapper never ran.
            assert_eq!(out, (refused(), vec![]), "{fault:?}");
            let events = trace::events();
            let request = Event::Request {
                element: 24,
                old: 8,
                new: 9,
            };
            let at = events.iter().position(|e| *e == request).unwrap();
            assert_eq!(
                events[at + 1..],
                [
                    Event::Charge(320 + 192 + 216),
                    Event::Reserve(9),
                    // Only the replacement is released. Both old lists are still
                    // charged when the refusal is recorded, until cleanup.
                    Event::Release(320 + 192),
                    Event::Refused(4),
                    Event::Release(192),
                    Event::Release(0),
                ],
                "{fault:?}"
            );
            let omitted = |e: &&Event| matches!(e, Event::Omitted(_));
            let omitted: Vec<_> = events.iter().filter(omitted).collect();
            assert_eq!(omitted, [&Event::Omitted(1)]);
            let mut outcomes = stored;
            outcomes[3] = Event::Refused(4);
            assert_eq!(trace::outcomes(), outcomes);
            assert_eq!((trace::live(), trace::peak(), LIVE.get()), (0, 728, 0));
        }
    }

    #[test]
    fn os5_bv20b_bv22b_failures_before_the_mapper() {
        let limit = RestorationError::Ledger(LedgerError::SnapshotCandidateLimitReached);
        let dir = ledger("20b", &[b"one"]);
        dir.valid(1);
        dir.valid(2);
        assert_eq!(run(&dir, (1, 2)), (Err(limit), vec![]));
        assert_eq!(failing(&dir, (2, 4), 1), (refused(), vec![])); // discovery
                                                                   // The second request is the first validation entry (beyond the tail).
        assert_eq!(failing(&dir, (2, 4), 2), (refused(), vec![]));
        assert_eq!(trace::requests(), 2);

        let dir = ledger("20d", &[b"one"]);
        dir.valid(0); // does not decode
        assert_eq!(failing(&dir, (2, 4), 2), (refused(), vec![]));
        assert_eq!(
            trace::events()[4..],
            [
                Event::Request {
                    element: 24,
                    old: 0,
                    new: 4
                },
                Event::Charge(160 + 96),
                Event::Reserve(4),
                Event::Release(160),
                Event::Refused(2),
                Event::Release(0),
            ]
        );

        let dir = ledger("20r", &[b"one"]);
        let payload = sovereign_core_asm::snapshot::encode(&state(b"one"));
        dir.snap(0, &legacy(0, [0; 32], &payload)); // wrong root
        assert_eq!(failing(&dir, (2, 4), 2), (refused(), vec![]));
        let healthy = run(&dir, (2, 4)).0.unwrap();
        let v = healthy.diagnostics.validation;
        assert_eq!((v.payload_valid, v.root_valid), (1, 0));
    }

    #[test]
    fn os5_bv20c_bv20d_failures_after_the_mapper_ran() {
        let dir = ledger("20c", &[b"one", b"two", b"three"]);
        write_snapshot_with_root(&dir.0, Lsn(1), &state(b"wrong")).unwrap();
        let (out, calls) = failing(&dir, (2, 4), 2); // the prefix-mismatch entry
        assert_eq!((out, calls.len()), (refused(), 2));

        // Mapper errors: in the prefix, then in full replay after a mismatch.
        let map = |dir: &Dir, call| {
            trace::reset();
            let fail_on = Some(call);
            let observe = Observe {
                fail_on,
                ..Observe::default()
            };
            let (out, calls) = run_with(dir, (2, 4), observe);
            assert_eq!(out, Err(RestorationError::Mapping(())));
            calls.iter().map(|c| c.0).collect::<Vec<_>>()
        };
        assert_eq!(map(&dir, 1), [0]);
        assert_eq!(map(&dir, 4), [0, 1, 0, 1]);
        std::fs::remove_file(dir.0.storage_root.join("0000000000000001.snap")).unwrap();
        write_snapshot_with_root(&dir.0, Lsn(1), &state(b"two")).unwrap();
        assert_eq!(map(&dir, 3), [0, 1, 2]); // the delta

        // A mapped record that does not fit its slot fails after two mappings.
        let long = [1; sovereign_core_asm::state::STATE_SLOT_CAPACITY + 1];
        let dir = ledger("20s", &[b"one", &long]);
        write_snapshot_with_root(&dir.0, Lsn(0), &state(b"one")).unwrap();
        dir.empty(9);
        let (out, calls) = run(&dir, (2, 4));
        assert!(matches!(out, Err(RestorationError::StateApplication(_))));
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn os5_bv27a_bv27d_bypass_and_earlier_tail_failure() {
        let dir = Dir::new("27r");
        dir.valid(0);
        dir.valid(1);
        dir.empty(2);
        let out = run(&dir, (1, 2)).0.unwrap(); // over the limit, but no ledger
        assert_eq!(out.source, RestorationSource::Empty);
        assert_eq!(
            out.diagnostics.validation,
            SnapshotValidationCounters::default()
        );
        assert_eq!(trace::events(), []);

        let dir = ledger("27t", &[b"one"]);
        #[cfg(unix)]
        let odd = std::os::unix::ffi::OsStringExt::from_vec(b"\xff.snap".to_vec());
        #[cfg(windows)]
        let odd = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[
            0xD800, 0x2E, 0x73, 0x6E, 0x61, 0x70,
        ]);
        let odd: std::ffi::OsString = odd;
        std::fs::write(dir.0.storage_root.join(Path::new(&odd)), b"").unwrap();
        let direct = snapshot_candidates_descending(&dir.0).unwrap();
        assert!(direct.is_empty() && direct.rejected.is_empty());
        assert_eq!(direct.rejections_omitted, 0);
        let error = RestorationError::Ledger(LedgerError::SegmentCorrupted);
        assert_eq!(run(&dir, (1, 2)), (Err(error), vec![]));
    }

    #[test]
    fn os5_bv30_restoration_refuses_counter_overflow() {
        let dir = ledger("30r", &[b"one"]);
        dir.bad_name(0);
        dir.bad_name(1);
        for seeds in [(u64::MAX, 0), (0, u64::MAX - 1)] {
            trace::reset();
            trace::seeds(seeds.0, seeds.1);
            let out = run_with(&dir, (1, 2), Observe::default());
            assert_eq!(out, (refused(), vec![]));
        }
    }

    #[test]
    fn os5_bv4_bv9a_bv13_bv26_production_peak_and_publication_gap() {
        let dir = ledger("9a", &[b"one"]);
        write_snapshot_with_root(&dir.0, Lsn(0), &state(b"one")).unwrap(); // the oldest
        for n in 1..2_048 {
            dir.valid(n); // beyond the tail
        }
        for n in 0..2_048 {
            dir.bad_name(n);
        }
        trace::reset();
        let observe = Observe::default();
        let out = initialize_from_snapshot_or_replay(&dir.0, &observe).unwrap();
        let v = &out.diagnostics.validation;
        assert_eq!(v.selected, Some(Lsn(0)));
        assert_eq!(v.rejections.len(), 4_095);
        assert_eq!((v.rejections_omitted, v.filename_mismatch), (0, 2_048));
        assert_eq!(trace::peak(), 311_296);
        // Candidate storage, then the old and new rejection storage together.
        let events = trace::events();
        let growth = events
            .iter()
            .position(|e| *e == Event::Charge(311_296))
            .unwrap();
        assert_eq!(
            events[growth - 1..growth + 3],
            [
                Event::Request {
                    element: 24,
                    old: 2_048,
                    new: 4_096
                },
                Event::Charge(311_296),
                Event::Reserve(4_096),
                Event::Release(262_144),
            ]
        );
        assert_eq!(observe.calls.borrow()[0].1, 262_144); // prefix replay
        assert_eq!((trace::live(), LIVE.get()), (0, 0));

        // The gap stays open: the writer accepts one more, and the next
        // restoration refuses. About 170 KiB in all, far below the byte limit.
        crate::LedgerSnapshotManager::write_snapshot(&dir.0, Lsn(2_048), [0; 32], b"").unwrap();
        assert_eq!(
            initialize_from_snapshot_or_replay(&dir.0, &Observe::default()),
            Err(RestorationError::Ledger(
                LedgerError::SnapshotCandidateLimitReached
            ))
        );
        assert_eq!((trace::live(), LIVE.get()), (0, 0));
    }

    #[test]
    fn os5_bv13_production_lists_exactly_full() {
        let dir = ledger("13p", &[b"one"]);
        for n in 1..=2_048 {
            dir.valid(n);
        }
        for n in 0..2_051 {
            dir.bad_name(n);
        }
        let out = initialize_from_snapshot_or_replay(&dir.0, &Observe::default()).unwrap();
        let v = &out.diagnostics.validation;
        assert_eq!((v.rejections.len(), v.rejections_omitted), (4_096, 3));
        assert_eq!((v.filename_mismatch, total(v)), (2_051, 4_099));
        let beyond = |r: &&RejectedSnapshot| r.reason == RejectionReason::BeyondTail;
        assert_eq!(v.rejections.iter().filter(beyond).count(), 2_048);
        assert_eq!(trace::peak(), 311_296);
        assert_eq!((trace::live(), LIVE.get()), (0, 0));
    }
}
