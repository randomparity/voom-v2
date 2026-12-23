//! Per-file phase dispositions, dispatch scope, and continued-phase resolution.

use super::PhaseFile;
use std::collections::HashMap;

use voom_core::{FileVersionId, JobId, TicketId, VoomError};
use voom_store::repo::execution::tickets::{TicketState, WorkflowPhaseScope};

use crate::ControlPlane;

use crate::workflow::execution::executor::PlannedLineageGuard;

/// How all of a single file's nodes resolved for one phase.
#[derive(Clone, Debug)]
pub(super) enum Disposition {
    Blocked,
    Skipped,
    Planned { node_ids: Vec<String> },
}

pub(super) struct PhaseDispatchScope {
    pub(super) planned_count: usize,
    pub(super) lineage_guard: PlannedLineageGuard,
}

pub(super) fn phase_dispatch_scope(
    files: &[PhaseFile],
    dispositions: &[Disposition],
) -> Result<Option<PhaseDispatchScope>, VoomError> {
    if files.len() != dispositions.len() {
        return Err(VoomError::Internal(format!(
            "phase dispatch has {} files but {} dispositions",
            files.len(),
            dispositions.len()
        )));
    }
    let planned_count = dispositions
        .iter()
        .filter(|disposition| matches!(disposition, Disposition::Planned { .. }))
        .count();
    if planned_count == 0 {
        return Ok(None);
    }
    let expectations = files
        .iter()
        .zip(dispositions)
        .filter_map(|(file, disposition)| {
            matches!(disposition, Disposition::Planned { .. })
                .then_some((file.asset_id, file.version_id))
        })
        .collect::<Vec<_>>();
    let lineage_guard = PlannedLineageGuard::new(planned_count, expectations)?;
    Ok(Some(PhaseDispatchScope {
        planned_count,
        lineage_guard,
    }))
}

pub(super) fn continued_disposition(
    disposition: &Disposition,
    ticket_states: &[TicketState],
) -> Result<Disposition, VoomError> {
    let Disposition::Planned { node_ids } = disposition else {
        return Ok(disposition.clone());
    };
    if ticket_states.is_empty() {
        return Err(VoomError::Internal(format!(
            "continued phase has no tickets for planned nodes `{}`",
            node_ids.join("`, `")
        )));
    }
    let mut failed = false;
    for state in ticket_states {
        match state {
            TicketState::Succeeded => {}
            TicketState::Failed => failed = true,
            TicketState::Pending | TicketState::Ready | TicketState::Leased => {
                return Err(VoomError::Internal(format!(
                    "continued phase nodes `{}` retained non-terminal ticket state `{}`",
                    node_ids.join("`, `"),
                    state.as_str()
                )));
            }
        }
    }
    if failed {
        Ok(Disposition::Blocked)
    } else {
        Ok(disposition.clone())
    }
}

pub(super) fn phase_error_strategy(
    policy: &voom_policy::CompiledPolicy,
    phase_name: &str,
) -> Result<voom_policy::ErrorStrategy, VoomError> {
    let phase = policy
        .phases
        .iter()
        .find(|phase| phase.name == phase_name)
        .ok_or_else(|| {
            VoomError::PolicyExecution(format!(
                "phase `{phase_name}` is in phase_order but has no compiled phase"
            ))
        })?;
    match phase.on_error {
        None | Some(voom_policy::ErrorStrategy::Abort) => Ok(voom_policy::ErrorStrategy::Abort),
        Some(voom_policy::ErrorStrategy::Continue) => Ok(voom_policy::ErrorStrategy::Continue),
        Some(voom_policy::ErrorStrategy::Skip) => Err(VoomError::PolicyValidationError(format!(
            "phase `{phase_name}` declares unpublished on_error `skip`"
        ))),
    }
}

impl ControlPlane {
    pub(super) async fn continued_dispositions(
        &self,
        job_id: JobId,
        phase_ordinal: u32,
        files: &[PhaseFile],
        dispositions: &[Disposition],
    ) -> Result<Vec<Disposition>, VoomError> {
        if files.len() != dispositions.len() {
            return Err(VoomError::Internal(format!(
                "continued phase has {} files but {} dispositions",
                files.len(),
                dispositions.len()
            )));
        }
        if !dispositions
            .iter()
            .any(|disposition| matches!(disposition, Disposition::Planned { .. }))
        {
            return Ok(dispositions.to_vec());
        }
        let (workflow_id, workflow_pattern) =
            super::finalize::phase_workflow_scope(job_id, phase_ordinal);
        let mut tickets_by_node: HashMap<(&str, FileVersionId), Vec<TicketId>> = HashMap::new();
        let refs = self
            .tickets()
            .ticket_refs_for_workflow_phase(&WorkflowPhaseScope {
                job_id,
                exact_workflow_id: &workflow_id,
                file_workflow_pattern: &workflow_pattern,
            })
            .await?;
        for phase_ticket in &refs {
            if let (Some(node_id), Some(version_id)) =
                (&phase_ticket.node_id, phase_ticket.source_file_version_id)
            {
                tickets_by_node
                    .entry((node_id, version_id))
                    .or_default()
                    .push(phase_ticket.ticket_id);
            }
        }
        let mut planned_tickets: Vec<Vec<(&str, TicketId)>> = Vec::with_capacity(files.len());
        for (file, disposition) in files.iter().zip(dispositions) {
            let mut tickets = Vec::new();
            if let Disposition::Planned { node_ids } = disposition {
                for node_id in node_ids {
                    let workflow_node_id =
                        crate::workflow::plan::policy_bridge::policy_workflow_node_id(node_id);
                    let key = (workflow_node_id.as_str(), file.version_id);
                    tickets.extend(
                        tickets_by_node
                            .get(&key)
                            .into_iter()
                            .flatten()
                            .map(|ticket_id| (node_id.as_str(), *ticket_id)),
                    );
                }
            }
            planned_tickets.push(tickets);
        }
        let wanted: Vec<TicketId> = planned_tickets
            .iter()
            .flatten()
            .map(|(_, ticket_id)| *ticket_id)
            .collect();
        let ticket_states = self.tickets().ticket_states(&wanted).await?;
        let mut resolved = Vec::with_capacity(dispositions.len());
        for (disposition, tickets) in dispositions.iter().zip(&planned_tickets) {
            if !matches!(disposition, Disposition::Planned { .. }) {
                resolved.push(disposition.clone());
                continue;
            }
            let mut states = Vec::with_capacity(tickets.len());
            for (node_id, ticket_id) in tickets {
                let state = ticket_states.get(ticket_id).ok_or_else(|| {
                    VoomError::NotFound(format!(
                        "continued phase ticket {ticket_id} for node `{node_id}`"
                    ))
                })?;
                states.push(*state);
            }
            resolved.push(continued_disposition(disposition, &states)?);
        }
        Ok(resolved)
    }
}

#[cfg(test)]
#[path = "dispositions_test.rs"]
mod tests;
