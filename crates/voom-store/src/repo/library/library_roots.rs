//! Durable node-owned storage roots and their library scan configuration.

use crate::StorePool;
use crate::StoreTx;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use time::OffsetDateTime;
use voom_core::{
    LibraryId, NodeId, NodeStatus, ProviderLocator, ScanSessionId, StorageProviderKind,
    StorageRootId, StorageRootState, VoomError, validate_scan_pattern,
};

use super::super::common::{
    i64_from_u64, iso8601, map_row_err, parse_iso8601, serialize_json, u32_from_i64, u64_from_i64,
};
use super::libraries::is_unique_violation;
use super::{SqliteLibraryRepo, commit, rollback};
use crate::tx::begin_read_then_write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryScanMode {
    ExplicitOnly,
    ManualRecursive,
    WatchEnabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymlinkPolicy {
    Reject,
    Follow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiddenFilePolicy {
    Ignore,
    Include,
}

str_enum!(LibraryScanMode, "library_roots.scan_mode", {
    ExplicitOnly => "explicit_only",
    ManualRecursive => "manual_recursive",
    WatchEnabled => "watch_enabled",
});
str_enum!(SymlinkPolicy, "library_roots.symlink_policy", {
    Reject => "reject",
    Follow => "follow",
});
str_enum!(HiddenFilePolicy, "library_roots.hidden_file_policy", {
    Ignore => "ignore",
    Include => "include",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLibraryRoot {
    pub library_id: LibraryId,
    pub owner_node_id: NodeId,
    pub provider_kind: StorageProviderKind,
    pub provider_locator: ProviderLocator,
    pub display_locator: String,
    pub include_globs: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub extension_allowlist: Vec<String>,
    pub scan_mode: LibraryScanMode,
    pub symlink_policy: SymlinkPolicy,
    pub hidden_file_policy: HiddenFilePolicy,
    pub max_depth: Option<u32>,
    pub stability_seconds: u32,
    pub debounce_seconds: u32,
    pub default_output_root_id: Option<StorageRootId>,
    pub default_staging_root_id: Option<StorageRootId>,
    pub default_backup_root_id: Option<StorageRootId>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryRootUpdate {
    pub include_globs: Option<Vec<String>>,
    pub exclude_globs: Option<Vec<String>>,
    pub extension_allowlist: Option<Vec<String>>,
    pub scan_mode: Option<LibraryScanMode>,
    pub symlink_policy: Option<SymlinkPolicy>,
    pub hidden_file_policy: Option<HiddenFilePolicy>,
    pub max_depth: Option<u32>,
    pub stability_seconds: Option<u32>,
    pub debounce_seconds: Option<u32>,
    pub default_output_root_id: Option<Option<StorageRootId>>,
    pub default_staging_root_id: Option<Option<StorageRootId>>,
    pub default_backup_root_id: Option<Option<StorageRootId>>,
    pub hold_originals_days: Option<Option<u32>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryRoot {
    pub id: StorageRootId,
    pub library_id: LibraryId,
    pub owner_node_id: Option<NodeId>,
    pub provider_kind: StorageProviderKind,
    pub provider_locator: ProviderLocator,
    pub display_locator: String,
    pub state: StorageRootState,
    pub root_epoch: u64,
    pub activation_identity: Option<String>,
    pub include_globs: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub extension_allowlist: Vec<String>,
    pub scan_mode: LibraryScanMode,
    pub symlink_policy: SymlinkPolicy,
    pub hidden_file_policy: HiddenFilePolicy,
    pub max_depth: Option<u32>,
    pub stability_seconds: u32,
    pub debounce_seconds: u32,
    pub default_output_root_id: Option<StorageRootId>,
    pub default_staging_root_id: Option<StorageRootId>,
    pub default_backup_root_id: Option<StorageRootId>,
    /// How long a replaced original is held; `None`: originals of this root are not replaced.
    pub hold_originals_days: Option<u32>,
    pub last_scan_session_id: Option<ScanSessionId>,
    pub enabled: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootAvailabilityReason {
    Available,
    LibraryDisabled,
    RootDisabled,
    RootUnassigned,
    RootNotActive,
    OwnerRegistered,
    OwnerStale,
    OwnerRetired,
}

impl RootAvailabilityReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::LibraryDisabled => "library_disabled",
            Self::RootDisabled => "root_disabled",
            Self::RootUnassigned => "root_unassigned",
            Self::RootNotActive => "root_not_active",
            Self::OwnerRegistered => "owner_registered",
            Self::OwnerStale => "owner_stale",
            Self::OwnerRetired => "owner_retired",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveLibraryRoot {
    pub root: LibraryRoot,
    pub available: bool,
    pub reason: RootAvailabilityReason,
}

const ROOT_COLS: &str = "r.id, r.library_id, r.owner_node_id, r.provider_kind, \
    r.provider_locator, r.display_locator, r.state, r.root_epoch, r.activation_identity, \
    r.include_globs, r.exclude_globs, r.extension_allowlist, r.scan_mode, r.symlink_policy, \
    r.hidden_file_policy, r.max_depth, r.stability_seconds, r.debounce_seconds, \
    r.default_output_root_id, r.default_staging_root_id, r.default_backup_root_id, r.enabled, \
    r.created_at, r.updated_at, r.last_scan_session_id, r.hold_originals_days";

impl SqliteLibraryRepo {
    pub async fn create_library_root(
        &self,
        input: NewLibraryRoot,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "library_roots: create_library_root",
        )
        .await?;
        let root = match self.create_library_root_in_tx(&mut tx, input, now).await {
            Ok(root) => root,
            Err(error) => {
                rollback(tx).await.map_err(|rollback_error| {
                    VoomError::database(format!(
                        "library root create failed: {error}; rollback also failed: \
                         {rollback_error}"
                    ))
                })?;
                return Err(error);
            }
        };
        commit(tx).await?;
        Ok(root)
    }

    pub async fn create_library_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        input: NewLibraryRoot,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        require_owner_not_retired(tx, input.owner_node_id).await?;
        require_defaults_in_library(tx, input.library_id, &input).await?;
        for pattern in input.include_globs.iter().chain(&input.exclude_globs) {
            validate_scan_pattern(pattern)?;
        }
        let timestamp = iso8601(now)?;
        let include = serialize_json(&input.include_globs, "include_globs")?;
        let exclude = serialize_json(&input.exclude_globs, "exclude_globs")?;
        let allowlist = serialize_json(&input.extension_allowlist, "extension_allowlist")?;
        let res = insert_root(tx, &input, &timestamp, &include, &exclude, &allowlist).await?;
        let id = StorageRootId(u64_from_i64(res, "library_roots.id")?);
        let root = get_root_in_tx(tx, id).await?.ok_or_else(|| {
            VoomError::Internal(format!("library_roots post-insert row vanished: {id}"))
        })?;
        // A refusal rolls the insert back, so its message must not show this id.
        require_usable_defaults(tx, "the new storage root", &root).await?;
        Ok(root)
    }

    pub async fn get_library_root(
        &self,
        id: StorageRootId,
    ) -> Result<Option<LibraryRoot>, VoomError> {
        let row = sqlx::query(&format!(
            "SELECT {ROOT_COLS} FROM library_roots r WHERE r.id = ?"
        ))
        .bind(root_i64(id)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("library_roots get", error))?;
        row.as_ref().map(row_to_root).transpose()
    }

    pub async fn get_library_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
    ) -> Result<Option<LibraryRoot>, VoomError> {
        get_root_in_tx(tx, id).await
    }

    /// Decode this owner's complete root set before lifecycle classification.
    pub async fn list_owned_library_roots_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        owner_node_id: NodeId,
    ) -> Result<Vec<LibraryRoot>, VoomError> {
        let rows = sqlx::query(&format!(
            "SELECT {ROOT_COLS} FROM library_roots r WHERE r.owner_node_id = ? ORDER BY r.id"
        ))
        .bind(node_i64(owner_node_id)?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("library_roots list owned", error))?;
        rows.iter().map(row_to_root).collect()
    }

    /// Every library root, in the order of [`Self::list_library_roots`].
    pub async fn list_library_roots_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
    ) -> Result<Vec<LibraryRoot>, VoomError> {
        let rows = sqlx::query(&format!(
            "SELECT {ROOT_COLS} FROM library_roots r ORDER BY r.created_at, r.id"
        ))
        .fetch_all(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("library_roots list in transaction", error))?;
        rows.iter().map(row_to_root).collect()
    }

    pub async fn list_library_roots(
        &self,
        library_id: Option<LibraryId>,
    ) -> Result<Vec<LibraryRoot>, VoomError> {
        let rows = if let Some(library_id) = library_id {
            sqlx::query(&format!(
                "SELECT {ROOT_COLS} FROM library_roots r WHERE r.library_id = ? \
                 ORDER BY r.created_at, r.id"
            ))
            .bind(i64_from_u64(library_id.0, "libraries.id")?)
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(&format!(
                "SELECT {ROOT_COLS} FROM library_roots r ORDER BY r.created_at, r.id"
            ))
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|error| VoomError::database_context("library_roots list", error))?;
        rows.iter().map(row_to_root).collect()
    }

    pub async fn effective_library_root(
        &self,
        id: StorageRootId,
    ) -> Result<Option<EffectiveLibraryRoot>, VoomError> {
        let row = sqlx::query(&format!(
            "SELECT {ROOT_COLS}, l.enabled AS library_enabled, n.status AS owner_status, \
                    CASE WHEN l.id IS NULL THEN 0 ELSE 1 END AS library_present, \
                    CASE WHEN r.owner_node_id IS NULL THEN 0 ELSE 1 END AS owner_expected \
             FROM library_roots r \
             LEFT JOIN libraries l ON l.id = r.library_id \
             LEFT JOIN nodes n ON n.id = r.owner_node_id \
             WHERE r.id = ?"
        ))
        .bind(root_i64(id)?)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("library_roots availability", error))?;
        row.as_ref().map(row_to_effective).transpose()
    }

    pub async fn effective_library_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
    ) -> Result<Option<EffectiveLibraryRoot>, VoomError> {
        let row = sqlx::query(&format!(
            "SELECT {ROOT_COLS}, l.enabled AS library_enabled, n.status AS owner_status, \
                    CASE WHEN l.id IS NULL THEN 0 ELSE 1 END AS library_present, \
                    CASE WHEN r.owner_node_id IS NULL THEN 0 ELSE 1 END AS owner_expected \
             FROM library_roots r \
             LEFT JOIN libraries l ON l.id = r.library_id \
             LEFT JOIN nodes n ON n.id = r.owner_node_id \
             WHERE r.id = ?"
        ))
        .bind(root_i64(id)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| {
            VoomError::database_context("library_roots availability in transaction", error)
        })?;
        row.as_ref().map(row_to_effective).transpose()
    }

    pub async fn update_library_root(
        &self,
        id: StorageRootId,
        update: LibraryRootUpdate,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        let timestamp = iso8601(now)?;
        let mut tx = begin_read_then_write(
            &StorePool::wrap(&self.pool),
            "library_roots: update_library_root",
        )
        .await?;
        let update_result = async {
            let previous = required_root_in_tx(&mut tx, id).await?;
            let defaults = [
                (update.default_output_root_id).unwrap_or(previous.default_output_root_id),
                (update.default_staging_root_id).unwrap_or(previous.default_staging_root_id),
                (update.default_backup_root_id).unwrap_or(previous.default_backup_root_id),
            ];
            require_default_ids_in_library(&mut tx, previous.library_id, &defaults).await?;
            update_root_settings(&mut tx, id, &update, &timestamp).await?;
            let updated = required_root_in_tx(&mut tx, id).await?;
            require_usable_defaults(&mut tx, &root_name(id), &updated).await?;
            if previous.default_output_root_id.is_some() && updated.default_output_root_id.is_none()
            {
                require_no_staging_users(&mut tx, id).await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = update_result {
            rollback(tx).await.map_err(|rollback_error| {
                VoomError::database(format!(
                    "library root update failed: {error}; rollback also failed: {rollback_error}"
                ))
            })?;
            return Err(error);
        }
        commit(tx).await?;
        self.get_library_root(id).await?.ok_or_else(|| {
            VoomError::Internal(format!("library_roots post-update row vanished: {id}"))
        })
    }

    pub async fn set_library_root_enabled(
        &self,
        id: StorageRootId,
        enabled: bool,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        let current = self
            .get_library_root(id)
            .await?
            .ok_or_else(|| VoomError::NotFound(format!("library root {id} not found")))?;
        if current.state == StorageRootState::Retired {
            return Err(root_state_conflict(id, current.state, "set enabled"));
        }
        let timestamp = iso8601(now)?;
        let result = sqlx::query(
            "UPDATE library_roots SET enabled = ?, updated_at = ? \
             WHERE id = ? AND state != 'retired'",
        )
        .bind(i64::from(enabled))
        .bind(timestamp)
        .bind(root_i64(id)?)
        .execute(&self.pool)
        .await
        .map_err(|error| VoomError::database_context("library_roots set enabled", error))?;
        if result.rows_affected() != 1 {
            return Err(VoomError::Conflict(format!(
                "library root {id} changed concurrently during set enabled"
            )));
        }
        self.get_library_root(id).await?.ok_or_else(|| {
            VoomError::Internal(format!("library_roots post-enable row vanished: {id}"))
        })
    }

    pub async fn assign_library_root_owner_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
        owner_node_id: NodeId,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        let current = required_root_in_tx(tx, id).await?;
        if current.activation_identity.is_some()
            || !matches!(
                current.state,
                StorageRootState::Unassigned | StorageRootState::Configured
            )
        {
            return Err(root_state_conflict(id, current.state, "assign owner"));
        }
        require_owner_not_retired(tx, owner_node_id).await?;
        let result = sqlx::query(
            "UPDATE library_roots SET owner_node_id = ?, state = 'configured', updated_at = ? \
             WHERE id = ? AND state IN ('unassigned', 'configured') \
               AND activation_identity IS NULL",
        )
        .bind(node_i64(owner_node_id)?)
        .bind(iso8601(now)?)
        .bind(root_i64(id)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| map_root_write_error(id, "assign owner", error))?;
        require_one_row(result.rows_affected(), id, "assign owner")?;
        let assigned = required_root_in_tx(tx, id).await?;
        require_default_owners_agree(tx, &root_name(id), &assigned).await?;
        for user in live_roots_naming(tx, id).await? {
            require_same_owner(&root_name(user.id), &user, &assigned)?;
        }
        Ok(assigned)
    }

    pub async fn activate_library_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
        activation_identity: String,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        validate_activation_identity(&activation_identity)?;
        let current = required_root_in_tx(tx, id).await?;
        if !matches!(
            current.state,
            StorageRootState::Configured | StorageRootState::Unavailable | StorageRootState::Active
        ) {
            return Err(root_state_conflict(id, current.state, "activate"));
        }
        let owner = current.owner_node_id.ok_or_else(|| {
            VoomError::database(format!("library_roots.owner_node_id missing for root {id}"))
        })?;
        require_owner_active(tx, owner).await?;
        let advance_epoch = current.activation_identity.as_deref() != Some(&activation_identity);
        let result = sqlx::query(
            "UPDATE library_roots SET state = 'active', activation_identity = ?, \
                 root_epoch = root_epoch + ?, updated_at = ? WHERE id = ? AND state = ?",
        )
        .bind(&activation_identity)
        .bind(i64::from(advance_epoch))
        .bind(iso8601(now)?)
        .bind(root_i64(id)?)
        .bind(current.state.as_str())
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("library_roots activate", error))?;
        require_one_row(result.rows_affected(), id, "activate")?;
        required_root_in_tx(tx, id).await
    }

    pub async fn mark_library_root_unavailable_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        transition_state(tx, id, "active", "unavailable", now, "mark unavailable").await
    }

    pub async fn retire_library_root_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: StorageRootId,
        now: OffsetDateTime,
    ) -> Result<LibraryRoot, VoomError> {
        let current = required_root_in_tx(tx, id).await?;
        if current.state == StorageRootState::Retired {
            return Err(root_state_conflict(id, current.state, "retire"));
        }
        require_no_live_default_references(tx, id).await?;
        require_no_unplaced_committed_results(tx, id).await?;
        let result = sqlx::query(
            "UPDATE library_roots SET state = 'retired', enabled = 0, updated_at = ? \
             WHERE id = ? AND state != 'retired'",
        )
        .bind(iso8601(now)?)
        .bind(root_i64(id)?)
        .execute(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("library_roots retire", error))?;
        require_one_row(result.rows_affected(), id, "retire")?;
        required_root_in_tx(tx, id).await
    }
}

fn validate_activation_identity(value: &str) -> Result<(), VoomError> {
    if value.is_empty() || value.len() > 4096 || value.contains('\0') {
        return Err(VoomError::Config(
            "storage root activation identity must contain 1..=4096 bytes without NUL".to_owned(),
        ));
    }
    Ok(())
}

async fn insert_root(
    tx: &mut StoreTx<'_>,
    input: &NewLibraryRoot,
    timestamp: &str,
    include: &str,
    exclude: &str,
    allowlist: &str,
) -> Result<i64, VoomError> {
    let result = sqlx::query(
        "INSERT INTO library_roots \
         (library_id, owner_node_id, provider_kind, provider_locator, display_locator, state, \
          include_globs, exclude_globs, extension_allowlist, scan_mode, symlink_policy, \
          hidden_file_policy, max_depth, stability_seconds, debounce_seconds, \
          default_output_root_id, default_staging_root_id, default_backup_root_id, enabled, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'configured', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(i64_from_u64(input.library_id.0, "libraries.id")?)
    .bind(node_i64(input.owner_node_id)?)
    .bind(input.provider_kind.as_str())
    .bind(input.provider_locator.as_str())
    .bind(&input.display_locator)
    .bind(include)
    .bind(exclude)
    .bind(allowlist)
    .bind(input.scan_mode.as_str())
    .bind(input.symlink_policy.as_str())
    .bind(input.hidden_file_policy.as_str())
    .bind(input.max_depth.map(i64::from))
    .bind(i64::from(input.stability_seconds))
    .bind(i64::from(input.debounce_seconds))
    .bind(optional_root_i64(input.default_output_root_id)?)
    .bind(optional_root_i64(input.default_staging_root_id)?)
    .bind(optional_root_i64(input.default_backup_root_id)?)
    .bind(i64::from(input.enabled))
    .bind(timestamp)
    .bind(timestamp)
    .execute(tx.raw_conn())
    .await
    .map_err(|error| map_root_insert_error(input, error))?;
    Ok(result.last_insert_rowid())
}

async fn transition_state(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
    from: &str,
    to: &str,
    now: OffsetDateTime,
    operation: &str,
) -> Result<LibraryRoot, VoomError> {
    let current = required_root_in_tx(tx, id).await?;
    if current.state.as_str() != from {
        return Err(root_state_conflict(id, current.state, operation));
    }
    let result = sqlx::query(
        "UPDATE library_roots SET state = ?, updated_at = ? WHERE id = ? AND state = ?",
    )
    .bind(to)
    .bind(iso8601(now)?)
    .bind(root_i64(id)?)
    .bind(from)
    .execute(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context(format!("library_roots {operation}"), error))?;
    require_one_row(result.rows_affected(), id, operation)?;
    required_root_in_tx(tx, id).await
}

/// Refuse retiring a root that another non-retired root still names as a default (#626).
/// Self-references retire with the root; retired referencers can no longer be updated.
async fn require_no_live_default_references(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<(), VoomError> {
    let rows = sqlx::query(
        "SELECT id, default_output_root_id IS ?1 AS output_ref, \
                default_staging_root_id IS ?1 AS staging_ref, \
                default_backup_root_id IS ?1 AS backup_ref \
         FROM library_roots WHERE id != ?1 AND state != 'retired' \
           AND ?1 IN (default_output_root_id, default_staging_root_id, default_backup_root_id) \
         ORDER BY id",
    )
    .bind(root_i64(id)?)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("library_roots default references", error))?;
    if rows.is_empty() {
        return Ok(());
    }
    let mut referencing = Vec::with_capacity(rows.len());
    for row in &rows {
        let raw: i64 = row
            .try_get("id")
            .map_err(|error| map_row_err("library_roots", error))?;
        let mut columns = Vec::new();
        for (alias, column) in [
            ("output_ref", "default_output_root_id"),
            ("staging_ref", "default_staging_root_id"),
            ("backup_ref", "default_backup_root_id"),
        ] {
            let hit: bool = row
                .try_get(alias)
                .map_err(|error| map_row_err("library_roots", error))?;
            if hit {
                columns.push(column);
            }
        }
        let root = StorageRootId(u64_from_i64(raw, "library_roots.id")?);
        referencing.push(format!("root {root} ({})", columns.join(", ")));
    }
    Err(VoomError::Conflict(format!(
        "storage root {id} cannot retire while other roots name it as a default: {}; \
         repoint those defaults or retire the referencing roots first",
        referencing.join(", ")
    )))
}

/// Most blocking commit records the retire refusal lists before summarizing the rest.
const RETIRE_BLOCKER_LIST_LIMIT: i64 = 5;

/// Refuse retiring a root that still holds the live result location of a committed record
/// whose placement is `staged` or `retained` (#678, ADR 0103 section 6). `placed` results
/// and withdrawn (retired) locations never block.
async fn require_no_unplaced_committed_results(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<(), VoomError> {
    let rows = sqlx::query(
        "SELECT r.id AS record_id, r.placement_state, count(*) OVER () AS total \
         FROM artifact_commit_records r \
         JOIN file_locations fl ON fl.id = r.result_file_location_id \
         WHERE r.state = 'committed' AND r.placement_state IN ('staged', 'retained') \
           AND fl.retired_at IS NULL AND fl.storage_root_id = ? \
         ORDER BY r.id LIMIT ?",
    )
    .bind(root_i64(id)?)
    .bind(RETIRE_BLOCKER_LIST_LIMIT)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("library_roots committed results", error))?;
    let Some(first) = rows.first() else {
        return Ok(());
    };
    let total: i64 = first
        .try_get("total")
        .map_err(|error| map_row_err("library_roots", error))?;
    let mut blockers = Vec::with_capacity(rows.len());
    for row in &rows {
        let record: i64 = row
            .try_get("record_id")
            .map_err(|error| map_row_err("library_roots", error))?;
        let state: String = row
            .try_get("placement_state")
            .map_err(|error| map_row_err("library_roots", error))?;
        blockers.push(format!("commit record {record} ({state})"));
    }
    let shown = i64::try_from(blockers.len()).unwrap_or(total);
    let more = if total > shown {
        format!(" and {} more", total - shown)
    } else {
        String::new()
    };
    Err(VoomError::Conflict(format!(
        "storage root {id} cannot retire while {total} committed result(s) still have their \
         live location on it: {}{more}; promote or relocate those results, or keep the root",
        blockers.join(", ")
    )))
}

async fn get_root_in_tx(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<Option<LibraryRoot>, VoomError> {
    let row = sqlx::query(&format!(
        "SELECT {ROOT_COLS} FROM library_roots r WHERE r.id = ?"
    ))
    .bind(root_i64(id)?)
    .fetch_optional(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("library_roots get in tx", error))?;
    row.as_ref().map(row_to_root).transpose()
}

async fn required_root_in_tx(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<LibraryRoot, VoomError> {
    get_root_in_tx(tx, id)
        .await?
        .ok_or_else(|| VoomError::NotFound(format!("library root {id} not found")))
}

async fn require_owner_not_retired(
    tx: &mut StoreTx<'_>,
    id: NodeId,
) -> Result<NodeStatus, VoomError> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM nodes WHERE id = ?")
        .bind(node_i64(id)?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("storage root owner lookup", error))?;
    let status = status
        .ok_or_else(|| VoomError::NotFound(format!("storage root owner node {id} not found")))?;
    let status = NodeStatus::parse_database("nodes.status", &status)?;
    if status == NodeStatus::Retired {
        return Err(VoomError::Conflict(format!(
            "storage root owner node {id} is retired"
        )));
    }
    Ok(status)
}

async fn require_owner_active(tx: &mut StoreTx<'_>, id: NodeId) -> Result<(), VoomError> {
    let status = require_owner_not_retired(tx, id).await?;
    if status != NodeStatus::Active {
        return Err(VoomError::Conflict(format!(
            "storage root owner node {id} is {}, not active",
            status.as_str()
        )));
    }
    Ok(())
}

async fn require_defaults_in_library(
    tx: &mut StoreTx<'_>,
    library_id: LibraryId,
    input: &NewLibraryRoot,
) -> Result<(), VoomError> {
    require_default_ids_in_library(
        tx,
        library_id,
        &[
            input.default_output_root_id,
            input.default_staging_root_id,
            input.default_backup_root_id,
        ],
    )
    .await
}

async fn require_default_ids_in_library(
    tx: &mut StoreTx<'_>,
    library_id: LibraryId,
    defaults: &[Option<StorageRootId>; 3],
) -> Result<(), VoomError> {
    for root_id in defaults.iter().flatten() {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM library_roots WHERE id = ? AND library_id = ? AND state != 'retired'",
        )
        .bind(root_i64(*root_id)?)
        .bind(i64_from_u64(library_id.0, "libraries.id")?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(|error| VoomError::database_context("storage root default lookup", error))?;
        if found.is_none() {
            return Err(VoomError::Conflict(format!(
                "default storage root {root_id} is missing, retired, or belongs to another library"
            )));
        }
    }
    Ok(())
}

/// Refuse defaults that would fail only after a transcode has run (ADR 0097): each must
/// share the root's owner node, and a staging default must have a live output default of
/// its own, because promotion resolves the final address from it. Paths are never compared.
async fn require_usable_defaults(
    tx: &mut StoreTx<'_>,
    name: &str,
    root: &LibraryRoot,
) -> Result<(), VoomError> {
    require_default_owners_agree(tx, name, root).await?;
    if let Some(staging_id) = root.default_staging_root_id {
        let staging = required_root_in_tx(tx, staging_id).await?;
        if staging.default_output_root_id.is_none() {
            return Err(VoomError::Conflict(format!(
                "{name} cannot use root {staging_id} for staging: root {staging_id} has no \
                 default output root; set one with `voom library root update --root-id \
                 {staging_id} --output-root <id>`"
            )));
        }
        let staging_output = [staging.default_output_root_id, None, None];
        require_default_ids_in_library(tx, root.library_id, &staging_output).await?;
        require_default_owners_agree(tx, &root_name(staging_id), &staging).await?;
    }
    Ok(())
}

fn root_name(id: StorageRootId) -> String {
    format!("storage root {id}")
}

async fn require_default_owners_agree(
    tx: &mut StoreTx<'_>,
    name: &str,
    root: &LibraryRoot,
) -> Result<(), VoomError> {
    for default_id in [
        root.default_output_root_id,
        root.default_staging_root_id,
        root.default_backup_root_id,
    ]
    .into_iter()
    .flatten()
    {
        let default = required_root_in_tx(tx, default_id).await?;
        require_same_owner(name, root, &default)?;
    }
    Ok(())
}

/// Agreement is undecidable while either owner is absent; assigning one decides it.
fn require_same_owner(
    name: &str,
    root: &LibraryRoot,
    default: &LibraryRoot,
) -> Result<(), VoomError> {
    match (root.owner_node_id, default.owner_node_id) {
        (Some(owner), Some(other)) if owner != other => Err(VoomError::Conflict(format!(
            "{name} (node {owner}) and its default root {} (node {other}) must share one owner \
             node; use a default root on node {owner}, or clear this default with `voom library \
             root update` (--clear-output-root, --clear-staging-root or --clear-backup-root)",
            default.id
        ))),
        _ => Ok(()),
    }
}

/// Refuse removing a root's output default while others stage on it.
async fn require_no_staging_users(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<(), VoomError> {
    let users = live_roots_naming(tx, id).await?;
    match users
        .iter()
        .find(|user| user.default_staging_root_id == Some(id))
    {
        Some(user) => Err(VoomError::Conflict(format!(
            "storage root {id} needs a default output root while root {} uses it for staging; set \
             --output-root, or change that root's staging default first",
            user.id
        ))),
        None => Ok(()),
    }
}

/// Every other non-retired root that names `id` as one of its defaults.
async fn live_roots_naming(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
) -> Result<Vec<LibraryRoot>, VoomError> {
    let rows = sqlx::query(&format!(
        "SELECT {ROOT_COLS} FROM library_roots r WHERE r.id != ?1 AND r.state != 'retired' \
           AND ?1 IN (r.default_output_root_id, r.default_staging_root_id, \
                      r.default_backup_root_id) \
         ORDER BY r.id"
    ))
    .bind(root_i64(id)?)
    .fetch_all(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("library_roots default users", error))?;
    rows.iter().map(row_to_root).collect()
}

async fn update_root_settings(
    tx: &mut StoreTx<'_>,
    id: StorageRootId,
    update: &LibraryRootUpdate,
    timestamp: &str,
) -> Result<(), VoomError> {
    for pattern in update
        .include_globs
        .iter()
        .chain(&update.exclude_globs)
        .flatten()
    {
        validate_scan_pattern(pattern)?;
    }
    let include_globs = update
        .include_globs
        .as_ref()
        .map(|value| serialize_json(value, "include_globs"))
        .transpose()?;
    let exclude_globs = update
        .exclude_globs
        .as_ref()
        .map(|value| serialize_json(value, "exclude_globs"))
        .transpose()?;
    let extension_allowlist = update
        .extension_allowlist
        .as_ref()
        .map(|value| serialize_json(value, "extension_allowlist"))
        .transpose()?;
    let result = sqlx::query(
        "UPDATE library_roots SET include_globs = COALESCE(?, include_globs), \
         exclude_globs = COALESCE(?, exclude_globs), \
         extension_allowlist = COALESCE(?, extension_allowlist), \
         scan_mode = COALESCE(?, scan_mode), symlink_policy = COALESCE(?, symlink_policy), \
         hidden_file_policy = COALESCE(?, hidden_file_policy), \
         max_depth = COALESCE(?, max_depth), \
         stability_seconds = COALESCE(?, stability_seconds), \
         debounce_seconds = COALESCE(?, debounce_seconds), \
         default_output_root_id = CASE WHEN ? THEN ? ELSE default_output_root_id END, \
         default_staging_root_id = CASE WHEN ? THEN ? ELSE default_staging_root_id END, \
         default_backup_root_id = CASE WHEN ? THEN ? ELSE default_backup_root_id END, \
         hold_originals_days = CASE WHEN ? THEN ? ELSE hold_originals_days END, \
         updated_at = ? WHERE id = ? AND state != 'retired'",
    )
    .bind(include_globs)
    .bind(exclude_globs)
    .bind(extension_allowlist)
    .bind(update.scan_mode.map(LibraryScanMode::as_str))
    .bind(update.symlink_policy.map(SymlinkPolicy::as_str))
    .bind(update.hidden_file_policy.map(HiddenFilePolicy::as_str))
    .bind(update.max_depth.map(i64::from))
    .bind(update.stability_seconds.map(i64::from))
    .bind(update.debounce_seconds.map(i64::from))
    .bind(i64::from(update.default_output_root_id.is_some()))
    .bind(optional_root_i64(update.default_output_root_id.flatten())?)
    .bind(i64::from(update.default_staging_root_id.is_some()))
    .bind(optional_root_i64(update.default_staging_root_id.flatten())?)
    .bind(i64::from(update.default_backup_root_id.is_some()))
    .bind(optional_root_i64(update.default_backup_root_id.flatten())?)
    .bind(i64::from(update.hold_originals_days.is_some()))
    .bind(update.hold_originals_days.flatten().map(i64::from))
    .bind(timestamp)
    .bind(root_i64(id)?)
    .execute(tx.raw_conn())
    .await
    .map_err(|error| VoomError::database_context("library_roots update", error))?;
    require_one_row(result.rows_affected(), id, "update")
}

fn row_to_effective(row: &SqliteRow) -> Result<EffectiveLibraryRoot, VoomError> {
    let root = row_to_root(row)?;
    let library_present: i64 = row
        .try_get("library_present")
        .map_err(|error| map_row_err("library_roots", error))?;
    let library_enabled: Option<i64> = row
        .try_get("library_enabled")
        .map_err(|error| map_row_err("library_roots", error))?;
    let owner_expected: i64 = row
        .try_get("owner_expected")
        .map_err(|error| map_row_err("library_roots", error))?;
    let owner_status: Option<String> = row
        .try_get("owner_status")
        .map_err(|error| map_row_err("library_roots", error))?;
    if library_present == 0 {
        return Err(VoomError::database(format!(
            "library_roots {} references missing library",
            root.id
        )));
    }
    let library_enabled = match library_enabled {
        Some(0) => false,
        Some(1) => true,
        Some(other) => {
            return Err(VoomError::database(format!(
                "libraries.enabled invalid boolean {other}"
            )));
        }
        None => {
            return Err(VoomError::database(format!(
                "library_roots {} references missing library",
                root.id
            )));
        }
    };
    if owner_expected != 0 && owner_status.is_none() {
        return Err(VoomError::database(format!(
            "library_roots {} references missing owner node",
            root.id
        )));
    }
    let owner_status = owner_status
        .as_deref()
        .map(|value| NodeStatus::parse_database("nodes.status", value))
        .transpose()?;
    let reason = availability_reason(&root, library_enabled, owner_status)?;
    Ok(EffectiveLibraryRoot {
        root,
        available: reason == RootAvailabilityReason::Available,
        reason,
    })
}

fn availability_reason(
    root: &LibraryRoot,
    library_enabled: bool,
    owner_status: Option<NodeStatus>,
) -> Result<RootAvailabilityReason, VoomError> {
    if !library_enabled {
        return Ok(RootAvailabilityReason::LibraryDisabled);
    }
    if !root.enabled {
        return Ok(RootAvailabilityReason::RootDisabled);
    }
    if root.state == StorageRootState::Unassigned {
        return Ok(RootAvailabilityReason::RootUnassigned);
    }
    if root.state != StorageRootState::Active {
        return Ok(RootAvailabilityReason::RootNotActive);
    }
    match owner_status.ok_or_else(|| {
        VoomError::database(format!("active storage root {} has no owner", root.id))
    })? {
        NodeStatus::Active => Ok(RootAvailabilityReason::Available),
        NodeStatus::Registered => Ok(RootAvailabilityReason::OwnerRegistered),
        NodeStatus::Stale => Ok(RootAvailabilityReason::OwnerStale),
        NodeStatus::Retired => Ok(RootAvailabilityReason::OwnerRetired),
    }
}

fn row_to_root(row: &SqliteRow) -> Result<LibraryRoot, VoomError> {
    let t = "library_roots";
    let provider_kind: String = row
        .try_get("provider_kind")
        .map_err(|e| map_row_err(t, e))?;
    let provider_locator: String = row
        .try_get("provider_locator")
        .map_err(|e| map_row_err(t, e))?;
    let state: String = row.try_get("state").map_err(|e| map_row_err(t, e))?;
    let owner_node_id: Option<i64> = row
        .try_get("owner_node_id")
        .map_err(|e| map_row_err(t, e))?;
    let max_depth: Option<i64> = row.try_get("max_depth").map_err(|e| map_row_err(t, e))?;
    let hold_originals_days: Option<i64> = row
        .try_get("hold_originals_days")
        .map_err(|e| map_row_err(t, e))?;
    let root = LibraryRoot {
        id: StorageRootId(checked_u64(row, "id")?),
        library_id: LibraryId(checked_u64(row, "library_id")?),
        owner_node_id: owner_node_id
            .map(|value| u64_from_i64(value, "library_roots.owner_node_id").map(NodeId))
            .transpose()?,
        provider_kind: StorageProviderKind::parse_database(
            "library_roots.provider_kind",
            &provider_kind,
        )?,
        provider_locator: ProviderLocator::parse_database(
            "library_roots.provider_locator",
            provider_locator,
        )?,
        display_locator: string_column(row, "display_locator")?,
        state: StorageRootState::parse_database("library_roots.state", &state)?,
        root_epoch: checked_u64(row, "root_epoch")?,
        activation_identity: row
            .try_get("activation_identity")
            .map_err(|e| map_row_err(t, e))?,
        include_globs: json_list(row, "include_globs")?,
        exclude_globs: json_list(row, "exclude_globs")?,
        extension_allowlist: json_list(row, "extension_allowlist")?,
        scan_mode: LibraryScanMode::parse(&string_column(row, "scan_mode")?)?,
        symlink_policy: SymlinkPolicy::parse(&string_column(row, "symlink_policy")?)?,
        hidden_file_policy: HiddenFilePolicy::parse(&string_column(row, "hidden_file_policy")?)?,
        max_depth: max_depth.map(u32_from_i64).transpose()?,
        stability_seconds: checked_u32(row, "stability_seconds")?,
        debounce_seconds: checked_u32(row, "debounce_seconds")?,
        default_output_root_id: optional_root_column(row, "default_output_root_id")?,
        default_staging_root_id: optional_root_column(row, "default_staging_root_id")?,
        default_backup_root_id: optional_root_column(row, "default_backup_root_id")?,
        hold_originals_days: hold_originals_days.map(u32_from_i64).transpose()?,
        last_scan_session_id: optional_scan_session_column(row, "last_scan_session_id")?,
        enabled: checked_bool(row, "enabled")?,
        created_at: parse_iso8601(&string_column(row, "created_at")?)?,
        updated_at: parse_iso8601(&string_column(row, "updated_at")?)?,
    };
    validate_persisted_root(&root)?;
    Ok(root)
}

fn validate_persisted_root(root: &LibraryRoot) -> Result<(), VoomError> {
    let lifecycle_is_valid = match root.state {
        StorageRootState::Unassigned => {
            root.owner_node_id.is_none() && root.activation_identity.is_none()
        }
        StorageRootState::Configured => {
            root.owner_node_id.is_some() && root.activation_identity.is_none()
        }
        StorageRootState::Active | StorageRootState::Unavailable => {
            root.owner_node_id.is_some() && root.activation_identity.is_some()
        }
        StorageRootState::Retired => {
            root.owner_node_id.is_some() || root.activation_identity.is_none()
        }
    };
    if !lifecycle_is_valid {
        return Err(VoomError::database(format!(
            "library_roots lifecycle columns invalid for root {} in state {}",
            root.id,
            root.state.as_str()
        )));
    }
    if root
        .activation_identity
        .as_deref()
        .is_some_and(|value| value.is_empty() || value.len() > 4096 || value.contains('\0'))
    {
        return Err(VoomError::database(format!(
            "library_roots.activation_identity invalid for root {}",
            root.id
        )));
    }
    Ok(())
}

fn checked_u64(row: &SqliteRow, column: &'static str) -> Result<u64, VoomError> {
    let value: i64 = row
        .try_get(column)
        .map_err(|error| map_row_err("library_roots", error))?;
    u64_from_i64(value, concat!(module_path!(), ": persisted integer"))
}

fn checked_u32(row: &SqliteRow, column: &'static str) -> Result<u32, VoomError> {
    let value: i64 = row
        .try_get(column)
        .map_err(|error| map_row_err("library_roots", error))?;
    u32_from_i64(value)
}

fn checked_bool(row: &SqliteRow, column: &'static str) -> Result<bool, VoomError> {
    let value: i64 = row
        .try_get(column)
        .map_err(|error| map_row_err("library_roots", error))?;
    match value {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(VoomError::database(format!(
            "library_roots.{column} invalid boolean {other}"
        ))),
    }
}

fn string_column(row: &SqliteRow, column: &'static str) -> Result<String, VoomError> {
    row.try_get(column)
        .map_err(|error| map_row_err("library_roots", error))
}

fn optional_root_column(
    row: &SqliteRow,
    column: &'static str,
) -> Result<Option<StorageRootId>, VoomError> {
    let value: Option<i64> = row
        .try_get(column)
        .map_err(|error| map_row_err("library_roots", error))?;
    value
        .map(|value| u64_from_i64(value, "library_roots default root").map(StorageRootId))
        .transpose()
}

fn optional_scan_session_column(
    row: &SqliteRow,
    column: &'static str,
) -> Result<Option<ScanSessionId>, VoomError> {
    let value: Option<i64> = row
        .try_get(column)
        .map_err(|error| map_row_err("library_roots", error))?;
    value
        .map(|value| u64_from_i64(value, "library_roots.last_scan_session_id").map(ScanSessionId))
        .transpose()
}

fn json_list(row: &SqliteRow, column: &'static str) -> Result<Vec<String>, VoomError> {
    let raw = string_column(row, column)?;
    serde_json::from_str(&raw).map_err(|error| {
        VoomError::database_context(format!("library_roots.{column} decode"), error)
    })
}

fn root_i64(id: StorageRootId) -> Result<i64, VoomError> {
    i64_from_u64(id.0, "library_roots.id")
}

fn optional_root_i64(id: Option<StorageRootId>) -> Result<Option<i64>, VoomError> {
    id.map(root_i64).transpose()
}

fn node_i64(id: NodeId) -> Result<i64, VoomError> {
    i64_from_u64(id.0, "nodes.id")
}

fn map_root_insert_error(input: &NewLibraryRoot, error: sqlx::Error) -> VoomError {
    if is_unique_violation(&error) {
        return VoomError::Conflict(format!(
            "storage root provider locator already exists for owner {}",
            input.owner_node_id
        ));
    }
    if is_foreign_key_violation(&error) {
        return VoomError::NotFound(format!(
            "library {} or referenced storage root not found",
            input.library_id
        ));
    }
    VoomError::database_context("library_roots insert", error)
}

fn map_root_write_error(id: StorageRootId, operation: &str, error: sqlx::Error) -> VoomError {
    if is_unique_violation(&error) {
        return VoomError::Conflict(format!(
            "storage root {id} {operation} conflicts with another owner-scoped root"
        ));
    }
    VoomError::database_context(format!("library_roots {operation}"), error)
}

fn is_foreign_key_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(inner) if inner.is_foreign_key_violation())
}

fn require_one_row(rows: u64, id: StorageRootId, operation: &str) -> Result<(), VoomError> {
    if rows == 1 {
        Ok(())
    } else {
        Err(VoomError::Conflict(format!(
            "storage root {id} changed concurrently during {operation}"
        )))
    }
}

fn root_state_conflict(id: StorageRootId, state: StorageRootState, operation: &str) -> VoomError {
    VoomError::Conflict(format!(
        "storage root {id} cannot {operation} from state {}",
        state.as_str()
    ))
}

#[cfg(test)]
#[path = "library_roots_test.rs"]
mod tests;
