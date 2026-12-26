//! OS #6: a declared length or count is refused before memory is requested for it.
use beta001_harness::network::handshake::HandshakePayload;
use beta001_harness::network::wire::{WireFrame, WireMessageType, DEFAULT_MAX_WIRE_PAYLOAD_BYTES};
use beta001_harness::service_contract::{ExecutionId, Sha256Digest};
use beta001_harness::state::StateMutation;
use beta001_harness::storage::frame::{CommitLogFrame, CommitRecordPayload};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Error text and other values whose size does not depend on the input.
const FIXED: usize = 4096;
const SLOT: usize = std::mem::size_of::<StateMutation>();

struct Counting;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    static LIVE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn record(size: usize, change: isize) {
    let _ = LARGEST.try_with(|v| v.set(v.get().max(size)));
    let _ = LIVE.try_with(|live| {
        live.set(live.get() + change);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size(), layout.size() as isize);
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size(), layout.size() as isize);
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        record(0, -(layout.size() as isize));
        System.dealloc(pointer, layout)
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // Count old and new together: a moving reallocation holds both.
        record(size, size as isize);
        record(0, -(layout.size() as isize));
        System.realloc(pointer, layout, size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Returns the result, the largest single request and the peak live bytes.
fn measured<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    LARGEST.set(0);
    LIVE.set(0);
    PEAK.set(0);
    let result = work();
    (result, LARGEST.get(), PEAK.get().max(0) as usize)
}

fn commit(mutations: Vec<StateMutation>) -> CommitRecordPayload {
    CommitRecordPayload {
        execution_id: ExecutionId::new("exe_budget").unwrap(),
        package_digest: Sha256Digest::new("a".repeat(64)).unwrap(),
        pre_revision: 1,
        post_revision: 2,
        pre_state_root: "b".repeat(64),
        post_state_root: "c".repeat(64),
        prior_transition_root: "d".repeat(64),
        transition_root: "e".repeat(64),
        mutations,
    }
}

fn handshake() -> HandshakePayload {
    HandshakePayload {
        node_id: "node-1".into(),
        cluster_id: "cluster".into(),
        protocol_version: 1,
        sequence_tick: 7,
        state_root: "f".repeat(64),
        transition_root: "0".repeat(64),
    }
}

fn two_mutations() -> Vec<StateMutation> {
    vec![
        StateMutation::put(b"key".to_vec(), b"value".to_vec()),
        StateMutation::delete(b"gone".to_vec()),
    ]
}

/// Offsets of every length and count in the encoding, and whether each is the mutation count.
fn commit_lengths(bytes: &[u8]) -> Vec<(usize, bool)> {
    let read = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let (mut at, mut found) = (0, Vec::new());
    let mut field = |at: &mut usize| {
        found.push((*at, false));
        *at += 4 + read(*at);
    };
    field(&mut at);
    field(&mut at);
    at += 16;
    for _ in 0..4 {
        field(&mut at);
    }
    let (count_at, count) = (at, read(at));
    at += 4;
    for _ in 0..count {
        field(&mut at);
        at += 1;
        if bytes[at - 1] == 1 {
            field(&mut at);
        }
    }
    assert_eq!(at, bytes.len());
    found.push((count_at, true));
    found
}

#[test]
fn every_nested_commit_length_is_refused_before_allocation() {
    let bytes = commit(two_mutations()).encode_canonical();
    let lengths = commit_lengths(&bytes);
    assert_eq!(lengths.len(), 6 + 3 + 1);
    for (at, is_count) in lengths {
        let real = u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let left = (bytes.len() - at - 4) as u32;
        // The largest value, both protocol caps, and one more than the frame still holds.
        for declared in [u32::MAX, 16 * 1024 * 1024, 65_536, left + 1] {
            assert_ne!(declared, real);
            let mut changed = bytes.clone();
            changed[at..at + 4].copy_from_slice(&declared.to_be_bytes());
            let (result, largest, peak) =
                measured(|| CommitRecordPayload::decode_canonical(changed.as_slice()).is_err());
            assert!(result, "accepted {declared} at {at}");
            assert!(
                largest <= bytes.len(),
                "requested {largest} for {declared} at {at}"
            );
            assert!(
                peak <= bytes.len() + FIXED,
                "{peak} live for {declared} at {at} ({is_count})"
            );
        }
    }
}

#[test]
fn every_handshake_length_is_refused_before_allocation() {
    let bytes = handshake().encode_canonical();
    let state_root = 4 + 6 + 4 + 7 + 2 + 8;
    for at in [0, 10, state_root, state_root + 68] {
        let left = (bytes.len() - at - 4) as u32;
        for declared in [u32::MAX, 16 * 1024 * 1024, left + 1] {
            let mut changed = bytes.clone();
            changed[at..at + 4].copy_from_slice(&declared.to_be_bytes());
            let (refused, largest, peak) =
                measured(|| HandshakePayload::decode_canonical(changed.as_slice()).is_err());
            assert!(refused, "accepted {declared} at {at}");
            assert!(
                largest <= bytes.len(),
                "requested {largest} for {declared} at {at}"
            );
            assert!(peak <= bytes.len() + FIXED);
        }
    }
}

#[test]
fn a_header_alone_does_not_reserve_the_payload_it_declares() {
    let declared = DEFAULT_MAX_WIRE_PAYLOAD_BYTES;
    let mut wire = Vec::new();
    WireFrame::new(WireMessageType::CommitFrame, 1, vec![])
        .write_to(&mut wire)
        .unwrap();
    wire.truncate(WireFrame::HEADER_SIZE);
    wire[19..27].copy_from_slice(&declared.to_be_bytes());
    let mut log = b"SOVLOG01\x00\x01".to_vec();
    log.extend_from_slice(&1u64.to_be_bytes());
    log.extend_from_slice(&declared.to_be_bytes());
    for received in [0usize, 100, 200_000] {
        wire.resize(WireFrame::HEADER_SIZE + received, 7);
        log.resize(CommitLogFrame::HEADER_SIZE + received, 7);
        for (refused, largest, _) in [
            measured(|| WireFrame::read_from(wire.as_slice(), declared).is_err()),
            measured(|| CommitLogFrame::read_from(log.as_slice(), declared).is_err()),
        ] {
            assert!(refused);
            assert!(
                largest <= 2 * received + 64 * 1024,
                "requested {largest} after receiving {received}"
            );
        }
    }
}

#[test]
fn many_small_mutations_share_one_budget() {
    let small: Vec<_> = (0..65_536)
        .map(|_| StateMutation::delete(Vec::new()))
        .collect();
    let bytes = commit(small).encode_canonical();
    let (decoded, largest, peak) =
        measured(|| CommitRecordPayload::decode_canonical(bytes.as_slice()).unwrap());
    assert_eq!(decoded.mutations.len(), 65_536);
    assert_eq!(
        largest,
        65_536 * SLOT,
        "the slot table is requested once, exactly"
    );
    assert!(peak <= bytes.len() + 65_536 * SLOT + FIXED);

    // The same count with its bytes missing gets no slot table at all.
    let count_at = bytes.len() - 65_536 * 5 - 4;
    let (refused, largest, _) =
        measured(|| CommitRecordPayload::decode_canonical(&bytes[..count_at + 4 + 1000]).is_err());
    assert!(refused && largest <= 64, "requested {largest}");
}

#[test]
fn allocation_never_exceeds_the_payload_and_its_slots() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = |limit: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % limit as u64) as usize
    };
    let (mut accepted, mut refused) = (0, 0);
    for round in 0..20_000 {
        let mutations: Vec<_> = (0..random(12))
            .map(|n| match random(2) {
                0 => StateMutation::delete(vec![n as u8; random(40)]),
                _ => StateMutation::put(vec![n as u8; random(40)], vec![1; random(300)]),
            })
            .collect();
        let payload = commit(mutations);
        let mut bytes = payload.encode_canonical();
        let intact = round % 4 == 0;
        if !intact {
            for _ in 0..=random(3) {
                let at = random(bytes.len());
                bytes[at] = [0, 1, 0xFF, random(256) as u8][random(4)];
            }
            if random(4) == 0 {
                bytes.truncate(random(bytes.len()));
            }
        }
        let (result, largest, peak) =
            measured(|| CommitRecordPayload::decode_canonical(bytes.as_slice()));
        // Each slot needs at least five encoded bytes, so slots are limited by the payload too.
        let slots = match &result {
            Ok(value) => value.mutations.len(),
            Err(_) => bytes.len() / 5,
        };
        // A very short input can be smaller than the text of its own error.
        assert!(
            largest <= bytes.len().max(slots * SLOT).max(64),
            "{largest} in round {round}"
        );
        assert!(
            peak <= bytes.len() + slots * SLOT + FIXED,
            "{peak} in round {round}"
        );
        match result {
            Ok(value) => {
                accepted += 1;
                assert!(!intact || value == payload);
            }
            Err(_) => {
                refused += 1;
                assert!(!intact);
            }
        }
    }
    assert!(
        accepted > 5_000 && refused > 1_000,
        "{accepted} accepted, {refused} refused"
    );
}

#[test]
fn reading_a_payload_holds_at_most_twice_its_size() {
    // Just past a doubling is the worst case: old and new buffers are briefly both live.
    for size in [1, 64 * 1024 + 1, 4 * 1024 * 1024, 4 * 1024 * 1024 + 1] {
        let mut sent = Vec::new();
        WireFrame::new(WireMessageType::CommitFrame, 1, vec![3; size])
            .write_to(&mut sent)
            .unwrap();
        let (read, largest, peak) =
            measured(|| WireFrame::read_from(sent.as_slice(), DEFAULT_MAX_WIRE_PAYLOAD_BYTES));
        assert_eq!(read.unwrap().payload.len(), size);
        assert!(largest <= size.max(64), "requested {largest} for {size}");
        assert!(peak <= 2 * size.max(64), "{peak} live for {size}");
    }
}

#[test]
fn valid_frames_are_unchanged_and_large_payloads_still_read() {
    let payload = commit(vec![StateMutation::put(
        b"k".to_vec(),
        vec![9; 3 * 1024 * 1024 + 17],
    )]);
    let bytes = payload.encode_canonical();
    let checksum = CommitLogFrame::compute_checksum(5, &bytes);
    let frame = CommitLogFrame {
        sequence_tick: 5,
        payload,
        checksum,
    };
    let mut log = Vec::new();
    frame.write_to(&mut log).unwrap();
    let (read, largest, _) =
        measured(|| CommitLogFrame::read_from(log.as_slice(), 64 * 1024 * 1024).unwrap());
    assert_eq!(read, frame);
    assert!(largest <= bytes.len());
    let wire = WireFrame::new(WireMessageType::CommitFrame, 5, bytes);
    let mut sent = Vec::new();
    wire.write_to(&mut sent).unwrap();
    assert_eq!(
        WireFrame::read_from(sent.as_slice(), 64 * 1024 * 1024).unwrap(),
        wire
    );
    let hello = handshake();
    assert_eq!(
        HandshakePayload::decode_canonical(hello.encode_canonical().as_slice()).unwrap(),
        hello
    );
}
