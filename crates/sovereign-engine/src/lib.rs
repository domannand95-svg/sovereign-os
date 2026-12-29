//! Single-node Sovereign OS engine bootstrap.
//!
//! Authoritative core state is restored through sovereign-ledger. The registry
//! graph is a deterministic derived projection rebuilt from the same validated
//! ledger. Startup fails closed if the two projections do not reach the same LSN.

use std::error::Error;
use std::fmt;

use sovereign_core_asm::state::{StateTransition, StateVector};
use sovereign_ledger::domain_integration::{
    LedgerEventMapper, LedgerStateTransition, LedgerTransitionError,
};
use sovereign_ledger::{
    initialize_from_snapshot_or_replay, EventRecord, EventType, LedgerAppendEngine, LedgerConfig,
    LedgerError, Lsn, ReplayIterator, RestorationError, RestorationOutcome,
};
use sovereign_policy::{DirectivePolicy, DirectiveRequest, PolicyDecision, PolicyDenial};
use sovereign_registry::{RegistryError, RegistryGraph, RegistryLedgerSync, RegistryLimits};

/// A successfully booted single-node engine.
pub struct SovereignEngine {
    config: LedgerConfig,
    restoration: Box<RestorationOutcome>,
    registry: RegistryGraph,
    final_lsn: Option<Lsn>,
    requires_restart: bool,
}

impl SovereignEngine {
    /// Restores authoritative state and rebuilds all derived runtime projections.
    pub fn boot<M>(
        config: &LedgerConfig,
        mapper: M,
        limits: RegistryLimits,
    ) -> Result<Self, EngineBootError<M::Error>>
    where
        M: LedgerEventMapper,
    {
        let restoration = initialize_from_snapshot_or_replay(config, mapper)
            .map_err(EngineBootError::Restoration)?;
        let (registry, projected_final_lsn) =
            rebuild_registry::<M::Error>(config, restoration.final_lsn, limits)?;

        if projected_final_lsn != restoration.final_lsn {
            return Err(EngineBootError::ProjectionTailMismatch {
                restored: restoration.final_lsn,
                projected: projected_final_lsn,
            });
        }

        let final_lsn = restoration.final_lsn;

        Ok(Self {
            config: config.clone(),
            restoration: Box::new(restoration),
            registry,
            final_lsn,
            requires_restart: false,
        })
    }

    /// Evaluates, preflights, durably appends, and publishes one directive.
    ///
    /// Live state and the registry graph are replaced only after the ledger record
    /// has been appended and synchronized successfully. Directives are always
    /// appended to the ledger configured at boot.
    pub fn submit_directive<P, M>(
        &mut self,
        policy: &P,
        mapper: &M,
        event_type: EventType,
        payload: &[u8],
    ) -> Result<DirectiveReceipt, DirectiveError<M::Error, P::Error>>
    where
        P: DirectivePolicy,
        M: LedgerEventMapper,
    {
        if self.requires_restart {
            return Err(DirectiveError::Ledger(LedgerError::CommitAmbiguous));
        }

        match policy
            .evaluate(DirectiveRequest::new(event_type, payload))
            .map_err(DirectiveError::Policy)?
        {
            PolicyDecision::Allow => {}
            PolicyDecision::Deny(reason) => return Err(DirectiveError::Denied(reason)),
        }

        let mut append =
            LedgerAppendEngine::bootstrap(self.config.clone()).map_err(DirectiveError::Ledger)?;
        let lsn = append.next_lsn();
        let record = EventRecord {
            lsn,
            event_type,
            payload,
            checksum: 0,
        };

        let transition =
            LedgerStateTransition::from_event(&record, mapper).map_err(DirectiveError::Mapping)?;
        let mut staged_registry = self.registry.clone();
        RegistryLedgerSync::ingest_record(&mut staged_registry, &record)
            .map_err(DirectiveError::Registry)?;

        let mut staged_state = self.restoration.state.clone();
        transition
            .apply(&mut staged_state)
            .map_err(DirectiveError::StateApplication)?;

        let append_result = append.append(event_type, payload);
        self.observe_append_result(append_result)
            .map_err(DirectiveError::Ledger)?;

        self.restoration.state = staged_state;
        self.registry = staged_registry;
        self.final_lsn = Some(lsn);

        Ok(DirectiveReceipt { lsn })
    }

    fn observe_append_result(
        &mut self,
        result: Result<Lsn, LedgerError>,
    ) -> Result<Lsn, LedgerError> {
        if let Err(LedgerError::CommitAmbiguous) = &result {
            self.requires_restart = true;
        }
        result
    }

    /// Returns the current authoritative state.
    pub fn state(&self) -> &StateVector {
        &self.restoration.state
    }

    /// Returns the deterministic registry projection.
    pub fn registry(&self) -> &RegistryGraph {
        &self.registry
    }

    /// Returns the ledger position shared by all boot projections.
    pub fn final_lsn(&self) -> Option<Lsn> {
        self.final_lsn
    }

    /// Returns restoration source and diagnostic evidence.
    pub fn restoration(&self) -> &RestorationOutcome {
        &self.restoration
    }
}

/// Evidence that one directive was durably admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectiveReceipt {
    pub lsn: Lsn,
}

/// Fail-closed directive-admission errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectiveError<MapperError, PolicyError> {
    Policy(PolicyError),
    Denied(PolicyDenial),
    Mapping(MapperError),
    StateApplication(LedgerTransitionError),
    Registry(RegistryError),
    Ledger(LedgerError),
}

impl<MapperError, PolicyError> fmt::Display for DirectiveError<MapperError, PolicyError>
where
    MapperError: fmt::Display,
    PolicyError: fmt::Display,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Policy(error) => write!(formatter, "policy evaluation failed: {error}"),
            Self::Denied(reason) => write!(formatter, "directive denied: {reason:?}"),
            Self::Mapping(error) => write!(formatter, "directive mapping failed: {error}"),
            Self::StateApplication(error) => {
                write!(formatter, "directive state application failed: {error:?}")
            }
            Self::Registry(error) => write!(formatter, "registry preflight failed: {error}"),
            Self::Ledger(error) => write!(formatter, "directive persistence failed: {error}"),
        }
    }
}

impl<MapperError, PolicyError> Error for DirectiveError<MapperError, PolicyError>
where
    MapperError: Error + 'static,
    PolicyError: Error + 'static,
{
}

/// Fatal failures that prevent the engine from publishing live state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineBootError<MapperError> {
    /// Authoritative state restoration failed.
    Restoration(RestorationError<MapperError>),
    /// The registry projection could not read the ledger.
    Ledger(LedgerError),
    /// A registry record was invalid or violated graph invariants.
    Registry(RegistryError),
    /// Authoritative and derived projections stopped at different records.
    ProjectionTailMismatch {
        restored: Option<Lsn>,
        projected: Option<Lsn>,
    },
}

impl<MapperError> fmt::Display for EngineBootError<MapperError>
where
    MapperError: fmt::Display,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Restoration(error) => write!(formatter, "state restoration failed: {error}"),
            Self::Ledger(error) => write!(formatter, "registry ledger replay failed: {error}"),
            Self::Registry(error) => write!(formatter, "registry projection failed: {error}"),
            Self::ProjectionTailMismatch {
                restored,
                projected,
            } => write!(
                formatter,
                "engine projections diverged: restored {restored:?}, projected {projected:?}"
            ),
        }
    }
}

impl<MapperError> Error for EngineBootError<MapperError> where MapperError: Error + 'static {}

fn rebuild_registry<MapperError>(
    config: &LedgerConfig,
    expected_final_lsn: Option<Lsn>,
    limits: RegistryLimits,
) -> Result<(RegistryGraph, Option<Lsn>), EngineBootError<MapperError>> {
    let mut graph = RegistryGraph::new(limits);
    if expected_final_lsn.is_none() {
        return Ok((graph, None));
    }

    let mut replay =
        ReplayIterator::bootstrap_canonical(config.clone()).map_err(EngineBootError::Ledger)?;
    let mut projected_final_lsn = None;

    while let Some(record_result) = replay.next_record() {
        let record = record_result.map_err(EngineBootError::Ledger)?;
        RegistryLedgerSync::ingest_record(&mut graph, &record)
            .map_err(EngineBootError::Registry)?;
        projected_final_lsn = Some(record.lsn);
    }

    Ok((graph, projected_final_lsn))
}

#[cfg(test)]
mod canonical_checks;

#[cfg(test)]
mod tests {
    use super::*;
    use sovereign_core_asm::state::{StateCoordinate, StateError, STATE_SLOT_CAPACITY};
    use sovereign_ledger::domain_integration::MappedLedgerWrite;
    use sovereign_ledger::{EventRecord, EventType, LedgerAppendEngine};
    use sovereign_policy::EventTypeAllowlist;
    use sovereign_registry::{RegistryNode, RegistryNodeType};
    use std::fs;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MappingError {
        InvalidCoordinate,
    }

    impl fmt::Display for MappingError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "invalid state coordinate")
        }
    }

    impl Error for MappingError {}

    #[derive(Clone, Copy)]
    struct LsnMapper;

    impl LedgerEventMapper for LsnMapper {
        type Error = MappingError;

        fn map<'payload>(
            &self,
            event: &EventRecord<'payload>,
        ) -> Result<MappedLedgerWrite<'payload>, Self::Error> {
            let coordinate = StateCoordinate::new(event.lsn.get() as u32)
                .map_err(|_| MappingError::InvalidCoordinate)?;
            Ok(MappedLedgerWrite::new(coordinate, event.payload))
        }
    }

    #[derive(Clone, Copy)]
    struct RejectingMapper;

    impl LedgerEventMapper for RejectingMapper {
        type Error = MappingError;

        fn map<'payload>(
            &self,
            _event: &EventRecord<'payload>,
        ) -> Result<MappedLedgerWrite<'payload>, Self::Error> {
            Err(MappingError::InvalidCoordinate)
        }
    }

    fn config(name: &str) -> LedgerConfig {
        let root =
            std::env::temp_dir().join(format!("sovereign_engine_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        LedgerConfig::new(root)
    }

    #[test]
    fn os5_sv13_real_first_read_exhaustion_blocks_boot() {
        use sovereign_ledger::{snapshot_candidates_descending, RejectionReason};
        let cfg = config("sv13");
        let node =
            RegistryNode::new(RegistryNodeType::Capability, b"inert".to_vec(), vec![]).unwrap();
        let mut writer = LedgerAppendEngine::bootstrap(cfg.clone()).unwrap();
        writer
            .append(
                EventType::RegistryMutation,
                &RegistryLedgerSync::serialize_node(&node),
            )
            .unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&cfg)
                .unwrap()
                .tail_lsn,
            Some(Lsn(0))
        );
        // Embedded zero LSN disagrees with each filename. No second read is needed.
        for n in 1..=2 {
            fs::File::create(cfg.storage_root.join(format!("{n:016x}.snap")))
                .unwrap()
                .set_len(64 * 1024 * 1024)
                .unwrap();
        }
        let before = snapshot_candidates_descending(&cfg).unwrap();
        assert!(before.candidates.is_empty());
        assert_eq!(before.rejected.len(), 2);
        assert!(before
            .rejected
            .iter()
            .all(|r| r.reason == RejectionReason::FilenameMismatch));
        assert!(SovereignEngine::boot(
            &cfg,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap()
        )
        .unwrap()
        .registry()
        .contains(&node.caid()));
        fs::write(cfg.storage_root.join("0000000000000003.snap"), [0; 8]).unwrap();
        assert_eq!(
            snapshot_candidates_descending(&cfg),
            Err(LedgerError::SnapshotResourceRefused)
        );
        assert!(matches!(
            initialize_from_snapshot_or_replay(&cfg, LsnMapper),
            Err(RestorationError::Ledger(
                LedgerError::SnapshotResourceRefused
            ))
        ));
        assert!(matches!(
            SovereignEngine::boot(
                &cfg,
                LsnMapper,
                sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap()
            ),
            Err(EngineBootError::Restoration(RestorationError::Ledger(
                LedgerError::SnapshotResourceRefused
            )))
        ));
        fs::remove_dir_all(&cfg.storage_root).unwrap();
        fs::remove_file(cfg.storage_root.with_extension("trusted-history")).unwrap();
    }
    #[test]
    fn os5_v10_directive_configuration_refusal() {
        let cfg = config("os5_v10");
        let policy = EventTypeAllowlist::new(&[EventType::RegistryMutation]);
        let mut engine = SovereignEngine::boot(
            &cfg,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let first =
            RegistryNode::new(RegistryNodeType::Capability, b"one".to_vec(), vec![]).unwrap();
        let second =
            RegistryNode::new(RegistryNodeType::Capability, b"two".to_vec(), vec![]).unwrap();
        let payload = RegistryLedgerSync::serialize_node(&second);
        engine
            .submit_directive(
                &policy,
                &LsnMapper,
                EventType::RegistryMutation,
                &RegistryLedgerSync::serialize_node(&first),
            )
            .unwrap();
        let root = sovereign_ledger::compute_state_root(engine.state());
        let before = sovereign_ledger::discover_ledger_tail(&cfg).unwrap();
        assert_eq!(before.tail_lsn, Some(Lsn(0)));

        engine.config.max_segment_size = isize::MAX as usize + 1;
        assert_eq!(
            engine
                .submit_directive(&policy, &LsnMapper, EventType::RegistryMutation, &payload)
                .unwrap_err(),
            DirectiveError::Ledger(LedgerError::SegmentResourceRefused)
        );
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&cfg).unwrap(),
            before
        );
        assert_eq!(engine.final_lsn(), before.tail_lsn);
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), root);
        assert!(engine.registry().contains(&first.caid()));
        assert!(!engine.registry().contains(&second.caid()));
        assert!(!engine.requires_restart);

        engine.config.max_segment_size = cfg.max_segment_size;
        assert_eq!(
            engine
                .submit_directive(&policy, &LsnMapper, EventType::RegistryMutation, &payload)
                .unwrap()
                .lsn,
            Lsn(1)
        );
        fs::remove_dir_all(&cfg.storage_root).unwrap();
        fs::remove_file(cfg.storage_root.with_extension("trusted-history")).unwrap();
    }

    #[test]
    fn os5_v11_registry_configuration_refusal() {
        let mut cfg = config("os5_v11");
        let node =
            RegistryNode::new(RegistryNodeType::Capability, b"registry".to_vec(), vec![]).unwrap();
        let mut writer = LedgerAppendEngine::bootstrap(cfg.clone()).unwrap();
        writer
            .append(
                EventType::RegistryMutation,
                &RegistryLedgerSync::serialize_node(&node),
            )
            .unwrap();
        writer.flush().unwrap();
        drop(writer);
        let restored = initialize_from_snapshot_or_replay(&cfg, LsnMapper).unwrap();
        assert_eq!(restored.final_lsn, Some(Lsn(0)));
        assert!(rebuild_registry::<MappingError>(
            &cfg,
            restored.final_lsn,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap()
        )
        .unwrap()
        .0
        .contains(&node.caid()));
        cfg.max_segment_size = isize::MAX as usize + 1;
        assert!(matches!(
            rebuild_registry::<MappingError>(
                &cfg,
                restored.final_lsn,
                sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap()
            ),
            Err(EngineBootError::Ledger(LedgerError::SegmentResourceRefused))
        ));
        fs::remove_dir_all(&cfg.storage_root).unwrap();
        fs::remove_file(cfg.storage_root.with_extension("trusted-history")).unwrap();
    }

    #[test]
    fn empty_storage_boots_empty_engine() {
        let config = config("empty");
        let engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();

        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        let coordinate = StateCoordinate::new(0).unwrap();
        assert!(engine.state().get(coordinate).is_empty());
    }

    #[test]
    fn boot_restores_state_and_rebuilds_registry_to_same_tail() {
        let config = config("registry_projection");
        let node = RegistryNode::new(
            RegistryNodeType::Capability,
            b"v0.1-capability".to_vec(),
            vec![],
        )
        .unwrap();
        let caid = node.caid();
        let payload = RegistryLedgerSync::serialize_node(&node);

        let mut append = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        assert_eq!(
            append
                .append(EventType::RegistryMutation, &payload)
                .unwrap(),
            Lsn(0)
        );
        append.flush().unwrap();

        let engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();

        assert_eq!(engine.final_lsn(), Some(Lsn(0)));
        assert!(engine.registry().contains(&caid));
        let coordinate = StateCoordinate::new(0).unwrap();
        assert_eq!(engine.state().get(coordinate).read_bytes(), payload);

        fs::remove_dir_all(&config.storage_root).unwrap();
    }

    #[test]
    fn malformed_registry_projection_prevents_engine_publication() {
        let config = config("malformed_registry");
        let mut append = LedgerAppendEngine::bootstrap(config.clone()).unwrap();
        append
            .append(EventType::RegistryMutation, b"malformed")
            .unwrap();
        append.flush().unwrap();

        let error = match SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        ) {
            Err(error) => error,
            Ok(_) => panic!("malformed registry projection unexpectedly booted"),
        };
        assert_eq!(
            error,
            EngineBootError::Registry(RegistryError::SchemaViolation)
        );

        fs::remove_dir_all(&config.storage_root).unwrap();
    }
    #[test]
    fn allowed_directive_persists_publishes_and_reconstructs_after_restart() {
        let config = config("directive_restart");
        let node = RegistryNode::new(
            RegistryNodeType::Capability,
            b"admitted-capability".to_vec(),
            vec![],
        )
        .unwrap();
        let caid = node.caid();
        let payload = RegistryLedgerSync::serialize_node(&node);
        let policy = EventTypeAllowlist::new(&[EventType::RegistryMutation]);
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();

        let receipt = engine
            .submit_directive(&policy, &LsnMapper, EventType::RegistryMutation, &payload)
            .unwrap();
        assert_eq!(receipt.lsn, Lsn(0));
        assert_eq!(engine.final_lsn(), Some(Lsn(0)));
        assert!(engine.registry().contains(&caid));
        let live_root = sovereign_ledger::compute_state_root(engine.state());

        drop(engine);
        let restarted = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        assert_eq!(restarted.final_lsn(), Some(Lsn(0)));
        assert!(restarted.registry().contains(&caid));
        assert_eq!(
            sovereign_ledger::compute_state_root(restarted.state()),
            live_root
        );
        fs::remove_dir_all(&config.storage_root).unwrap();
    }

    #[test]
    fn denied_directive_changes_neither_memory_nor_ledger() {
        let config = config("directive_denied");
        let node = RegistryNode::new(
            RegistryNodeType::Capability,
            b"denied-capability".to_vec(),
            vec![],
        )
        .unwrap();
        let payload = RegistryLedgerSync::serialize_node(&node);
        let policy = EventTypeAllowlist::denies_all();
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let before = sovereign_ledger::compute_state_root(engine.state());

        let error = engine
            .submit_directive(&policy, &LsnMapper, EventType::RegistryMutation, &payload)
            .unwrap_err();
        assert_eq!(error, DirectiveError::Denied(PolicyDenial::EventTypeDenied));
        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), before);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&config)
                .unwrap()
                .tail_lsn,
            None
        );
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn malformed_registry_directive_fails_preflight_without_persistence() {
        let config = config("directive_malformed");
        let policy = EventTypeAllowlist::new(&[EventType::RegistryMutation]);
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let before = sovereign_ledger::compute_state_root(engine.state());

        let error = engine
            .submit_directive(
                &policy,
                &LsnMapper,
                EventType::RegistryMutation,
                b"malformed",
            )
            .unwrap_err();
        assert_eq!(
            error,
            DirectiveError::Registry(RegistryError::SchemaViolation)
        );
        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), before);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&config)
                .unwrap()
                .tail_lsn,
            None
        );
        fs::remove_dir_all(&config.storage_root).unwrap();
    }

    #[test]
    fn rejected_mapping_changes_neither_memory_nor_ledger() {
        let config = config("directive_mapping_rejected");
        let node = RegistryNode::new(
            RegistryNodeType::Capability,
            b"unmapped-capability".to_vec(),
            vec![],
        )
        .unwrap();
        let payload = RegistryLedgerSync::serialize_node(&node);
        let policy = EventTypeAllowlist::new(&[EventType::RegistryMutation]);
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let before = sovereign_ledger::compute_state_root(engine.state());

        let error = engine
            .submit_directive(
                &policy,
                &RejectingMapper,
                EventType::RegistryMutation,
                &payload,
            )
            .unwrap_err();
        assert_eq!(
            error,
            DirectiveError::Mapping(MappingError::InvalidCoordinate)
        );
        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), before);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&config)
                .unwrap()
                .tail_lsn,
            None
        );
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn oversized_state_write_fails_before_persistence() {
        let config = config("directive_oversized_state");
        let policy = EventTypeAllowlist::new(&[EventType::KernelDirective]);
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let before = sovereign_ledger::compute_state_root(engine.state());
        let oversized = vec![0xA5_u8; STATE_SLOT_CAPACITY + 1];

        let error = engine
            .submit_directive(&policy, &LsnMapper, EventType::KernelDirective, &oversized)
            .unwrap_err();
        assert_eq!(
            error,
            DirectiveError::StateApplication(LedgerTransitionError::Storage(
                StateError::PayloadTooLarge
            ))
        );
        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), before);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&config)
                .unwrap()
                .tail_lsn,
            None
        );
        let _ = fs::remove_dir_all(&config.storage_root);
    }

    #[test]
    fn ambiguous_append_poison_blocks_further_directives_until_restart() {
        let config = config("directive_ambiguous_append");
        let policy = EventTypeAllowlist::new(&[EventType::KernelDirective]);
        let mut engine = SovereignEngine::boot(
            &config,
            LsnMapper,
            sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
        )
        .unwrap();
        let before = sovereign_ledger::compute_state_root(engine.state());

        assert_eq!(
            engine.observe_append_result(Err(LedgerError::CommitAmbiguous)),
            Err(LedgerError::CommitAmbiguous)
        );

        let error = engine
            .submit_directive(
                &policy,
                &LsnMapper,
                EventType::KernelDirective,
                b"must-not-persist",
            )
            .unwrap_err();

        assert_eq!(error, DirectiveError::Ledger(LedgerError::CommitAmbiguous));
        assert_eq!(engine.final_lsn(), None);
        assert!(engine.registry().is_empty());
        assert_eq!(sovereign_ledger::compute_state_root(engine.state()), before);
        assert_eq!(
            sovereign_ledger::discover_ledger_tail(&config)
                .unwrap()
                .tail_lsn,
            None
        );

        let _ = fs::remove_dir_all(&config.storage_root);
    }

    mod snapshot_list_tests {
        use super::super::*;
        use sovereign_core_asm::state::StateCoordinate;
        use sovereign_ledger::domain_integration::MappedLedgerWrite;
        use sovereign_registry::{RegistryNode, RegistryNodeType};
        use std::fs;

        #[derive(Clone, Copy)]
        struct Mapper;
        impl LedgerEventMapper for Mapper {
            type Error = std::convert::Infallible;
            fn map<'p>(
                &self,
                event: &EventRecord<'p>,
            ) -> Result<MappedLedgerWrite<'p>, Self::Error> {
                let slot = StateCoordinate::new(event.lsn.get() as u32).unwrap();
                Ok(MappedLedgerWrite::new(slot, event.payload))
            }
        }

        /// A ledger holding one inert registry node, removed on drop.
        struct Dir(LedgerConfig);
        impl Dir {
            fn new(name: &str) -> Self {
                let name = format!("os5_bv_engine_{name}_{}", std::process::id());
                let root = std::env::temp_dir().join(name);
                let _ = fs::remove_dir_all(&root);
                let dir = Self(LedgerConfig::new(root));
                let node =
                    RegistryNode::new(RegistryNodeType::Capability, b"inert".to_vec(), vec![])
                        .unwrap();
                let mut writer = LedgerAppendEngine::bootstrap(dir.0.clone()).unwrap();
                let payload = RegistryLedgerSync::serialize_node(&node);
                writer
                    .append(EventType::RegistryMutation, &payload)
                    .unwrap();
                writer.flush().unwrap();
                dir
            }
            fn put(&self, name: &str, bytes: &[u8]) {
                fs::write(self.0.storage_root.join(name), bytes).unwrap();
            }
            fn boot(&self) -> Result<SovereignEngine, EngineBootError<std::convert::Infallible>> {
                SovereignEngine::boot(
                    &self.0,
                    Mapper,
                    sovereign_registry::RegistryLimits::new(16, 32, 8, 512, 512).unwrap(),
                )
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0.storage_root);
                let _ = fs::remove_file(self.0.storage_root.with_extension("trusted-history"));
            }
        }

        fn assert_refused(dir: &Dir, error: LedgerError, text: &str) {
            let refused = dir.boot().err().unwrap();
            let expected = EngineBootError::Restoration(RestorationError::Ledger(error));
            assert_eq!(refused, expected);
            assert_eq!(refused.to_string(), text);
        }

        #[test]
        fn os5_bv22a_candidate_limit_blocks_boot() {
            let dir = Dir::new("22a");
            for lsn in 1..=2_049_u64 {
                // Zero-payload legacy envelope: LSN, root, length, CRC32C.
                let mut bytes = lsn.to_be_bytes().to_vec();
                bytes.extend([0; 36]);
                bytes.extend(sovereign_ledger::crc32c(&bytes).to_be_bytes());
                dir.put(&format!("{lsn:016x}.snap"), &bytes);
            }
            assert_refused(
                &dir,
                LedgerError::SnapshotCandidateLimitReached,
                "state restoration failed: ledger error: snapshot candidate limit reached",
            );
            let extra = dir.0.storage_root.join(format!("{:016x}.snap", 2_049));
            fs::remove_file(extra).unwrap();
            let engine = dir.boot().unwrap();
            let validation = &engine.restoration().diagnostics.validation;
            assert_eq!(validation.envelope_valid, 2_048);
            assert_eq!(validation.rejections.len(), 2_048);
        }

        #[test]
        fn os5_bv22a_slice_a_refusal_keeps_its_text() {
            let dir = Dir::new("22s");
            for n in 1..=2 {
                let name = format!("{n:016x}.snap");
                let file = fs::File::create(dir.0.storage_root.join(name)).unwrap();
                file.set_len(64 * 1024 * 1024).unwrap();
            }
            dir.put("0000000000000003.snap", &[0; 8]);
            assert_refused(
                &dir,
                LedgerError::SnapshotResourceRefused,
                "state restoration failed: ledger error: snapshot resource refused",
            );
        }

        /// A constructed display check. It is not an end-to-end storage failure.
        #[test]
        fn os5_bv22c_list_storage_refusal_display() {
            let error: EngineBootError<std::convert::Infallible> = EngineBootError::Restoration(
                RestorationError::Ledger(LedgerError::SnapshotListStorageRefused),
            );
            assert_eq!(
                error.to_string(),
                "state restoration failed: ledger error: snapshot list storage refused"
            );
        }

        #[test]
        fn os5_bv23_omitted_count_is_readable_after_boot() {
            let dir = Dir::new("23");
            for n in 0..2_053 {
                dir.put(&format!("bad{n}.snap"), b"");
            }
            let engine = dir.boot().unwrap();
            let validation = &engine.restoration().diagnostics.validation;
            assert_eq!(validation.rejections.len(), 2_048);
            assert_eq!(validation.rejections_omitted, 5);
            assert_eq!(validation.filename_mismatch, 2_053);
        }
    }

    #[test]
    fn os7_r11_r12_r18_r20_r21_r24_live_and_restart() {
        use sovereign_registry::{RegistryLimitKind::*, RegistryLimits};
        let cfg = config("os7_live_replay");
        let limits = RegistryLimits::new(2, 1, 1, 8, 9).unwrap();
        let policy = EventTypeAllowlist::new(&[
            EventType::RegistryMutation,
            EventType::KernelDirective,
            EventType::CapabilityPromotion,
        ]);
        let root = RegistryNode::new(RegistryNodeType::Actor, vec![1], vec![]).unwrap();
        let child =
            RegistryNode::new(RegistryNodeType::Capability, vec![2], vec![root.caid()]).unwrap();
        let mut live = SovereignEngine::boot(&cfg, LsnMapper, limits).unwrap();
        let payload = RegistryLedgerSync::serialize_node(&root);
        live.submit_directive(&policy, &LsnMapper, EventType::RegistryMutation, &payload)
            .unwrap();
        live.submit_directive(&policy, &LsnMapper, EventType::KernelDirective, b"noop")
            .unwrap();
        live.submit_directive(
            &policy,
            &LsnMapper,
            EventType::CapabilityPromotion,
            &RegistryLedgerSync::serialize_node(&child),
        )
        .unwrap();
        let state = sovereign_ledger::compute_state_root(live.state());
        let tail = Some(Lsn(2));
        let beyond = RegistryNode::new(RegistryNodeType::Actor, vec![3], vec![]).unwrap();
        for (data, expected) in [
            (vec![1], RegistryError::SchemaViolation),
            (payload, RegistryError::DuplicateEntity),
            (
                RegistryLedgerSync::serialize_node(&beyond),
                RegistryError::LimitExceeded(Nodes),
            ),
        ] {
            assert!(
                matches!(live.submit_directive(&policy,&LsnMapper,EventType::RegistryMutation,&data),Err(DirectiveError::Registry(e)) if e==expected)
            );
            assert_eq!(live.final_lsn(), tail);
            assert_eq!(state, sovereign_ledger::compute_state_root(live.state()));
            assert!(!live.registry().contains(&beyond.caid()));
        }
        let lineage = live.registry().resolve_lineage(&child.caid()).unwrap();
        assert_eq!(lineage, vec![root.caid(), child.caid()]);
        drop(live);
        let replay = SovereignEngine::boot(&cfg, LsnMapper, limits).unwrap();
        assert_eq!(replay.final_lsn(), tail);
        assert_eq!(state, sovereign_ledger::compute_state_root(replay.state()));
        assert_eq!(
            lineage,
            replay.registry().resolve_lineage(&child.caid()).unwrap()
        );
        println!("live/restart LSN 2 nodes 2 edges 1 depth 1 equal state and lineage");
        drop(replay);
        let reduced = RegistryLimits::new(2, 1, 1, 7, 9).unwrap();
        assert!(matches!(
            SovereignEngine::boot(&cfg, LsnMapper, reduced),
            Err(EngineBootError::Registry(RegistryError::LimitExceeded(
                InsertionWork
            )))
        ));
        assert_eq!(
            SovereignEngine::boot(&cfg, LsnMapper, limits)
                .unwrap()
                .final_lsn(),
            tail
        );
    }
}
