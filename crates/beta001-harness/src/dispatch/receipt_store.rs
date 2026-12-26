//! ADAM-012-D / 012-E: Execution Receipt Store & Causal Lineage Journal

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use super::dispatcher::{DispatchError, ReservationState};
use crate::state::{compute_genesis_transition_root, StateTransitionReceipt};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalExecutionStatus {
    Committed,
    RolledBack { reason: String },
}

/// Unified journal managing in-flight reservations, lineage roots, and immutable transition receipts.
#[derive(Debug)]
pub struct ExecutionReceiptStore {
    reservations: Mutex<HashMap<String, ReservationState>>,
    used_approvals: Mutex<HashSet<(String, String)>>,
    receipts: Mutex<HashMap<String, StateTransitionReceipt>>,
    current_transition_root: Mutex<String>,
}

impl Default for ExecutionReceiptStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionReceiptStore {
    pub fn new() -> Self {
        Self {
            reservations: Mutex::new(HashMap::new()),
            used_approvals: Mutex::new(HashSet::new()),
            receipts: Mutex::new(HashMap::new()),
            current_transition_root: Mutex::new(compute_genesis_transition_root()),
        }
    }

    /// Retrieves the current causal transition root.
    pub fn current_transition_root(&self) -> String {
        self.current_transition_root.lock().unwrap().clone()
    }

    /// Checks if a terminal transition receipt already exists for this execution_id.
    pub fn get_receipt(&self, execution_id: &str) -> Option<StateTransitionReceipt> {
        let receipts = self.receipts.lock().unwrap();
        receipts.get(execution_id).cloned()
    }

    /// Atomically attempts to reserve dispatch (CLAIMED -> DISPATCH_RESERVED).
    pub fn reserve(&self, execution_id: &str) -> Result<(), DispatchError> {
        self.reserve_unless(execution_id, false)
    }

    fn reserve_unless(&self, execution_id: &str, approval_used: bool) -> Result<(), DispatchError> {
        let mut guard = self.reservations.lock().unwrap();
        if let Some(state) = guard.get(execution_id) {
            return match state {
                ReservationState::DispatchReserved => Err(DispatchError::DispatchAlreadyReserved(
                    execution_id.to_string(),
                )),
                ReservationState::Committed | ReservationState::RolledBack => Err(
                    DispatchError::TerminalStateAlreadyExists(execution_id.to_string()),
                ),
            };
        }
        if approval_used {
            return Err(DispatchError::DispatchAlreadyReserved(
                execution_id.to_string(),
            ));
        }
        guard.insert(execution_id.to_string(), ReservationState::DispatchReserved);
        Ok(())
    }

    /// Reserves dispatch for an approved execution, once for each approval of a proposal.
    pub fn reserve_authorized(
        &self,
        execution_id: &str,
        proposal_id: &str,
        receipt_id: &str,
    ) -> Result<(), DispatchError> {
        let mut used = self.used_approvals.lock().unwrap();
        self.reserve_unless(
            execution_id,
            !used.insert((proposal_id.to_string(), receipt_id.to_string())),
        )
    }

    /// Commits an immutable terminal transition receipt, advances transition root, and transitions reservation status.
    pub fn record_terminal_receipt(&self, receipt: StateTransitionReceipt) {
        let exec_str = receipt.execution_id.as_str().to_string();
        let target_state = match receipt.status {
            TerminalExecutionStatus::Committed => ReservationState::Committed,
            TerminalExecutionStatus::RolledBack { .. } => ReservationState::RolledBack,
        };

        let mut reservations = self.reservations.lock().unwrap();
        let mut receipts = self.receipts.lock().unwrap();
        let mut root_guard = self.current_transition_root.lock().unwrap();

        *root_guard = receipt.transition_root.clone();
        reservations.insert(exec_str.clone(), target_state);
        receipts.insert(exec_str, receipt);
    }
}
