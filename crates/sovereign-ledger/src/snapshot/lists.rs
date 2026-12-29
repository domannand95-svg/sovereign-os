//! Backing storage of the candidate and rejection lists only. Payload bytes
//! belong to `buffer::Budget`, and the two accounts are never combined.
use super::SnapshotCandidate;
use crate::{
    LedgerError::{self, SnapshotCandidateLimitReached, SnapshotListStorageRefused as Refused},
    RejectedSnapshot,
};
use std::mem::size_of;

/// The approved production limits.
pub(crate) const LIMITS: ListLimits = ListLimits::new(2_048, 4_096);

#[derive(Clone, Copy)]
pub(crate) struct ListLimits {
    candidates: usize,
    rejections: usize,
}

impl ListLimits {
    pub(crate) const fn new(candidates: usize, rejections: usize) -> Self {
        assert!(rejections > candidates);
        Self {
            candidates,
            rejections,
        }
    }

    /// Discovery leaves room for one validation rejection per candidate. This
    /// is a counting rule. No storage is set aside for it.
    const fn discovery_rejections(self) -> usize {
        self.rejections - self.candidates
    }

    // Allowances follow the capacities `grow` really produces, not entry counts.
    // Rejection growth is capped at the total limit in both phases, so discovery
    // can hold more capacity than the entries it may store.
    const fn discovery_allowance(self) -> usize {
        self.allowance(self.discovery_rejections())
    }

    const fn restoration_allowance(self) -> usize {
        self.allowance(self.rejections)
    }

    const fn allowance(self, stored_rejections: usize) -> usize {
        let candidate = size_of::<SnapshotCandidate>();
        let rejection = size_of::<RejectedSnapshot>();
        let growing_candidates = peak_growth(self.candidates, self.candidates) * candidate
            + capacity_for(self.discovery_rejections(), self.rejections) * rejection;
        let growing_rejections = self.candidates * candidate
            + peak_growth(stored_rejections, self.rejections) * rejection;
        if growing_candidates > growing_rejections {
            growing_candidates
        } else {
            growing_rejections
        }
    }
}

const fn next_capacity(old: usize, cap: usize) -> Option<usize> {
    let Some(doubled) = old.checked_mul(2) else {
        return None;
    };
    let wanted = if doubled < 4 { 4 } else { doubled };
    let next = if wanted < cap { wanted } else { cap };
    if next > old {
        Some(next)
    } else {
        None
    }
}

/// Capacity after storing `entries` one at a time.
const fn capacity_for(entries: usize, cap: usize) -> usize {
    let mut capacity = 0;
    while capacity < entries {
        let Some(next) = next_capacity(capacity, cap) else {
            panic!("list limits cannot hold their entries");
        };
        capacity = next;
    }
    capacity
}

/// Largest old + new capacity while storing `entries` one at a time.
const fn peak_growth(entries: usize, cap: usize) -> usize {
    let (mut capacity, mut peak) = (0, 0);
    while capacity < entries {
        let Some(next) = next_capacity(capacity, cap) else {
            panic!("list limits cannot hold their entries");
        };
        if capacity + next > peak {
            peak = capacity + next;
        }
        capacity = next;
    }
    peak
}

/// Bytes charged for one list. Owners declare it after the list it covers, so
/// the storage is freed before the charge is released.
#[derive(Default)]
pub(super) struct ListCharge(usize);

impl ListCharge {
    fn new(bytes: usize) -> Self {
        #[cfg(test)]
        trace::charged(bytes);
        Self(bytes)
    }
}

#[cfg(test)]
impl Drop for ListCharge {
    fn drop(&mut self) {
        trace::released(self.0);
    }
}

/// Checked diagnostic counting. Counts never wrap or saturate.
pub(super) fn count(total: &mut u64) -> Result<(), LedgerError> {
    *total = total.checked_add(1).ok_or(Refused)?;
    Ok(())
}

fn ensure_slot<T>(
    list: &mut Vec<T>,
    charge: &mut ListCharge,
    other: usize,
    cap: usize,
    allowance: usize,
) -> Result<(), LedgerError> {
    if list.len() < list.capacity() {
        return Ok(());
    }
    grow(list, charge, other, cap, allowance)
}

/// Replaces a full list. The old and new storage are charged together.
fn grow<T>(
    list: &mut Vec<T>,
    charge: &mut ListCharge,
    other: usize,
    cap: usize,
    allowance: usize,
) -> Result<(), LedgerError> {
    let capacity = next_capacity(list.capacity(), cap).ok_or(Refused)?;
    #[cfg(not(test))]
    let (element, request, expected) = (size_of::<T>(), capacity, capacity);
    #[cfg(test)]
    let (element, allowance, request, expected, outcome) =
        trace::request(size_of::<T>(), list.capacity(), capacity, allowance);

    let bytes = capacity.checked_mul(element).ok_or(Refused)?;
    let live = other.checked_add(charge.0).ok_or(Refused)?;
    if live.checked_add(bytes).ok_or(Refused)? > allowance {
        return Err(Refused);
    }
    // Declared before the storage, so a refused replacement is freed first.
    let new_charge = ListCharge::new(bytes);
    let mut replacement = Vec::new();
    #[cfg(test)]
    trace::reserving(capacity);
    // Rust 1.97.1: one exact request on an empty Vec. Never grow it in place.
    replacement
        .try_reserve_exact(request)
        .map_err(|_| Refused)?;
    if replacement.capacity() != expected {
        return Err(Refused);
    }
    replacement.append(list); // within capacity, so this cannot allocate
                              // Each assignment drops the old value: first the storage, then its charge.
    *list = replacement;
    *charge = new_charge;
    #[cfg(test)]
    outcome.stored();
    Ok(())
}

/// Owned list account for one discovery.
pub(super) struct ListAccount {
    limits: ListLimits,
    pub(super) candidates: ListCharge,
    rejections: ListCharge,
}

impl ListAccount {
    pub(super) fn new(limits: ListLimits) -> Self {
        Self {
            limits,
            candidates: ListCharge::default(),
            rejections: ListCharge::default(),
        }
    }

    /// Refuses the candidate beyond the limit before any storage request.
    pub(super) fn candidate_slot(
        &mut self,
        list: &mut Vec<SnapshotCandidate>,
    ) -> Result<(), LedgerError> {
        if list.len() >= self.limits.candidates {
            return Err(SnapshotCandidateLimitReached);
        }
        ensure_slot(
            list,
            &mut self.candidates,
            self.rejections.0,
            self.limits.candidates,
            self.limits.discovery_allowance(),
        )
    }

    /// Stores a discovery rejection, or counts it once the detail is full.
    pub(super) fn reject(
        &mut self,
        list: &mut Vec<RejectedSnapshot>,
        omitted: &mut u64,
        rejected: RejectedSnapshot,
    ) -> Result<(), LedgerError> {
        if list.len() >= self.limits.discovery_rejections() {
            count(omitted)?;
            #[cfg(test)]
            trace::omitted(*omitted);
            return Ok(());
        }
        ensure_slot(
            list,
            &mut self.rejections,
            self.candidates.0,
            self.limits.rejections,
            self.limits.discovery_allowance(),
        )?;
        list.push(rejected);
        Ok(())
    }

    /// Hands the rejection charge to validation. Candidate storage can no longer
    /// grow, so its size is copied only to check the allowance.
    pub(super) fn validation(&mut self) -> ValidationAccount {
        ValidationAccount {
            limits: self.limits,
            candidate_bytes: self.candidates.0,
            rejections: std::mem::take(&mut self.rejections),
        }
    }
}

/// Owned rejection account for validation and replay.
pub(crate) struct ValidationAccount {
    limits: ListLimits,
    candidate_bytes: usize,
    rejections: ListCharge,
}

impl ValidationAccount {
    /// Validation entries are never omitted. The counting rule keeps the list
    /// within its limit, so a full list here is refused.
    pub(crate) fn push(
        &mut self,
        list: &mut Vec<RejectedSnapshot>,
        rejected: RejectedSnapshot,
    ) -> Result<(), LedgerError> {
        if list.len() >= self.limits.rejections {
            return Err(Refused);
        }
        ensure_slot(
            list,
            &mut self.rejections,
            self.candidate_bytes,
            self.limits.rejections,
            self.limits.restoration_allowance(),
        )?;
        list.push(rejected);
        Ok(())
    }
}

/// Test-only record of list accounting. It survives a failed call, and never
/// touches `Budget`, `LIVE` or their events. It shows accounting, not physical
/// memory or the order of deallocation.
#[cfg(test)]
pub(crate) mod trace {
    use std::cell::RefCell;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Event {
        /// A list needs storage. `element` tells the two lists apart.
        Request {
            element: usize,
            old: usize,
            new: usize,
        },
        /// `try_reserve_exact` is about to be called.
        Reserve(usize),
        /// The numbered request ended: its entry has a slot, or it was refused
        /// and any replacement is gone. The old list is still charged then.
        Stored(usize),
        Refused(usize),
        /// Total charged bytes after a charge or release.
        Charge(usize),
        Release(usize),
        Omitted(u64),
        FilenameMismatch(u64),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        Arithmetic,
        Allowance,
        Reservation,
        Capacity,
    }

    #[derive(Default)]
    struct State {
        live: usize,
        peak: usize,
        requests: usize,
        fault: Option<(usize, Fault)>,
        seeds: (u64, u64),
        events: Vec<Event>,
    }

    thread_local! {
        static STATE: RefCell<State> = RefCell::default();
    }

    fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
        STATE.with(|state| f(&mut state.borrow_mut()))
    }

    pub(crate) fn reset() {
        with(|s| *s = State::default());
    }
    /// Fails the numbered list request, counting from 1.
    pub(crate) fn fail(request: usize, fault: Fault) {
        with(|s| s.fault = Some((request, fault)));
    }
    /// Starting values for the omitted and filename-mismatch counts.
    pub(crate) fn seeds(omitted: u64, mismatch: u64) {
        with(|s| s.seeds = (omitted, mismatch));
    }
    pub(crate) fn live() -> usize {
        with(|s| s.live)
    }
    pub(crate) fn peak() -> usize {
        with(|s| s.peak)
    }
    pub(crate) fn requests() -> usize {
        with(|s| s.requests)
    }
    pub(crate) fn events() -> Vec<Event> {
        with(|s| s.events.clone())
    }

    /// Records one explicit result per request, whichever way `grow` returns.
    pub(super) struct Outcome(usize, bool);

    impl Outcome {
        pub(super) fn stored(mut self) {
            self.1 = true;
        }
    }

    impl Drop for Outcome {
        fn drop(&mut self) {
            let event = if self.1 {
                Event::Stored(self.0)
            } else {
                Event::Refused(self.0)
            };
            with(|s| s.events.push(event));
        }
    }

    /// The recorded results, in request order.
    pub(crate) fn outcomes() -> Vec<Event> {
        let mut events = events();
        events.retain(|e| matches!(e, Event::Stored(_) | Event::Refused(_)));
        events
    }

    pub(super) fn request(
        element: usize,
        old: usize,
        new: usize,
        allowance: usize,
    ) -> (usize, usize, usize, usize, Outcome) {
        with(|s| {
            s.requests += 1;
            let outcome = Outcome(s.requests, false);
            s.events.push(Event::Request { element, old, new });
            let fault = s.fault.filter(|(at, _)| *at == s.requests).map(|(_, f)| f);
            match fault {
                None => (element, allowance, new, new, outcome),
                Some(Fault::Arithmetic) => (usize::MAX, allowance, new, new, outcome),
                Some(Fault::Allowance) => (element, 0, new, new, outcome),
                Some(Fault::Reservation) => (element, allowance, usize::MAX, new, outcome),
                Some(Fault::Capacity) => (element, allowance, new, new + 1, outcome),
            }
        })
    }
    pub(super) fn reserving(capacity: usize) {
        with(|s| s.events.push(Event::Reserve(capacity)));
    }
    pub(super) fn charged(bytes: usize) {
        with(|s| {
            s.live += bytes;
            s.peak = s.peak.max(s.live);
            s.events.push(Event::Charge(s.live));
        });
    }
    pub(super) fn released(bytes: usize) {
        if bytes != 0 {
            with(|s| {
                s.live -= bytes;
                s.events.push(Event::Release(s.live));
            });
        }
    }
    pub(super) fn omitted(total: u64) {
        with(|s| s.events.push(Event::Omitted(total)));
    }
    pub(in crate::snapshot) fn filename_mismatch(total: u64) {
        with(|s| s.events.push(Event::FilenameMismatch(total)));
    }
    pub(in crate::snapshot) fn seed(omitted: &mut u64, mismatch: &mut u64) {
        with(|s| (*omitted, *mismatch) = s.seeds);
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use crate::{checksum::crc32c, LedgerConfig, SNAPSHOT_MAGIC};
    use std::{fs, io, path::Path, path::PathBuf};

    /// A fresh storage folder, removed on drop. Also resets the recorder.
    pub(crate) struct Dir(pub(crate) LedgerConfig);

    impl Dir {
        pub(crate) fn new(name: &str) -> Self {
            super::trace::reset();
            let root = std::env::temp_dir().join(format!("os5_bv_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self(LedgerConfig::new(root))
        }
        pub(crate) fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.storage_root.join(name);
            fs::write(&path, bytes).unwrap();
            path
        }
        pub(crate) fn snap(&self, lsn: u64, bytes: &[u8]) -> PathBuf {
            self.put(&format!("{lsn:016x}.snap"), bytes)
        }
        /// Zero-payload, 48-byte legacy envelope: valid, but not decodable.
        pub(crate) fn valid(&self, lsn: u64) -> PathBuf {
            self.snap(lsn, &legacy(lsn, [0; 32], b""))
        }
        /// Empty file with a valid name: rejected, and identifiable by LSN.
        pub(crate) fn empty(&self, lsn: u64) -> PathBuf {
            self.snap(lsn, b"")
        }
        pub(crate) fn bad_name(&self, n: u64) -> PathBuf {
            self.put(&format!("bad{n}.snap"), b"")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.storage_root);
            let _ = fs::remove_file(self.0.storage_root.with_extension("trusted-history"));
        }
    }

    fn envelope(prefix: &[u8], lsn: u64, root: [u8; 32], payload: &[u8]) -> Vec<u8> {
        let mut bytes = prefix.to_vec();
        bytes.extend(lsn.to_be_bytes());
        bytes.extend(root);
        bytes.extend((payload.len() as u32).to_be_bytes());
        bytes.extend(payload);
        bytes.extend(crc32c(&bytes).to_be_bytes());
        bytes
    }
    pub(crate) fn legacy(lsn: u64, root: [u8; 32], payload: &[u8]) -> Vec<u8> {
        envelope(b"", lsn, root, payload)
    }
    pub(crate) fn versioned(lsn: u64, root: [u8; 32], payload: &[u8]) -> Vec<u8> {
        let mut prefix = SNAPSHOT_MAGIC.to_vec();
        prefix.extend([0, 1, 0, 0]);
        envelope(&prefix, lsn, root, payload)
    }

    /// A listing in exactly this order.
    pub(crate) fn listed(
        paths: Vec<PathBuf>,
    ) -> impl FnOnce(&Path) -> io::Result<Box<dyn Iterator<Item = io::Result<PathBuf>>>> {
        move |_| Ok(Box::new(paths.into_iter().map(Ok)))
    }

    /// The same items in a fixed, unsorted order.
    pub(crate) fn shuffled<T: Clone>(items: &[T]) -> Vec<T> {
        let step = [7919, 104729]
            .into_iter()
            .find(|p| !items.len().is_multiple_of(*p))
            .unwrap();
        (0..items.len())
            .map(|i| items[(i * step + 1) % items.len()].clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{legacy, listed, shuffled, versioned, Dir};
    use super::trace::{self, Event, Fault};
    use super::*;
    use crate::snapshot::{
        buffer::{LIVE, TOTAL},
        discover, discover_with, snapshot_candidates_descending, Budget, SnapshotDiscovery,
        Tracked,
    };
    use crate::{Lsn, RejectionReason as Why};
    use std::mem::align_of;
    use std::path::PathBuf;
    use std::{fs, io};

    const CANDIDATE: usize = size_of::<SnapshotCandidate>();
    const REJECTION: usize = size_of::<RejectedSnapshot>();

    fn run<'a>(
        dir: &Dir,
        budget: &'a Budget,
        limits: (usize, usize),
        paths: &[PathBuf],
    ) -> Result<Tracked<'a>, LedgerError> {
        discover_with(
            &dir.0,
            budget,
            ListLimits::new(limits.0, limits.1),
            listed(paths.to_vec()),
        )
    }
    fn result(
        dir: &Dir,
        limits: (usize, usize),
        paths: &[PathBuf],
    ) -> Result<SnapshotDiscovery, LedgerError> {
        let budget = Budget::discovery();
        let tracked = run(dir, &budget, limits, paths)?;
        Ok(tracked.discovery)
    }
    fn lsns(found: &SnapshotDiscovery) -> Vec<u64> {
        found.candidates.iter().map(|c| c.lsn.get()).collect()
    }
    fn stored(found: &SnapshotDiscovery) -> Vec<Option<u64>> {
        found.rejected.iter().map(|r| r.lsn.map(Lsn::get)).collect()
    }
    fn assert_released() {
        assert_eq!((trace::live(), LIVE.get()), (0, 0));
    }

    #[test]
    fn os5_bv1_element_sizes_and_production_allowances() {
        assert_eq!((CANDIDATE, align_of::<SnapshotCandidate>()), (80, 8));
        assert_eq!((REJECTION, align_of::<RejectedSnapshot>()), (24, 8));
        assert_eq!((LIMITS.candidates, LIMITS.rejections), (2_048, 4_096));
        assert_eq!(LIMITS.discovery_rejections(), 2_048);
        assert_eq!(LIMITS.discovery_allowance(), 288 * 1024);
        assert_eq!(LIMITS.restoration_allowance(), 304 * 1024);
    }

    #[test]
    fn os5_bv9c_allowances_match_separately_worked_values() {
        // Worked outside this crate at 80 and 24 bytes: C, J, discovery, restoration.
        for (c, j, discovery, restoration) in [
            (2_048, 4_096, 294_912, 311_296),
            (4, 9, 608, 728),
            (4, 8, 416, 608),
            (1, 2, 128, 128),
            (2, 3, 232, 232),
            (3, 4, 336, 336),
            (5, 11, 912, 912),
            (20, 50, 3_648, 3_648),
            (100, 101, 13_216, 13_216),
            (1_000, 1_030, 121_728, 129_296),
        ] {
            let limits = ListLimits::new(c, j);
            assert_eq!(limits.discovery_allowance(), discovery, "{c} {j}");
            assert_eq!(limits.restoration_allowance(), restoration, "{c} {j}");
        }
    }

    #[test]
    fn os5_bv9b_backing_capacity_can_exceed_stored_entries() {
        let dir = Dir::new("9b");
        let bad: Vec<_> = (0..5).map(|n| dir.empty(n)).collect();
        let good: Vec<_> = (10..14).map(|n| dir.valid(n)).collect();
        for (paths, peak) in [
            ([&bad[..], &good[..]].concat(), 512),
            ([&good[..], &bad[..]].concat(), 608),
        ] {
            trace::reset();
            let budget = Budget::discovery();
            let tracked = run(&dir, &budget, (4, 9), &paths).unwrap();
            assert_eq!(tracked.discovery.rejected.len(), 5);
            assert_eq!(tracked.discovery.rejected.capacity(), 8);
            assert_eq!(tracked.discovery.candidates.capacity(), 4);
            assert_eq!((trace::live(), trace::peak()), (512, peak));
            drop(tracked);
            assert_released();
        }
    }

    #[test]
    fn os5_bv9_growth_sequence_and_overlap() {
        let dir = Dir::new("9");
        let paths: Vec<_> = (0..5).map(|n| dir.valid(n)).collect();
        let budget = Budget::discovery();
        drop(run(&dir, &budget, (6, 7), &paths).unwrap());
        assert_eq!(
            trace::events(),
            [
                Event::Request {
                    element: 80,
                    old: 0,
                    new: 4
                },
                Event::Charge(320),
                Event::Reserve(4),
                Event::Stored(1),
                Event::Request {
                    element: 80,
                    old: 4,
                    new: 6
                },
                Event::Charge(800),
                Event::Reserve(6),
                Event::Release(480),
                Event::Stored(2),
                Event::Release(0),
            ]
        );
    }

    #[test]
    fn os5_bv3a_candidate_limit_in_every_order() {
        let dir = Dir::new("3a");
        let p: Vec<_> = (0..3).map(|n| dir.valid(n)).collect();
        assert_eq!(lsns(&result(&dir, (2, 4), &p[..2]).unwrap()), [1, 0]);
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let paths = order.map(|i| p[i].clone());
            let refused = result(&dir, (2, 4), &paths);
            assert_eq!(refused, Err(SnapshotCandidateLimitReached));
            assert_released();
        }
    }

    #[test]
    fn os5_bv3b_bv3c_competing_conditions_at_the_limit() {
        let dir = Dir::new("3b");
        let mut paths = vec![
            dir.snap(0, &legacy(0, [0; 32], b"data")),
            dir.snap(1, &legacy(1, [0; 32], b"data")),
        ];
        let mut broken = legacy(2, [0; 32], b"data");
        broken[44] ^= 1;
        paths.push(dir.snap(2, &broken));
        let found = result(&dir, (2, 4), &paths).unwrap();
        assert_eq!(found.rejected[0].reason, Why::ChecksumMismatch);

        // Payload storage is refused before the candidate limit is considered.
        paths[2] = dir.snap(2, &legacy(2, [0; 32], b"data"));
        let mut budget = Budget::discovery();
        budget.retention = 8;
        let refused = run(&dir, &budget, (2, 4), &paths).err();
        assert_eq!(refused, Some(LedgerError::SnapshotResourceRefused));
        assert_released();

        // The limit comes before any list request, even an armed one.
        trace::reset();
        trace::fail(2, Fault::Reservation);
        let budget = Budget::discovery();
        let refused = run(&dir, &budget, (2, 4), &paths).err();
        assert_eq!(refused, Some(SnapshotCandidateLimitReached));
        assert_eq!(trace::requests(), 1);
        // 52-byte envelopes, 4-byte payloads. The third block is charged (64, 12)
        // and its own four bytes are released first, then the eight retained.
        assert_eq!(
            budget.events.borrow()[10..],
            [60, 8, 60, 64, 12, 8, 0],
            "{:?}",
            budget.events.borrow()
        );
        assert_released();

        // The same release order when the slot itself is refused.
        trace::reset();
        trace::fail(1, Fault::Reservation);
        let budget = Budget::discovery();
        let refused = run(&dir, &budget, (2, 4), &paths[..1]).err();
        assert_eq!(refused, Some(Refused));
        assert_eq!(*budget.events.borrow(), [52, 0, 52, 56, 4, 0]);
        assert_released();
    }

    #[test]
    fn os5_bv5_bv11_cap_counts_exactly_and_requests_nothing() {
        let dir = Dir::new("5");
        let paths: Vec<_> = (0..9).map(|n| dir.empty(n)).collect();
        let paths = shuffled(&paths);
        let first: Vec<_> = paths[..4]
            .iter()
            .map(|p| u64::from_str_radix(p.file_stem().unwrap().to_str().unwrap(), 16).ok())
            .collect();
        for (n, omitted) in [(3, 0), (4, 0), (5, 1), (9, 5)] {
            trace::reset();
            trace::fail(2, Fault::Reservation); // armed for any request after the first
            let found = result(&dir, (4, 8), &paths[..n]).unwrap();
            assert_eq!(found.rejections_omitted, omitted);
            assert_eq!(stored(&found), first[..n.min(4)]);
            assert_eq!(trace::requests(), 1);
        }
    }

    #[test]
    fn os5_bv6_every_reachable_site_can_cross_the_cap() {
        let dir = Dir::new("6");
        let filler = dir.empty(0);
        let mut version = versioned(4, [0; 32], b"");
        version[5] = 9;
        let mut checksum = legacy(5, [0; 32], b"");
        checksum[47] ^= 1;
        let sites = [
            (dir.bad_name(1), Why::FilenameMismatch, None),
            (dir.snap(2, &[0; 7]), Why::Malformed, Some(2)),
            (
                dir.snap(3, &legacy(9, [0; 32], b"")),
                Why::FilenameMismatch,
                Some(3),
            ),
            (dir.snap(4, &version), Why::UnsupportedVersion, Some(4)),
            (dir.snap(5, &checksum), Why::ChecksumMismatch, Some(5)),
            (
                dir.snap(6, &legacy(6, [0; 32], b"")[..20]),
                Why::Malformed,
                Some(6),
            ),
        ];
        for (path, reason, lsn) in sites {
            let budget = Budget::discovery();
            let alone = run(&dir, &budget, (1, 2), std::slice::from_ref(&path)).unwrap();
            let expected = RejectedSnapshot {
                lsn: lsn.map(Lsn),
                reason,
            };
            assert_eq!(alone.discovery.rejected, [expected]);
            let mismatch = u64::from(reason == Why::FilenameMismatch);
            let crossed = run(&dir, &budget, (1, 2), &[filler.clone(), path]).unwrap();
            assert_eq!(stored(&crossed.discovery), [Some(0)]);
            assert_eq!(crossed.discovery.rejections_omitted, 1);
            assert_eq!(crossed.filename_mismatch, mismatch);
        }
    }

    #[test]
    fn os5_bv7_bv8_full_lists_and_exhausted_input() {
        let dir = Dir::new("7");
        let good: Vec<_> = (0..2).map(|n| dir.valid(n)).collect();
        let bad: Vec<_> = (10..13).map(|n| dir.empty(n)).collect();
        let mut budget = Budget::discovery();
        budget.first = 96; // exactly the two 48-byte first reads
        let paths = [&good[..], &bad[..]].concat();
        for (n, omitted) in [(3, 0), (4, 0), (5, 1)] {
            let found = run(&dir, &budget, (2, 4), &paths[..n]).unwrap();
            assert_eq!(found.discovery.rejections_omitted, omitted);
            assert_eq!(
                found.discovery.rejected.len() as u64 + omitted,
                n as u64 - 2
            );
        }
        // Both lists are exactly full. One more of each is counted, then refused.
        // Only this operation is recorded.
        let mut paths = paths;
        paths.push(dir.valid(3));
        trace::reset();
        let refused = result(&dir, (2, 4), &paths);
        assert_eq!(refused, Err(SnapshotCandidateLimitReached));
        let events = trace::events();
        let counted: Vec<_> = (0..events.len())
            .filter(|i| matches!(events[*i], Event::Omitted(_)))
            .collect();
        assert_eq!(counted.len(), 1);
        assert_eq!(events[counted[0]], Event::Omitted(1));
        // One request per list, both before the omission. Nothing follows it but
        // the release of the two lists.
        assert_eq!(trace::outcomes(), [Event::Stored(1), Event::Stored(2)]);
        assert_eq!(
            events[counted[0] + 1..],
            [Event::Release(96), Event::Release(0)]
        );
        assert_released();
    }

    #[test]
    fn os5_bv10_every_request_and_refusal_class() {
        assert_eq!(next_capacity(usize::MAX / 2 + 1, usize::MAX), None);
        let dir = Dir::new("10");
        // C = 5, J = 11, D = 6. Seven rejections, so one is omitted before the
        // later candidate requests. Requests: rejections 4 and 8, candidates 4 and 5.
        let mut paths: Vec<_> = (0..7).map(|n| dir.empty(n)).collect();
        paths.extend((10..15).map(|n| dir.valid(n)));
        assert_eq!(result(&dir, (5, 11), &paths).unwrap().len(), 5);
        assert_eq!(trace::requests(), 4);
        for fault in [
            Fault::Arithmetic,
            Fault::Allowance,
            Fault::Reservation,
            Fault::Capacity,
        ] {
            for request in 1..=4 {
                trace::reset();
                trace::fail(request, fault);
                assert_eq!(result(&dir, (5, 11), &paths), Err(Refused));
                assert_eq!(trace::requests(), request);
                let mut outcomes: Vec<_> = (1..request).map(Event::Stored).collect();
                outcomes.push(Event::Refused(request));
                assert_eq!(trace::outcomes(), outcomes);
                assert_released();
                let events = trace::events();
                let at = events
                    .iter()
                    .rposition(|e| matches!(e, Event::Request { .. }))
                    .unwrap();
                let after = &events[at + 1..];
                let reached = after.iter().any(|e| matches!(e, Event::Reserve(_)));
                let expected = matches!(fault, Fault::Reservation | Fault::Capacity);
                assert_eq!(reached, expected, "{fault:?} {request}");
                assert!(!after.iter().any(|e| matches!(e, Event::Omitted(_))));
                let omitted = events.iter().filter(|e| matches!(e, Event::Omitted(_)));
                assert_eq!(omitted.count(), usize::from(request > 2));
            }
        }
    }

    #[test]
    fn os5_bv10c_full_validation_list_is_refused() {
        trace::reset();
        let mut account = ListAccount::new(ListLimits::new(1, 2)).validation();
        let mut list = Vec::new();
        let entry = RejectedSnapshot {
            lsn: None,
            reason: Why::DecodeFailed,
        };
        for _ in 0..2 {
            account.push(&mut list, entry).unwrap();
        }
        let requests = trace::requests();
        assert_eq!(account.push(&mut list, entry), Err(Refused));
        assert_eq!((list.len(), trace::requests()), (2, requests));
        assert!(!trace::events()
            .iter()
            .any(|e| matches!(e, Event::Omitted(_))));
    }

    #[test]
    fn os5_bv17_fatal_conditions_follow_the_listing() {
        let dir = Dir::new("17");
        let good: Vec<_> = (0..3).map(|n| dir.valid(n)).collect();
        let bad: Vec<_> = (10..13).map(|n| dir.empty(n)).collect();
        let fatal = dir.snap(20, b"");
        fs::File::options()
            .write(true)
            .open(&fatal)
            .unwrap()
            .set_len(64 * 1024 * 1024 + 1)
            .unwrap();
        let list = |groups: &[&[PathBuf]]| groups.concat();
        let fatal = std::slice::from_ref(&fatal);
        let read = LedgerError::SegmentCorrupted;

        // After truncation: a later candidate is kept, later fatal errors stop.
        let found = result(&dir, (2, 4), &list(&[&bad, &good[..1]])).unwrap();
        assert_eq!((found.len(), found.rejections_omitted), (1, 1));
        for (paths, error) in [
            (list(&[&bad, fatal]), read),
            (list(&[&bad, &good]), SnapshotCandidateLimitReached),
            // Two conditions, in each order.
            (list(&[&good[..2], fatal, &good[2..]]), read),
            (list(&[&good, fatal]), SnapshotCandidateLimitReached),
        ] {
            assert_eq!(result(&dir, (2, 4), &paths), Err(error));
            assert_released();
        }
        let mut budget = Budget::discovery();
        budget.first = 47;
        let refused = run(&dir, &budget, (2, 4), &list(&[&bad, &good])).err();
        assert_eq!(refused, Some(LedgerError::SnapshotResourceRefused));

        trace::reset();
        trace::fail(2, Fault::Reservation); // candidates first, then the rejection
        let paths = list(&[&good[..2], &bad[..1], &good[2..]]);
        assert_eq!(result(&dir, (2, 4), &paths), Err(Refused));
        assert_released();
    }

    #[test]
    fn os5_bv21_public_return_ends_accounting() {
        let dir = Dir::new("21");
        dir.snap(3, &legacy(3, [7; 32], b"kept"));
        dir.empty(4);
        let found = snapshot_candidates_descending(&dir.0).unwrap();
        assert_released();
        assert!(trace::peak() > 0);
        assert_eq!(found.candidates[0].payload, b"kept");
        assert_eq!(stored(&found), [Some(4)]);
    }

    #[test]
    fn os5_bv24_newest_first_from_unsorted_input() {
        for n in [20, 21, 51, 52, 2_048] {
            let dir = Dir::new("24");
            let mut paths = Vec::new();
            for lsn in 0..n {
                paths.push(dir.valid(lsn));
                if lsn % 7 == 0 {
                    paths.push(dir.empty(10_000 + lsn));
                }
            }
            let paths = shuffled(&paths);
            let budget = Budget::discovery();
            let found = discover_with(&dir.0, &budget, LIMITS, listed(paths.clone())).unwrap();
            assert_eq!(lsns(&found.discovery), (0..n).rev().collect::<Vec<_>>());
            let order: Vec<_> = paths
                .iter()
                .map(|p| u64::from_str_radix(p.file_stem().unwrap().to_str().unwrap(), 16).unwrap())
                .filter(|lsn| *lsn >= 10_000)
                .map(Some)
                .collect();
            assert_eq!(stored(&found.discovery), order);
        }
    }

    #[test]
    fn os5_bv3a_production_candidate_limit() {
        let dir = Dir::new("5real");
        let mut good: Vec<_> = (0..2_048).map(|n| dir.valid(n)).collect();
        assert_eq!(snapshot_candidates_descending(&dir.0).unwrap().len(), 2_048);
        good.push(dir.valid(2_048)); // the newest
        let public = snapshot_candidates_descending(&dir.0);
        assert_eq!(public, Err(SnapshotCandidateLimitReached));
        let newest_first: Vec<_> = good.iter().rev().cloned().collect();
        for paths in [&good, &newest_first] {
            let budget = Budget::discovery();
            let refused = discover_with(&dir.0, &budget, LIMITS, listed(paths.clone())).err();
            assert_eq!(refused, Some(SnapshotCandidateLimitReached));
        }
    }

    #[test]
    fn os5_bv5_production_rejection_limit() {
        let dir = Dir::new("5bad");
        let bad: Vec<_> = (0..2_060).map(|n| dir.empty(n)).collect();
        let bad = shuffled(&bad);
        for (n, omitted) in [(2_048, 0), (2_049, 1), (2_060, 12)] {
            let budget = Budget::discovery();
            let paths = bad[..n].to_vec();
            let found = discover_with(&dir.0, &budget, LIMITS, listed(paths)).unwrap();
            assert_eq!(found.discovery.rejections_omitted, omitted);
            let first: Vec<_> = bad[..2_048]
                .iter()
                .map(|p| u64::from_str_radix(p.file_stem().unwrap().to_str().unwrap(), 16).ok())
                .collect();
            assert_eq!(stored(&found.discovery), first);
        }
        let found = snapshot_candidates_descending(&dir.0).unwrap();
        assert_eq!(
            (found.rejected.len(), found.rejections_omitted),
            (2_048, 12)
        );
    }

    fn state() -> (Vec<u8>, [u8; 32]) {
        let state = sovereign_core_asm::state::StateVector::new();
        let payload = sovereign_core_asm::snapshot::encode(&state);
        let root = crate::compute_state_root_from_encoded(&payload);
        (payload, root)
    }
    fn total(dir: &Dir) -> u64 {
        fs::read_dir(&dir.0.storage_root)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum()
    }

    #[test]
    fn os5_bv25_versioned_byte_limit() {
        let (payload, root) = state();
        let dir = Dir::new("25v");
        assert_eq!(TOTAL, 134_217_728);
        for n in 0..1_925 {
            dir.snap(n, &versioned(n, root, &payload));
        }
        assert_eq!(total(&dir), 134_157_100);
        let found = snapshot_candidates_descending(&dir.0).unwrap();
        assert_eq!(found.len(), 1_925);
        drop(found);
        dir.snap(1_925, &versioned(1_925, root, &payload));
        assert_eq!(total(&dir), 134_226_792);
        let refused = snapshot_candidates_descending(&dir.0);
        assert_eq!(refused, Err(LedgerError::SnapshotResourceRefused));
    }

    /// 1,926 decodable legacy snapshots, then 123 small envelopes. Checked in
    /// the real listing order and with the small ones first and last.
    fn count_or_bytes(
        name: &str,
        small: fn(u64, [u8; 32], &[u8]) -> Vec<u8>,
        bytes: u64,
        error: LedgerError,
    ) {
        let (payload, root) = state();
        let dir = Dir::new(name);
        let large: Vec<_> = (0..1_926)
            .map(|n| dir.snap(n, &legacy(n, root, &payload)))
            .collect();
        assert_eq!(total(&dir), 134_211_384);
        let found = snapshot_candidates_descending(&dir.0).unwrap();
        assert_eq!(found.len(), 1_926);
        assert!(sovereign_core_asm::snapshot::decode(&found.candidates[0].payload).is_ok());
        drop(found);
        let small: Vec<_> = (1_926..2_049)
            .map(|n| dir.snap(n, &small(n, [0; 32], b"")))
            .collect();
        assert_eq!(total(&dir), bytes);
        assert_eq!(snapshot_candidates_descending(&dir.0), Err(error));
        for paths in [
            [&large[..], &small[..]].concat(),
            [&small[..], &large[..]].concat(),
        ] {
            let budget = Budget::discovery();
            let refused = discover_with(&dir.0, &budget, LIMITS, listed(paths)).err();
            assert_eq!(refused, Some(error));
        }
    }

    #[test]
    fn os5_bv25_legacy_count_limit() {
        let error = SnapshotCandidateLimitReached;
        count_or_bytes("25l", legacy, 134_217_288, error);
    }

    #[test]
    fn os5_bv25_mixed_byte_limit() {
        let error = LedgerError::SnapshotResourceRefused;
        count_or_bytes("25m", versioned, 134_218_272, error);
    }

    #[test]
    fn os5_bv27_silent_skips_and_listing_failures() {
        let dir = Dir::new("27");
        dir.put("notes.txt", b"");
        dir.put("x.seg", b"");
        fs::create_dir(dir.0.storage_root.join("0000000000000001.snap")).unwrap();
        #[cfg(unix)]
        let odd = std::os::unix::ffi::OsStringExt::from_vec(b"\xff.snap".to_vec());
        #[cfg(windows)]
        let odd = <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&[
            0xD800, 0x2E, 0x73, 0x6E, 0x61, 0x70,
        ]);
        let odd: std::ffi::OsString = odd;
        fs::write(dir.0.storage_root.join(&odd), b"").unwrap();
        assert_eq!(
            snapshot_candidates_descending(&dir.0),
            Ok(SnapshotDiscovery::new())
        );
        // Listed, but its metadata cannot be read.
        let gone = dir.0.storage_root.join("0000000000000002.snap");
        assert_eq!(result(&dir, (1, 2), &[gone]), Ok(SnapshotDiscovery::new()));

        // The suffix is matched without case, so this one is classified.
        dir.put("0000000000000003.SNAP", b"");
        let found = snapshot_candidates_descending(&dir.0).unwrap();
        assert_eq!(found.rejected[0].reason, Why::FilenameMismatch);

        let mut cfg = dir.0.clone();
        cfg.storage_root = dir.0.storage_root.join("missing");
        assert_eq!(
            snapshot_candidates_descending(&cfg),
            Ok(SnapshotDiscovery::new())
        );
        cfg.storage_root = dir.0.storage_root.join("notes.txt"); // metadata, no listing
        assert_eq!(
            snapshot_candidates_descending(&cfg),
            Err(LedgerError::SegmentCorrupted)
        );
        for (kind, error) in [
            (io::ErrorKind::Other, LedgerError::SegmentCorrupted),
            (
                io::ErrorKind::OutOfMemory,
                LedgerError::SnapshotResourceRefused,
            ),
        ] {
            let budget = Budget::discovery();
            let entry = |_: &std::path::Path| Ok(std::iter::once(Err(io::Error::from(kind))));
            let refused = discover_with(&dir.0, &budget, LIMITS, entry).err();
            assert_eq!(refused, Some(error));
        }
    }

    #[test]
    fn os5_bv27a_checks_within_one_file_keep_their_order() {
        let dir = Dir::new("27a");
        let full = dir.valid(0);
        let mut both = legacy(9, [0; 32], b"data"); // wrong LSN and wrong checksum
        both[44] ^= 1;
        let mut short = legacy(2, [0; 32], b"data"); // wrong length and wrong checksum
        short.pop();
        short[44] ^= 1;
        let mut sum = legacy(3, [0; 32], b"data"); // wrong checksum and no retention
        sum[44] ^= 1;
        for (path, reason) in [
            (dir.snap(1, &both), Why::FilenameMismatch),
            (dir.snap(2, &short), Why::Malformed),
            (dir.snap(3, &sum), Why::ChecksumMismatch),
        ] {
            let mut budget = Budget::discovery();
            budget.retention = 0;
            // The one-candidate limit is already reached throughout.
            let found = run(&dir, &budget, (1, 3), &[full.clone(), path]).unwrap();
            assert_eq!(found.discovery.rejected[0].reason, reason);
        }
    }

    #[test]
    fn os5_bv30_counters_refuse_overflow_separately() {
        let dir = Dir::new("30");
        let empty = [dir.empty(0), dir.empty(1)];
        let names = [dir.bad_name(0), dir.bad_name(1)];
        for (seeds, paths, last) in [
            ((u64::MAX - 1, 0), &empty, Event::Omitted(u64::MAX)),
            ((0, u64::MAX - 1), &names, Event::FilenameMismatch(u64::MAX)),
        ] {
            trace::reset();
            trace::seeds(seeds.0, seeds.1);
            // One is stored, so the omitted count moves only on the second.
            let first = result(&dir, (1, 2), &paths[..1]).unwrap();
            assert_eq!(first.rejected.len(), 1);
            if seeds.0 != 0 {
                let found = result(&dir, (1, 2), paths).unwrap();
                assert_eq!(found.rejections_omitted, u64::MAX);
                let more = [&paths[..], &paths[..1]].concat();
                assert_eq!(result(&dir, (1, 2), &more), Err(Refused));
            } else {
                assert_eq!(result(&dir, (1, 2), paths), Err(Refused));
                assert!(!trace::events()
                    .iter()
                    .any(|e| matches!(e, Event::Omitted(_))));
            }
            assert!(trace::events().contains(&last));
            assert_released();
        }

        let found = SnapshotDiscovery::new();
        assert_eq!(found.rejections_omitted, 0);
        trace::reset();
        let budget = Budget::discovery();
        let found = discover(&dir.0, &budget).unwrap();
        assert_eq!(
            (found.discovery.rejected.len(), found.filename_mismatch),
            (4, 2)
        );
        assert!(found.discovery.is_empty());
        assert_eq!(found.discovery.len(), 0);
    }
}
