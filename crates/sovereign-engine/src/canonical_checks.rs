//! Slice C1: the registry rebuild through the canonical walk.
use super::*;
use sovereign_ledger::domain_integration::MappedLedgerWrite;
use sovereign_registry::{RegistryNode, RegistryNodeType};
use std::{fs, path::PathBuf};

#[derive(Clone, Copy)]
struct Mapper;

impl LedgerEventMapper for Mapper {
    type Error = ();
    fn map<'a>(&self, event: &EventRecord<'a>) -> Result<MappedLedgerWrite<'a>, ()> {
        let coordinate =
            sovereign_core_asm::state::StateCoordinate::new(event.lsn.get() as u32).unwrap();
        Ok(MappedLedgerWrite::new(coordinate, event.payload))
    }
}

struct Fixture(PathBuf, LedgerConfig);

impl Fixture {
    fn new(name: &str, payloads: &[Vec<u8>]) -> Self {
        let dir = std::env::temp_dir().join(format!("os5-c1-engine-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let config = LedgerConfig::new(dir.join("records"));
        let mut writer = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        for payload in payloads {
            writer.append(EventType::RegistryMutation, payload).unwrap();
        }
        writer.flush().unwrap();
        Self(dir, config)
    }

    fn segment(&self, base: u64) -> PathBuf {
        self.1.storage_root.join(format!("{base:016x}.seg"))
    }

    fn restored(&self) -> Option<Lsn> {
        initialize_from_snapshot_or_replay(&self.1, Mapper)
            .unwrap()
            .final_lsn
    }

    fn rebuild(&self) -> Result<(RegistryGraph, Option<Lsn>), EngineBootError<()>> {
        rebuild_registry(
            &self.1,
            Some(Lsn(2)),
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn nodes() -> Vec<Vec<u8>> {
    [&b"one"[..], b"two", b"three"]
        .map(|name| {
            let node = RegistryNode::new(RegistryNodeType::Capability, name.to_vec(), vec![]);
            RegistryLedgerSync::serialize_node(&node.unwrap())
        })
        .to_vec()
}

fn ledger_error<T>(result: Result<T, EngineBootError<()>>) -> LedgerError {
    match result {
        Err(EngineBootError::Ledger(error)) => error,
        Err(other) => panic!("unexpected {other:?}"),
        Ok(_) => panic!("unexpected success"),
    }
}

#[test]
fn os5_c1_v07_boot_and_rebuild_errors() {
    let fixture = Fixture::new("v07", &nodes());
    let engine = SovereignEngine::boot(
        &fixture.1,
        Mapper,
        sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
    )
    .unwrap();
    assert_eq!(engine.final_lsn(), Some(Lsn(2)));
    assert_eq!(fixture.rebuild().unwrap().1, Some(Lsn(2)));
    // Changes made after restoration and before the rebuild.
    assert_eq!(fixture.restored(), Some(Lsn(2)));
    let last = fs::read(fixture.segment(2)).unwrap();
    let mut damaged = last.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(fixture.segment(2), damaged).unwrap();
    assert_eq!(
        ledger_error(fixture.rebuild()),
        LedgerError::InvalidChecksum
    );
    fs::write(fixture.segment(2), last).unwrap();
    fs::remove_file(fixture.segment(1)).unwrap();
    assert_eq!(ledger_error(fixture.rebuild()), LedgerError::LsnSequenceGap);
}

#[test]
fn os5_c1_v15_rebuild_needs_the_final_history_check() {
    let fixture = Fixture::new("v15", &nodes());
    assert_eq!(fixture.restored(), Some(Lsn(2)));
    let history = fixture.0.join("records.trusted-history");
    let mut bytes = fs::read(&history).unwrap();
    bytes.extend_from_slice(&[0; 32]);
    fs::write(history, bytes).unwrap();
    assert_eq!(ledger_error(fixture.rebuild()), LedgerError::LsnSequenceGap);
}

#[cfg(unix)]
#[test]
fn os5_c1_v14_odd_name_becomes_readable_before_the_rebuild() {
    use std::os::unix::ffi::OsStringExt;
    let mut rejected = nodes();
    rejected[0] = b"not a registry node".to_vec();
    for (name, payloads) in [("v14", nodes()), ("v14-rejected", rejected)] {
        let fixture = Fixture::new(name, &payloads);
        let odd = std::ffi::OsString::from_vec(b"odd-\xff".to_vec());
        let target = fixture.0.join("target");
        std::os::unix::fs::symlink(&target, fixture.1.storage_root.join(odd)).unwrap();
        assert_eq!(fixture.restored(), Some(Lsn(2)));
        // Until the target exists, the rebuild behaves as it did before C1.
        match fixture.rebuild() {
            Ok((_, last)) => assert_eq!((name, last), ("v14", Some(Lsn(2)))),
            Err(EngineBootError::Registry(_)) => assert_eq!(name, "v14-rejected"),
            Err(other) => panic!("unexpected {other:?}"),
        }
        fs::write(target, b"").unwrap();
        assert_eq!(
            ledger_error(fixture.rebuild()),
            LedgerError::SegmentCorrupted
        );
    }
}
