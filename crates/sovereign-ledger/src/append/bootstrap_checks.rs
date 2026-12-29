//! Append startup checks A-V1, A-V2, A-V4 to A-V7 and A-V11.
//!
//! Every fixture uses ordinary files. "synthetic" in a test name means that a
//! metadata outcome was made up by the accepted C1 hook. No test here runs two
//! writers, so none is evidence about concurrent changes.
use super::*;
use crate::scan::checks::{counting, failing, record, Ledger, Paths};
use crate::scan::Observation;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use LedgerError::{
    CommittedHistoryMissing, InvalidChecksum, SegmentCorrupted, SegmentResourceRefused,
};

const HISTORY: &str = "records.trusted-history";

/// Every name under the fixture, with file bytes, or `None` for a folder.
type State = BTreeMap<String, Option<Vec<u8>>>;

fn state(ledger: &Ledger) -> State {
    fn visit(dir: &Path, prefix: &str, out: &mut State) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{prefix}{}", entry.file_name().to_str().unwrap());
            if entry.file_type().unwrap().is_dir() {
                visit(&entry.path(), &format!("{name}/"), out);
                out.insert(name, None);
            } else {
                out.insert(name, Some(fs::read(entry.path()).unwrap()));
            }
        }
    }
    let mut out = State::new();
    visit(&ledger.dir, "", &mut out);
    out
}

fn names(state: &State) -> Vec<&str> {
    state.keys().map(String::as_str).collect()
}

/// One startup, with the state immediately before and after it.
fn startup(ledger: &Ledger) -> (State, Result<LedgerAppendEngine, LedgerError>, State) {
    let before = state(ledger);
    let result = LedgerAppendEngine::bootstrap(ledger.config.clone());
    let after = state(ledger);
    (before, result, after)
}

const SEGMENT_0: &str = "records/0000000000000000.seg";
const SEGMENT_1: &str = "records/0000000000000001.seg";

/// One valid record, its history entry, and an empty segment 1.
fn empty_final(name: &str) -> Ledger {
    let ledger = Ledger::dense(name, 1);
    ledger.segment(1, b"");
    ledger
}

fn assert_empty_final(before: &State) {
    assert_eq!(names(before), ["records", HISTORY, SEGMENT_0, SEGMENT_1]);
    assert_eq!(before[SEGMENT_1].as_deref(), Some(&b""[..]));
}

#[test]
fn os5_append_v01_refusal_at_the_final_count_keeps_the_empty_segment() {
    let ledger = empty_final("append-v01-surplus");
    ledger.history(2);
    let (before, result, after) = startup(&ledger);
    assert_empty_final(&before);
    assert_eq!(result.err(), Some(CommittedHistoryMissing));
    assert_eq!(after, before);
}

#[test]
fn os5_append_v01_refusal_on_a_record_keeps_the_empty_segment() {
    let ledger = empty_final("append-v01-checksum");
    let mut bytes = record(0, b"event");
    *bytes.last_mut().unwrap() ^= 1;
    ledger.segment(0, &bytes);
    let (before, result, after) = startup(&ledger);
    assert_empty_final(&before);
    assert_eq!(result.err(), Some(InvalidChecksum));
    assert_eq!(after, before);
}

#[test]
fn os5_append_v01_control_removes_the_empty_segment() {
    let ledger = empty_final("append-v01-control");
    let (before, result, after) = startup(&ledger);
    assert_empty_final(&before);
    let mut engine = result.unwrap();
    assert_eq!(engine.next_lsn(), Lsn(1));
    let mut expected = before;
    expected.remove(SEGMENT_1);
    assert_eq!(after, expected);
    // Separate from the check above: the freed name is usable.
    assert_eq!(engine.append(EventType::RegistryMutation, b"x"), Ok(Lsn(1)));
}

#[test]
fn os5_append_v02_highest_base() {
    let highest = |ledger: &Ledger| highest_segment_strict(&ledger.config);
    let none = Ledger::new("append-v02-none");
    assert_eq!(highest(&none), Ok(None));
    fs::remove_dir(&none.config.storage_root).unwrap();
    assert_eq!(highest(&none), Ok(None));
    assert_eq!(highest(&Ledger::dense("append-v02-1", 1)), Ok(Some(Lsn(0))));
    let many = Ledger::dense("append-v02-21", 21);
    assert_eq!(highest(&many), Ok(Some(Lsn(20))));
    fs::write(many.config.storage_root.join("zzzz.txt"), b"x").unwrap();
    fs::create_dir(many.path(99)).unwrap();
    assert_eq!(highest(&many), Ok(Some(Lsn(20))));
    many.segment(40, b"");
    assert_eq!(highest(&many), Ok(Some(Lsn(40))));
    let large = Ledger::dense("append-v02-2000", 2_000);
    assert_eq!(highest(&large), Ok(Some(Lsn(1_999))));
}

#[test]
fn os5_append_v04_listing_error_comes_before_the_allowance() {
    let mut ledger = Ledger::dense("append-v04", 1);
    ledger.config.max_segment_size = isize::MAX as usize + 1;
    assert_eq!(ledger.config.validate(), Ok(()));
    let (before, result, after) = startup(&ledger);
    assert_eq!(result.err(), Some(SegmentResourceRefused));
    assert_eq!(after, before);
    fs::write(ledger.config.storage_root.join("1.seg"), b"").unwrap();
    let (before, result, after) = startup(&ledger);
    assert_eq!(result.err(), Some(SegmentCorrupted));
    assert_eq!(after, before);
}

#[test]
fn os5_append_v05a_folder_is_created_before_a_later_refusal() {
    let ledger = Ledger::new("append-v05a");
    fs::remove_dir(&ledger.config.storage_root).unwrap();
    ledger.history(1);
    assert_eq!(ledger.config.validate(), Ok(()));
    let (before, result, after) = startup(&ledger);
    assert_eq!(names(&before), [HISTORY]);
    assert_eq!(before[HISTORY].as_ref().unwrap().len(), 32);
    assert_eq!(result.err(), Some(CommittedHistoryMissing));
    let mut expected = before;
    expected.insert("records".into(), None);
    assert_eq!(after, expected);
}

#[test]
fn os5_append_v05b_stale_pending_file_is_removed_before_a_later_refusal() {
    let ledger = Ledger::dense("append-v05b", 1);
    ledger.history(2);
    let stale_pid = std::process::id().wrapping_add(1);
    let pending = format!(".0000000000000001.{stale_pid}.7.pending");
    fs::write(ledger.config.storage_root.join(&pending), b"partial").unwrap();
    let pending = format!("records/{pending}");
    assert_eq!(ledger.config.validate(), Ok(()));
    let (before, result, after) = startup(&ledger);
    assert_eq!(
        names(&before),
        ["records", HISTORY, pending.as_str(), SEGMENT_0]
    );
    assert_eq!(before[HISTORY].as_ref().unwrap().len(), 64);
    assert_eq!(result.err(), Some(CommittedHistoryMissing));
    let mut expected = before;
    expected.remove(&pending);
    assert_eq!(after, expected);
}

/// Shows what the helper does with the file it finds, not how a race ends.
#[test]
fn os5_append_v06_helper_reads_the_size_it_acts_on() {
    let ledger = Ledger::dense("append-v06", 2);
    let remove = |highest, next| {
        LedgerAppendEngine::remove_empty_successor(&ledger.config, highest, Lsn(next))
    };
    let before = state(&ledger);
    assert_eq!(remove(Some(Lsn(1)), 1), Ok(()));
    assert_eq!(state(&ledger), before, "a file with data is kept");
    ledger.segment(1, b"");
    let before = state(&ledger);
    assert_eq!(remove(Some(Lsn(0)), 1), Ok(()));
    assert_eq!(remove(None, 1), Ok(()));
    assert_eq!(state(&ledger), before, "another base removes nothing");
    assert_eq!(remove(Some(Lsn(1)), 1), Ok(()));
    let mut expected = before;
    expected.remove(SEGMENT_1);
    assert_eq!(state(&ledger), expected);
    assert_eq!(remove(Some(Lsn(1)), 1), Err(SegmentCorrupted));
    assert_eq!(state(&ledger), expected);
}

/// Counts the validation walk's paths. The listing and cleanup are not counted.
#[test]
fn os5_append_v07_walk_holds_one_path() {
    for count in [1, 21, 2_000] {
        let ledger = Ledger::dense(&format!("append-v07-{count}"), count);
        let (result, paths) = counting(|| LedgerAppendEngine::bootstrap(ledger.config.clone()));
        assert_eq!(result.unwrap().next_lsn(), Lsn(count));
        let created = 2 * count as usize;
        assert_eq!(
            paths,
            Paths {
                live: 0,
                peak: 1,
                created
            }
        );
    }
}

#[test]
fn os5_append_v11_synthetic_unreadable_segment_is_kept() {
    let ledger = empty_final("append-v11");
    let (what, kind) = (Observation::CensusEntry, io::ErrorKind::PermissionDenied);
    let (before, result, after) =
        failing(what, "0000000000000001.seg", 1, kind, || startup(&ledger));
    assert_empty_final(&before);
    assert_eq!(result.err(), Some(SegmentCorrupted));
    assert_eq!(after, before);
}
