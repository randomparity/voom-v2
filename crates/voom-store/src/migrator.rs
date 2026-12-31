use std::borrow::Cow;
use std::sync::LazyLock;

use sqlx::migrate::{Migration, MigrationType, Migrator};

/// SQL for migration 0001, embedded at compile time. The complete schema:
/// see `migrations/0001_schema.sql` for why this is a single migration
/// rather than the sequential chain it replaced.
const MIGRATION_0001_SQL: &str = include_str!("../../../migrations/0001_schema.sql");

/// Migration 0037 (physical version 2): owner-local scheduling evidence
/// (issue #477, ADR 0071). Logical numbering continues the pre-squash
/// history; see the file header for its guarded rebuild of
/// `artifact_access_plans` and the additive `scheduler_decisions` column.
const MIGRATION_0037_SQL: &str =
    include_str!("../../../migrations/0037_owner_local_scheduling_evidence.sql");

/// Migration 0038 (physical version 3): fenced artifact commit intents
/// (issue #422, ADR 0074). Adds `artifact_commit_intents` behind a
/// preflight guard on non-terminal legacy commit records; see the file
/// header.
const MIGRATION_0038_SQL: &str =
    include_str!("../../../migrations/0038_artifact_commit_intents.sql");

/// Migration 0041 (physical version 4): scan observation evidence
/// (issue #421, ADR 0077). Adds the nullable strict-JSON evidence payload to
/// `scan_observations`; see the file header and
/// `voom_core::ScanObservationEvidence`.
const MIGRATION_0041_SQL: &str =
    include_str!("../../../migrations/0041_scan_observation_evidence.sql");

/// Migration 0042 (physical version 5): node-local location-handle media
/// dispatch preflight (issue #423, ADR 0075). Pure preflight guard aborting
/// the migration when non-terminal byte-touching media workflow tickets
/// carry payloads without the nested `media_dispatch` envelope; see the
/// file header.
const MIGRATION_0042_SQL: &str =
    include_str!("../../../migrations/0042_node_local_media_dispatch_preflight.sql");

/// Migration 0043 (physical version 6): fenced commit-intent source handle
/// (issue #423 T7, ADR 0075). Recreates `artifact_commit_intents` behind a
/// preflight guard on any existing rows, pinning the staged bytes' source
/// rooted address so the node can materialize staging itself; see the file
/// header.
const MIGRATION_0043_SQL: &str =
    include_str!("../../../migrations/0043_commit_intent_source_handle.sql");

/// Migration 0044 (physical version 7): durable placement state for committed
/// results (issue #677, ADR 0103). Adds `placement_intent`/`placement_state`
/// to `artifact_commit_records`, backfills existing rows, and enforces the
/// per-row rule with triggers; see the file header.
const MIGRATION_0044_SQL: &str =
    include_str!("../../../migrations/0044_commit_result_placement.sql");

/// Migration 0045 (physical version 8): immutable batch publication mark (ADR 0144).
const MIGRATION_0045_SQL: &str =
    include_str!("../../../migrations/0045_scan_batch_publication.sql");

/// Migration 0046 (physical version 9): terminal abandoned extraction
/// operations (issue #958, ADR 0148). Rebuilds `audio_extract_operations` to
/// admit `abandoned`, preserving every child row; see the file header.
const MIGRATION_0046_SQL: &str =
    include_str!("../../../migrations/0046_extraction_operation_abandonment.sql");

/// Migration 0047 (physical version 10): abandoned extraction operations
/// release their output target paths (issue #973, ADR 0150). Rebuilds
/// `audio_extract_operation_outputs` with a partial unique target index;
/// see the file header.
const MIGRATION_0047_SQL: &str =
    include_str!("../../../migrations/0047_abandoned_extraction_target_release.sql");

/// Migration 0048 (physical version 11): drop the destructive commit gate's
/// `commit_intents` and `commit_intent_scope_members` tables behind an
/// empty-table guard (issue #996, ADR 0152); see the file header.
const MIGRATION_0048_SQL: &str = include_str!("../../../migrations/0048_drop_commit_intents.sql");

/// Migration 0050 (physical version 12): index foreign-key columns that
/// `workers` and `node_incarnations` deletes probe, plus commit-intent
/// lookups (issue #1035). Additive; see the file header.
const MIGRATION_0050_SQL: &str =
    include_str!("../../../migrations/0050_fk_delete_target_indexes.sql");

/// Migration 0051 (physical version 13): records of the media tools workers
/// ran (issue #1246, ADR 0167). Additive; see the file header.
const MIGRATION_0051_SQL: &str = include_str!("../../../migrations/0051_tool_runs.sql");

/// Migration 0052 (physical version 14): what each run decided for each policy
/// statement, and each job's policy version (issue #1247, ADR 0168). Additive;
/// see the file header.
const MIGRATION_0052_SQL: &str = include_str!("../../../migrations/0052_policy_decisions.sql");

/// Migration 0053 (physical version 15): the deinterlacing setting of stored
/// video profiles (issue #1248, ADR 0169). Additive; see the file header.
const MIGRATION_0053_SQL: &str =
    include_str!("../../../migrations/0053_video_profile_deinterlace.sql");

/// Migration 0054 (physical version 16): the encoder tuning of stored video
/// profiles (issue #1249, ADR 0170). Additive; see the file header.
const MIGRATION_0054_SQL: &str = include_str!("../../../migrations/0054_video_profile_tuning.sql");

/// Migration 0055 (physical version 17): the encoder options of stored video
/// profiles (issue #1250, ADR 0171). Additive; see the file header.
const MIGRATION_0055_SQL: &str =
    include_str!("../../../migrations/0055_video_profile_encoder_options.sql");

/// Migration 0056 (physical version 18): video steps that kept the original
/// (issue #1270, ADR 0174). Additive; see the file header.
const MIGRATION_0056_SQL: &str = include_str!("../../../migrations/0056_kept_originals.sql");

/// Migration 0057 (physical version 19): replaced originals and how long they are held
/// (issue #1290, ADR 0184). Additive; see the file header.
const MIGRATION_0057_SQL: &str = include_str!("../../../migrations/0057_original_swaps.sql");

/// Migration 0058 (physical version 20): deleting held files, and the free space of storage roots
/// (issue #1291, ADR 0185). Rebuilds `original_swaps`; see the file header.
const MIGRATION_0058_SQL: &str = include_str!("../../../migrations/0058_purge_held_originals.sql");
const MIGRATION_0059_SQL: &str = include_str!("../../../migrations/0059_inventory.sql");
const MIGRATION_0060_SQL: &str = include_str!("../../../migrations/0060_inventory_membership.sql");

/// Migration 0061 (physical version 23): the scores of converted files
/// (issue #1397, ADR 0189). Additive; see the file header.
const MIGRATION_0061_SQL: &str = include_str!("../../../migrations/0061_quality_checks.sql");

/// Migration 0062 (physical version 24): limits, verdicts and decisions for these scores
/// (issue #1399, ADR 0189). Rebuilds `issues`; see the file header.
const MIGRATION_0062_SQL: &str = include_str!("../../../migrations/0062_quality_verdicts.sql");

/// Migration 0063 (physical version 25): stored video profiles can ask for the pictures of a film
/// (issue #1446, ADR 0191). See the file header.
const MIGRATION_0063_SQL: &str =
    include_str!("../../../migrations/0063_video_profile_deinterlace_film.sql");

/// Migration 0068 (physical version 28) stores opt-in root limits and inventory progress.
const MIGRATION_0068_SQL: &str = include_str!("../../../migrations/0068_inventory_drains.sql");

/// Migration 0067 (physical version 27) records scan requests and their attempts.
const MIGRATION_0067_SQL: &str = include_str!("../../../migrations/0067_verification_requests.sql");

/// Migration 0066 (physical version 26) pins direct verification to a completed group.
const MIGRATION_0066_SQL: &str =
    include_str!("../../../migrations/0066_verification_membership.sql");

/// Embedded migration set, constructed without the `sqlx::migrate!` macro.
///
/// We don't use sqlx's `macros` feature: it pulls `sqlx-macros-core`, which
/// hard-depends on `sqlx-mysql` → `rsa` (RUSTSEC-2023-0071, no upstream fix).
/// Avoiding `macros` keeps the dependency graph minimal and lets us drop the
/// advisory ignore. The runtime types (`Migration`, `MigrationType`,
/// `Migrator`) live behind the `migrate` feature, which we still enable.
///
/// `Migration::new` computes the same SHA-384 checksum the macro would,
/// keeping checksum semantics identical for `probe_schema`'s drift detection.
///
/// Single source of truth for "what schema does this binary expect" — both
/// `init()` and `probe_schema()` read from here.
pub(crate) static MIGRATOR: LazyLock<Migrator> = LazyLock::new(|| Migrator {
    migrations: Cow::Owned(vec![
        Migration::new(
            1,
            Cow::Borrowed("schema"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0001_SQL),
            false,
        ),
        Migration::new(
            2,
            Cow::Borrowed("owner_local_scheduling_evidence"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0037_SQL),
            false,
        ),
        Migration::new(
            3,
            Cow::Borrowed("artifact_commit_intents"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0038_SQL),
            false,
        ),
        Migration::new(
            4,
            Cow::Borrowed("scan_observation_evidence"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0041_SQL),
            false,
        ),
        Migration::new(
            5,
            Cow::Borrowed("node_local_media_dispatch_preflight"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0042_SQL),
            false,
        ),
        Migration::new(
            6,
            Cow::Borrowed("commit_intent_source_handle"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0043_SQL),
            false,
        ),
        Migration::new(
            7,
            Cow::Borrowed("commit_result_placement"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0044_SQL),
            false,
        ),
        Migration::new(
            8,
            Cow::Borrowed("scan_batch_publication"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0045_SQL),
            false,
        ),
        Migration::new(
            9,
            Cow::Borrowed("extraction_operation_abandonment"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0046_SQL),
            false,
        ),
        Migration::new(
            10,
            Cow::Borrowed("abandoned_extraction_target_release"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0047_SQL),
            false,
        ),
        Migration::new(
            11,
            Cow::Borrowed("drop_commit_intents"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0048_SQL),
            false,
        ),
        Migration::new(
            12,
            Cow::Borrowed("fk_delete_target_indexes"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0050_SQL),
            false,
        ),
        Migration::new(
            13,
            Cow::Borrowed("tool_runs"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0051_SQL),
            false,
        ),
        Migration::new(
            14,
            Cow::Borrowed("policy_decisions"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0052_SQL),
            false,
        ),
        Migration::new(
            15,
            Cow::Borrowed("video_profile_deinterlace"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0053_SQL),
            false,
        ),
        Migration::new(
            16,
            Cow::Borrowed("video_profile_tuning"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0054_SQL),
            false,
        ),
        Migration::new(
            17,
            Cow::Borrowed("video_profile_encoder_options"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0055_SQL),
            false,
        ),
        Migration::new(
            18,
            Cow::Borrowed("kept_originals"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0056_SQL),
            false,
        ),
        Migration::new(
            19,
            Cow::Borrowed("original_swaps"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0057_SQL),
            false,
        ),
        Migration::new(
            20,
            Cow::Borrowed("purge_held_originals"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0058_SQL),
            false,
        ),
        Migration::new(
            21,
            Cow::Borrowed("inventory"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0059_SQL),
            false,
        ),
        Migration::new(
            22,
            Cow::Borrowed("inventory_membership"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0060_SQL),
            false,
        ),
        Migration::new(
            23,
            Cow::Borrowed("quality_checks"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0061_SQL),
            false,
        ),
        Migration::new(
            24,
            Cow::Borrowed("quality_verdicts"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0062_SQL),
            false,
        ),
        Migration::new(
            25,
            Cow::Borrowed("video_profile_deinterlace_film"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0063_SQL),
            false,
        ),
        Migration::new(
            26,
            Cow::Borrowed("verification_membership"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0066_SQL),
            false,
        ),
        Migration::new(
            27,
            Cow::Borrowed("verification_requests"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0067_SQL),
            false,
        ),
        Migration::new(
            28,
            Cow::Borrowed("inventory_drains"),
            MigrationType::Simple,
            Cow::Borrowed(MIGRATION_0068_SQL),
            false,
        ),
    ]),
    ignore_missing: false,
    locking: true,
    no_tx: false,
});

#[cfg(test)]
#[path = "migrator_test.rs"]
mod tests;
