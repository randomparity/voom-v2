#![cfg_attr(
    test,
    expect(
        clippy::unwrap_used,
        clippy::panic,
        reason = "tests favor unwrap/panic over plumbing Result<()> through every assertion"
    )
)]
//! Application services and orchestration over Voom's durable repositories.
//!
//! Responsibility boundaries:
//! - `cases` contains request-scoped CRUD and use cases. Audited mutations compose
//!   repository writes and event appends in one transaction.
//! - operation modules such as `artifact`, `audio`, `remux`, and `transcode` run
//!   worker-backed pipelines, validate results, and coordinate commit or recovery.
//! - `workflow` coordinates deterministic plans across files, including durable
//!   progress, bounded admission, resume, and reporting.
//!
//! `voom-store` owns schema access and reusable repositories; this crate owns
//! orchestration-scoped transactions. Policy compilation and deterministic plan
//! projection stay in `voom-policy` and `voom-plan`.

use std::sync::{Arc, Mutex};

use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use voom_core::{Clock, NodeId, SystemClock, VoomError};
use voom_store::repo::{
    audit::events::SqliteEventRepo,
    execution::{
        file_history::SqliteFileHistoryRepo, jobs::SqliteJobRepo,
        kept_originals::SqliteKeptOriginalRepo, leases::SqliteLeaseRepo,
        node_incarnations::SqliteNodeIncarnationRepo, nodes::SqliteNodeRepo,
        policy_decisions::SqlitePolicyDecisionRepo,
        remote_idempotency::SqliteRemoteIdempotencyRepo,
        scheduler_decisions::SqliteSchedulerDecisionRepo,
        scheduler_node_limits::SqliteSchedulerNodeLimitRepo, tickets::SqliteTicketRepo,
        tool_runs::SqliteToolRunRepo, workers::SqliteWorkerRepo,
        workflow_progress::SqliteWorkflowProgressRepo,
        workflow_summaries::SqliteWorkflowSummaryRepo,
    },
    external::SqliteExternalSystemRepo,
    issues::SqliteIssueRepo,
    library::SqliteLibraryRepo,
    media::{
        artifact_access_plans::SqliteArtifactAccessPlanRepo,
        artifact_commit_intents::SqliteArtifactCommitIntentRepo, artifacts::SqliteArtifactRepo,
        backups::SqliteBackupRepo, bundles::SqliteBundleRepo, identity::SqliteIdentityRepo,
        original_swaps::SqliteOriginalSwapRepo, quality_checks::SqliteQualityCheckRepo,
        use_leases::SqliteUseLeaseRepo,
    },
    policy::{
        policies::SqlitePolicyRepo, policy_inputs::SqlitePolicyInputRepo,
        quality_scoring_profiles::SqliteQualityScoringProfileRepo,
        safety_policies::SqliteSafetyPolicyRepo, scheduling_policies::SqliteSchedulingPolicyRepo,
        video_profiles::SqliteVideoProfileRepo,
    },
    scan::sessions::SqliteScanSessionRepo,
};
use voom_store::{SchemaState, StorePool, probe_schema};

pub mod artifact;
pub mod audio;
mod cases;
mod health;
mod kept_originals;
mod local_worker;
mod media_snapshot;
mod node_auth;
mod operation_source;
pub mod remux;
pub mod scan;
pub(crate) mod scheduler;
pub mod transcode;
mod video_hardware;
pub(crate) mod worker_process;
pub mod workflow;

pub use health::{HealthDiagnostic, HealthPlane, HealthSnapshot};

pub mod execution {
    pub use crate::cases::execution::remote_execution::{
        ActivatedWorker, RemoteAcquireInput, RemoteAcquireOutcome, RemoteActivateInput,
        RemoteActivateOutcome, RemoteArtifactAccessPlan, RemoteCompleteInput,
        RemoteCompleteOutcome, RemoteDeactivateInput, RemoteDeactivateOutcome, RemoteFailInput,
        RemoteFailOutcome, RemoteLeaseDispatch, RemoteLeaseHeartbeatInput,
        RemoteLeaseHeartbeatOutcome, RemoteNodeHeartbeatInput, RemoteNodeHeartbeatOutcome,
        RemoteRecoverReport, RemoteStorageRootProof, RemoteWorkerDeclaration,
        RemoteWorkerReadinessInput, RemoteWorkerReadinessOutcome,
    };
    pub use crate::cases::execution::tickets::PreLeaseFailureOutcome;
    pub use crate::cases::execution::undecodable_tickets::UndecodableTicketOutcome;
}
pub mod artifact_commit {
    pub use crate::artifact::commit::intent::{
        AppliedEvidence, AuthorizeCommitOutcome, CommitOutcomeEvidence, MismatchedEvidence,
        OpenCommitIntent, OutcomeUnknownEvidence, RemoteCommitApplyingInput,
        RemoteCommitApplyingOutcome, RemoteCommitAuthorizeInput, RemoteCommitCompleteInput,
        RemoteCommitCompleteOutcome, RemoteCommitGroupCompleteInput, RemoteCommitIntentsOpenInput,
        RemoteCommitIntentsOpenOutcome, RemoteCommitOutcomeInput, RemoteCommitReceiptOutcome,
    };
    pub use crate::artifact::commit::{
        COMMIT_CONVERGENCE_TIMEOUT, CommitArtifactCommandError, CommitArtifactInput,
        CommitArtifactPreMutationReport, CommitArtifactReport, CommitGroupCompleteOutcome,
        CommitGroupProof, OpenCommitGroupMember,
    };
}

pub mod policy {
    pub use crate::cases::policy::compliance::{
        ArtifactVerificationView, BackupEvidence, ComplianceApplyData,
        ComplianceAudioExtractOutput, ComplianceAudioSynthesisCompanion, ComplianceExecuteData,
        ComplianceExecuteError, ComplianceExecutionOptions, ComplianceLegacyAudioExtractOutput,
        ComplianceReportData, ComplianceRunReportData,
        DEFAULT_ACCELERATOR_UNAVAILABLE_TIMEOUT_SECONDS, DEFAULT_MAX_IN_FLIGHT_FILES,
        FilePhaseSummaryView, IssueApplicationSummary, PhaseSummaryView, ProgressCountsView,
        WorkflowSummaryView,
    };
    pub use crate::cases::policy::plans::{
        plan_compiled_policy_with_input, plan_policy_source_with_input,
    };
    pub use crate::cases::policy::policies::PolicyMutationError;
    pub use crate::cases::policy::policy_inputs::{
        PolicyInputFromScanInput, PolicyInputFromScanResult, RootScopedScanInput,
        RootScopedScanInputResult, WholeScanInput, WholeScanInputResult,
    };
}

pub mod workers {
    pub use crate::cases::workers::nodes::{RegisterNodeInput, RegisteredNode};
    pub use crate::cases::workers::{
        NewWorkerCapabilityDraft, NewWorkerGrantDraft, RegisterWorkerForNodeInput,
        RegisterWorkerInput,
    };
    pub use crate::local_worker::{
        LocalVideoAcceleratorConfig, LocalWorkerHandle, LocalWorkerKind, NvidiaLocalWorkerConfig,
        RunningLocalWorker, VaapiLocalWorkerConfig, VideoToolboxLocalWorkerConfig,
    };
    pub use crate::node_auth::{
        GeneratedNodeToken, hash_node_token, token_hint, verify_node_token,
    };
}

pub mod file {
    pub use crate::cases::media::check_original::{
        CheckedFile, OriginalCheckRequested, OriginalCheckState,
    };
    pub use crate::cases::media::explain::{
        ExplainSubject, ExplainedAttempt, ExplainedCheck, ExplainedCommand, ExplainedDecision,
        ExplainedFailure, ExplainedPath, ExplainedPhase, ExplainedRun, ExplainedVersion,
        ExplainedWork, FileExplanation, PlannedFile,
    };
    pub use crate::cases::media::held_files::HeldStorage;
    pub use crate::cases::media::original_moves::{MoveError, MovedOriginal, OriginalMove};
    pub use crate::cases::media::original_swaps::{
        OriginalSwapInfo, ReplacementRequested, RootedPath,
    };
    pub use crate::cases::media::quality_report::{QualityReport, ReportedFile, ReportedScene};
    pub use crate::cases::media::score_quality::{
        Decision, FileNotScored, QualityCheck, ScoredMeasure, ScoredScene, ScorerOutcome,
        ScorerState,
    };
    pub use voom_worker_protocol::{
        CheckFinishedFileResult, OriginalSwapReport, OriginalSwapsOpenRequest, ScorerDescription,
        TakePicturesResult,
    };
}

pub mod external {
    pub use crate::cases::external::sync::ExternalSyncReport;
}

/// Boxed, shared RNG used for node-token generation and lease jitter.
///
/// `RngCore` takes `&mut self`, so the `Arc` wraps a `Mutex` to keep
/// `ControlPlane` cloneable and thread-safe while allowing deterministic test injection.
pub type SharedRng = Arc<Mutex<dyn RngCore + Send>>;

#[derive(Clone)]
pub struct ControlPlane {
    pool: StorePool,
    clock: Arc<dyn Clock>,
    rng: SharedRng,
    local_node_id: Option<NodeId>,
    pub(crate) publication_wake: crate::artifact::publication::PublicationWake,
}

impl std::fmt::Debug for ControlPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn Clock` / `dyn RngCore` do not require Debug; surface a
        // sentinel rather than widening the trait bound (which would
        // force every concrete implementor — including test fakes —
        // to derive Debug).
        f.debug_struct("ControlPlane")
            .field("pool", &self.pool)
            .field("clock", &"<dyn Clock>")
            .field("rng", &"<dyn RngCore>")
            .field("local_node_id", &self.local_node_id)
            .field("publication_wake", &self.publication_wake)
            .finish()
    }
}

impl ControlPlane {
    /// Open an existing database. **Never creates files or directories** — if
    /// the DB doesn't exist, returns `DB_UNREACHABLE`. The CLI's `init` command
    /// is the only path that creates databases, and it calls
    /// `voom_store::init(url)` directly without going through `ControlPlane`.
    ///
    /// Requires the schema to be at [`SchemaState::Current`] because the
    /// returned plane exposes writable application use cases. Diagnostic flows
    /// (`/health` on a non-Current DB) must use [`HealthPlane::open`] instead.
    ///
    /// # Errors
    /// Returns `VoomError::Database` if the pool cannot be opened. If the
    /// schema probe is not `Current` it returns the variant matching the
    /// probe state: `SchemaTooNew` for `TooNew`, `DirtyMigration` for
    /// `Dirty`, otherwise `Migration` (uninitialized / partial).
    pub async fn open(database_url: &str) -> Result<Self, VoomError> {
        let pool = StorePool::connect(database_url).await?;
        Self::open_with_pool_and_rng(pool, Arc::new(SystemClock), production_rng()).await
    }

    /// Wrap an already-connected pool with the supplied clock. The DB MUST
    /// already be at the current schema (use `voom_store::init` on first boot);
    /// any other state is rejected. Use-case methods on `ControlPlane` assume
    /// the full current schema is present.
    ///
    /// # Errors
    /// If the schema probe is not `Current`, returns the variant matching the
    /// probe state (`SchemaTooNew`, `DirtyMigration`, or `Migration`), or
    /// whatever error `probe_schema` itself produces.
    pub async fn open_with_pool(pool: StorePool, clock: Arc<dyn Clock>) -> Result<Self, VoomError> {
        Self::open_with_pool_and_rng(pool, clock, production_rng()).await
    }

    /// Wrap an already-connected pool with the supplied clock AND RNG.
    /// Tests inject `FrozenRng` / `SeededRng` from
    /// `voom_core::rng_test_support`; production callers prefer
    /// `open_with_pool` which seeds a `StdRng` from OS randomness.
    ///
    /// # Errors
    /// If the schema probe is not `Current`, returns the variant matching the
    /// probe state (`SchemaTooNew`, `DirtyMigration`, or `Migration`), or
    /// whatever error `probe_schema` itself produces.
    pub async fn open_with_pool_and_rng(
        pool: StorePool,
        clock: Arc<dyn Clock>,
        rng: SharedRng,
    ) -> Result<Self, VoomError> {
        let probe = probe_schema(&pool).await?;
        match probe {
            SchemaState::Current { .. } => {}
            SchemaState::TooNew { applied, expected } => {
                return Err(VoomError::SchemaTooNew(format!(
                    "DB has {applied} migrations applied but this binary only ships \
                     {expected}; upgrade the voom binary to one that knows this schema"
                )));
            }
            SchemaState::Dirty { failed_version, .. } => {
                return Err(VoomError::DirtyMigration(format!(
                    "migration version {failed_version} is recorded with success=0; \
                     remove the failed row from _sqlx_migrations or restore from backup"
                )));
            }
            SchemaState::Uninitialized => {
                return Err(VoomError::UninitializedDatabase(
                    "ControlPlane requires a Current schema; got Uninitialized".to_owned(),
                ));
            }
            SchemaState::Partial { .. } => {
                return Err(VoomError::Migration(format!(
                    "ControlPlane requires a Current schema; got {probe:?}"
                )));
            }
        }
        #[cfg(test)]
        voom_store::test_support::seed_test_storage_root(pool.as_raw()).await?;
        let control_plane = Self::new_unchecked(pool, clock, rng);
        #[cfg(test)]
        let control_plane = control_plane.with_local_node_id(Some(NodeId(9_000_001)));
        Ok(control_plane)
    }

    fn new_unchecked(pool: StorePool, clock: Arc<dyn Clock>, rng: SharedRng) -> Self {
        Self {
            publication_wake: crate::artifact::publication::PublicationWake::new(),
            pool,
            clock,
            rng,
            local_node_id: None,
        }
    }

    /// Configure the exact logical node whose filesystem namespace this
    /// process may resolve. Absence remains fail-closed for storage access.
    #[must_use]
    pub fn with_local_node_id(mut self, local_node_id: Option<NodeId>) -> Self {
        self.local_node_id = local_node_id;
        self
    }

    #[must_use]
    pub fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    /// Pull a single `u32` from the shared RNG and wrap it in a
    /// fixed-value RNG. The case handlers use this to thread a
    /// `&mut (dyn RngCore + Send)` into repo calls without holding the
    /// std Mutex across the awaits inside the repo (the workspace lint
    /// `await_holding_lock` forbids that). Each `SqliteLeaseRepo::fail` call
    /// consumes exactly one jitter value via `default_backoff`, so a
    /// single-shot snapshot is sufficient.
    pub(crate) fn snapshot_rng(&self) -> SnapshotRng {
        let mut guard = self
            .rng
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SnapshotRng {
            value: guard.next_u32(),
        }
    }
}

/// Defines one on-demand repository view per entry: a repository is a thin
/// wrapper over a [`StorePool`] handle, so each call builds a fresh view
/// instead of `ControlPlane` storing one clone of the pool per repository.
macro_rules! repo_views {
    (crate_only { $($name:ident: $repo:ty,)* } test_visible { $($tname:ident: $trepo:ty,)* }) => {
        impl ControlPlane {
            $(
                #[must_use]
                pub(crate) fn $name(&self) -> $repo {
                    <$repo>::new(self.pool.clone())
                }
            )*

            // Integration tests seed and inspect durable state directly;
            // production code reaches the same views crate-privately.
            $(
                #[must_use]
                #[cfg(any(test, feature = "test"))]
                pub fn $tname(&self) -> $trepo {
                    <$trepo>::new(self.pool.clone())
                }

                #[must_use]
                #[cfg(not(any(test, feature = "test")))]
                pub(crate) fn $tname(&self) -> $trepo {
                    <$trepo>::new(self.pool.clone())
                }
            )*
        }
    };
}

repo_views! {
    crate_only {
        jobs: SqliteJobRepo,
        nodes: SqliteNodeRepo,
        node_incarnations: SqliteNodeIncarnationRepo,
        remote_idempotency: SqliteRemoteIdempotencyRepo,
        scan_session_repo: SqliteScanSessionRepo,
        artifact_commit_intents: SqliteArtifactCommitIntentRepo,
        issues: SqliteIssueRepo,
        bundles: SqliteBundleRepo,
        policies: SqlitePolicyRepo,
        video_profiles: SqliteVideoProfileRepo,
        scheduler_decision_repo: SqliteSchedulerDecisionRepo,
        scheduler_node_limits: SqliteSchedulerNodeLimitRepo,
        backups: SqliteBackupRepo,
        libraries: SqliteLibraryRepo,
        scheduling_policies: SqliteSchedulingPolicyRepo,
        safety_policies: SqliteSafetyPolicyRepo,
        quality_scoring_profiles: SqliteQualityScoringProfileRepo,
        external_systems: SqliteExternalSystemRepo,
    }
    test_visible {
        events: SqliteEventRepo,
        tickets: SqliteTicketRepo,
        workers: SqliteWorkerRepo,
        leases: SqliteLeaseRepo,
        artifact_access_plans: SqliteArtifactAccessPlanRepo,
        artifacts: SqliteArtifactRepo,
        identity: SqliteIdentityRepo,
        workflow_summaries: SqliteWorkflowSummaryRepo,
        workflow_progress: SqliteWorkflowProgressRepo,
        use_leases: SqliteUseLeaseRepo,
        policy_inputs: SqlitePolicyInputRepo,
        tool_runs: SqliteToolRunRepo,
        kept_originals: SqliteKeptOriginalRepo,
        policy_decisions: SqlitePolicyDecisionRepo,
        file_history: SqliteFileHistoryRepo,
        original_swaps: SqliteOriginalSwapRepo,
        quality_checks: SqliteQualityCheckRepo,
    }
}

/// Seed a `SharedRng` from OS randomness. Used by `ControlPlane::open`
/// and `ControlPlane::open_with_pool`; tests inject `FrozenRng` /
/// `SeededRng` via `open_with_pool_and_rng`.
fn production_rng() -> SharedRng {
    Arc::new(Mutex::new(StdRng::from_os_rng()))
}

/// Single-shot RNG that returns one fixed `u32` from every call. The
/// shape lets `ControlPlane::snapshot_rng` lift one jitter value out
/// of the shared RNG while keeping the std Mutex off the await
/// boundary — the consumer (`SqliteLeaseRepo::fail` → `default_backoff`)
/// only needs one value per call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SnapshotRng {
    value: u32,
}

impl RngCore for SnapshotRng {
    fn next_u32(&mut self) -> u32 {
        self.value
    }

    fn next_u64(&mut self) -> u64 {
        u64::from(self.value) << 32 | u64::from(self.value)
    }

    fn fill_bytes(&mut self, dst: &mut [u8]) {
        for chunk in dst.chunks_mut(4) {
            let bytes = self.value.to_le_bytes();
            for (slot, byte) in chunk.iter_mut().zip(bytes.iter()) {
                *slot = *byte;
            }
        }
    }
}

#[cfg(test)]
#[path = "log_capture_test_support.rs"]
mod log_capture;

#[cfg(test)]
#[path = "query_counter_test_support.rs"]
mod query_counter;

#[cfg(test)]
#[path = "lib_test.rs"]
mod tests;
