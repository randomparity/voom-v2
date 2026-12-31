//! ADR 0193. The mutable root window outlives individual captured inventories.
use serde::{Serialize, Serializer};
use sqlx::{Row, sqlite::SqliteRow};
use time::{Duration, OffsetDateTime};
use voom_core::{
    InventoryEntryId, InventoryGroup, ProviderRelativeLocator, ScanRequestId,
    ScanRequestStatus as Status, ScanScope, ScanSessionId, ScanSessionStatus, StorageRootId,
    VoomError,
};

use super::{
    InventoryEntry, ScanRequest, ScanSession, SqliteScanSessionRepo as Repo, StoreTx, checked_u32,
    checked_u64, i64_from_u64, inventory, iso8601, membership, optional_scan_session_id,
    optional_u64_column, parse_iso8601, string_column,
};

fn db(e: sqlx::Error) -> VoomError {
    VoomError::database_context("inventory drain", e)
}
fn invalid() -> VoomError {
    VoomError::database("invalid inventory drain state")
}

pub(super) fn flag(row: &SqliteRow, key: &'static str) -> Result<bool, VoomError> {
    match checked_u32(row, key)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid()),
    }
}

fn single(n: u64) -> Result<(), VoomError> {
    if n == 1 { Ok(()) } else { Err(invalid()) }
}

#[derive(Debug, Clone, Serialize)]
pub struct VerificationLimits {
    pub storage_root_id: StorageRootId,
    pub budget_bytes: u64,
    pub window_seconds: u32,
    pub window_start: String,
    pub used_bytes: u64,
    pub paused: bool,
    pub foreground: u32,
    #[serde(skip)]
    foreground_after: Option<ScanRequestId>,
    #[serde(skip)]
    background_after: Option<ScanRequestId>,
    #[serde(skip)]
    search_bytes: Option<u64>,
}

impl VerificationLimits {
    #[must_use]
    pub fn searching(&self) -> bool {
        self.search_bytes.is_some()
    }

    pub fn reset(&mut self) {
        self.foreground_after = None;
        self.background_after = None;
        self.search_bytes = None;
    }

    pub fn advance(&mut self, background: bool, id: ScanRequestId) {
        if background {
            self.background_after = Some(id);
        } else {
            self.foreground_after = Some(id);
        }
        self.search_bytes = Some(self.budget_bytes - self.used_bytes);
    }

    // Keep a receipt on each boundary request. A moved cursor must not
    // silently give away a turn. Receipts never participate in pricing.
    pub async fn save_search_in_tx(&self, tx: &mut StoreTx<'_>) -> Result<(), VoomError> {
        let root = i64_from_u64(self.storage_root_id.0, "search root")?;
        let id = |r: ScanRequestId| i64_from_u64(r.0, "search cursor");
        let foreground = self.foreground_after.map(id).transpose()?;
        let background = self.background_after.map(id).transpose()?;
        let bytes = self
            .search_bytes
            .map(|v| i64_from_u64(v, "search capacity"))
            .transpose()?;
        sqlx::query(
            "UPDATE scan_requests SET inspected_remaining=NULL
            WHERE storage_root_id=? AND inspected_remaining IS NOT NULL",
        )
        .bind(root)
        .execute(tx.raw_conn())
        .await
        .map_err(db)?;
        if bytes.is_some() {
            let written = sqlx::query(
                "UPDATE scan_requests SET inspected_remaining=? WHERE storage_root_id=?
                AND ((id=? AND background=0) OR (id=? AND background=1))",
            )
            .bind(bytes)
            .bind(root)
            .bind(foreground)
            .bind(background)
            .execute(tx.raw_conn())
            .await
            .map_err(db)?
            .rows_affected();
            if written != u64::from(foreground.is_some()) + u64::from(background.is_some()) {
                return Err(invalid());
            }
        }
        single(sqlx::query("UPDATE verification_limits SET foreground_after=?,background_after=?,search_bytes=?
             WHERE storage_root_id=?")
            .bind(foreground).bind(background).bind(bytes).bind(root)
            .execute(tx.raw_conn()).await.map_err(db)?.rows_affected())
    }

    async fn validate_search(&self, tx: &mut StoreTx<'_>) -> Result<(), VoomError> {
        let rows = sqlx::query(
            "SELECT id,background,scope,inspected_remaining FROM scan_requests
            WHERE storage_root_id=? AND inspected_remaining IS NOT NULL",
        )
        .bind(i64_from_u64(self.storage_root_id.0, "search root")?)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(db)?;
        let mut foreground = self.foreground_after;
        let mut background = self.background_after;
        if rows.is_empty() == self.searching()
            || self.search_bytes.is_some_and(|v| v > self.budget_bytes)
        {
            return Err(invalid());
        }
        for row in rows {
            let id = ScanRequestId(checked_u64(&row, "id")?);
            let expected = if flag(&row, "background")? {
                background.take()
            } else {
                foreground.take()
            };
            if id.0 == 0
                || expected != Some(id)
                || string_column(&row, "scope")? != "verify"
                || self.search_bytes != Some(checked_u64(&row, "inspected_remaining")?)
            {
                return Err(invalid());
            }
        }
        if foreground.is_some() || background.is_some() {
            return Err(invalid());
        }
        Ok(())
    }

    /// Preview a new window. Only an admission persists the new start.
    pub fn at(&mut self, now: OffsetDateTime) -> Result<(), VoomError> {
        if now - parse_iso8601(&self.window_start)?
            >= Duration::seconds(i64::from(self.window_seconds))
        {
            self.window_start = iso8601(now)?;
            self.used_bytes = 0;
        }
        if self
            .search_bytes
            .is_some_and(|v| v < self.budget_bytes - self.used_bytes)
        {
            self.reset();
        }
        Ok(())
    }

    pub async fn save_in_tx(&self, tx: &mut StoreTx<'_>) -> Result<(), VoomError> {
        self.save_search_in_tx(tx).await?;
        single(sqlx::query("UPDATE verification_limits SET budget_bytes=?,window_start=?,used_bytes=?,paused=?,foreground=? WHERE storage_root_id=?")
            .bind(i64_from_u64(self.budget_bytes,"budget")?).bind(&self.window_start)
            .bind(i64_from_u64(self.used_bytes,"reserved bytes")?).bind(self.paused)
            .bind(self.foreground).bind(i64_from_u64(self.storage_root_id.0,"root")?)
            .execute(tx.raw_conn()).await.map_err(db)?.rows_affected())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct InventoryDrain {
    pub storage_root_id: StorageRootId,
    pub inventory_id: ScanSessionId,
    pub original_budget: u64,
    pub root_epoch: u64,
    pub total: u64,
    pub visited: u64,
    pub superseded: u64,
    pub verified: u64,
    pub cursor: Option<ProviderRelativeLocator>,
    pub walk_id: Option<ScanSessionId>,
}

impl InventoryDrain {
    pub async fn advance_in_tx(&self, tx: &mut StoreTx<'_>) -> Result<(), VoomError> {
        single(sqlx::query("UPDATE inventory_drains SET visited=?, superseded=?, verified=?, cursor=? WHERE inventory_id=?")
            .bind(i64_from_u64(self.visited,"drain visited")?)
            .bind(i64_from_u64(self.superseded,"drain superseded")?)
            .bind(i64_from_u64(self.verified,"drain verified")?)
            .bind(self.cursor.as_ref().map(ProviderRelativeLocator::as_str))
            .bind(i64_from_u64(self.inventory_id.0,"drain inventory")?)
            .execute(tx.raw_conn()).await.map_err(db)?.rows_affected())
    }
}

impl Repo {
    pub async fn limits_in_tx(
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<VerificationLimits>, VoomError> {
        let row = sqlx::query(
            "SELECT v.*,r.id AS linked_root FROM verification_limits v
            LEFT JOIN library_roots r ON r.id=v.storage_root_id WHERE v.storage_root_id=?",
        )
        .bind(i64_from_u64(root.0, "verification root")?)
        .fetch_optional(tx.raw_conn())
        .await
        .map_err(db)?;
        let Some(row) = row else {
            // A missing parent must never restore unrestricted admission.
            let orphan: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM inventory_drains WHERE storage_root_id=?)",
            )
            .bind(i64_from_u64(root.0, "verification root")?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(db)?;
            return if orphan { Err(invalid()) } else { Ok(None) };
        };
        let limits = VerificationLimits {
            storage_root_id: root,
            budget_bytes: checked_u64(&row, "budget_bytes")?,
            window_seconds: checked_u32(&row, "window_seconds")?,
            window_start: string_column(&row, "window_start")?,
            used_bytes: checked_u64(&row, "used_bytes")?,
            paused: flag(&row, "paused")?,
            foreground: checked_u32(&row, "foreground")?,
            foreground_after: optional_u64_column(&row, "foreground_after")?.map(ScanRequestId),
            background_after: optional_u64_column(&row, "background_after")?.map(ScanRequestId),
            search_bytes: optional_u64_column(&row, "search_bytes")?,
        };
        parse_iso8601(&limits.window_start)?;
        if checked_u64(&row, "linked_root")? != root.0
            || root.0 == 0
            || limits.budget_bytes == 0
            || limits.window_seconds == 0
            || limits.used_bytes > limits.budget_bytes
            || limits.foreground > 3
        {
            return Err(invalid());
        }
        limits.validate_search(tx).await?;
        Ok(Some(limits))
    }

    pub async fn latest_drain_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<Option<InventoryDrain>, VoomError> {
        let row = sqlx::query(
            "SELECT max(inventory_id) AS latest FROM inventory_drains WHERE storage_root_id=?",
        )
        .bind(i64_from_u64(root.0, "drain root")?)
        .fetch_one(tx.raw_conn())
        .await
        .map_err(db)?;
        let Some(id) = optional_scan_session_id(&row, "latest")? else {
            return Ok(None);
        };
        self.drain_in_tx(tx, id).await
    }

    pub async fn drain_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        id: ScanSessionId,
    ) -> Result<Option<InventoryDrain>, VoomError> {
        let row=sqlx::query("SELECT d.*,v.budget_bytes FROM inventory_drains d
             LEFT JOIN verification_limits v ON v.storage_root_id=d.storage_root_id WHERE d.inventory_id=?")
            .bind(i64_from_u64(id.0,"inventory")?).fetch_optional(tx.raw_conn()).await.map_err(db)?;
        let Some(row) = row else { return Ok(None) };
        let cursor: Option<String> = row.try_get("cursor").map_err(db)?;
        let drain = InventoryDrain {
            storage_root_id: StorageRootId(checked_u64(&row, "storage_root_id")?),
            inventory_id: id,
            root_epoch: checked_u64(&row, "root_epoch")?,
            original_budget: checked_u64(&row, "original_budget")?,
            total: checked_u64(&row, "total")?,
            visited: checked_u64(&row, "visited")?,
            verified: checked_u64(&row, "verified")?,
            superseded: checked_u64(&row, "superseded")?,
            cursor: cursor
                .map(|s| ProviderRelativeLocator::parse_database("inventory drain cursor", &s))
                .transpose()?,
            walk_id: optional_scan_session_id(&row, "walk_id")?,
        };
        let source = self
            .mutation_session_in_tx(tx, id)
            .await?
            .ok_or_else(invalid)?;
        if drain.storage_root_id != source.storage_root_id
            || drain.root_epoch != source.root_epoch
            || source.scope != ScanScope::Inventory
            || source.status != ScanSessionStatus::Succeeded
            || id.0 == 0
            || self.inventory_lease_in_tx(tx, &source).await?.is_none()
            || drain.total != source.observation_count
            || drain.visited > drain.total
            || drain.verified + drain.superseded > drain.visited
            || drain.original_budget == 0
            || drain.original_budget > checked_u64(&row, "budget_bytes")?
            || drain.cursor.is_none() != (drain.visited == 0)
        {
            return Err(invalid());
        }
        if let Some(cursor) = &drain.cursor {
            // Check the ordinal, not just cursor existence. Completed captures
            // remain on the admission path, so seek straight to their final key.
            let sql = if drain.visited == drain.total {
                "SELECT primary_locator FROM inventory_groups WHERE session_id=?
                 ORDER BY primary_locator DESC LIMIT 1 OFFSET ?"
            } else {
                "SELECT primary_locator FROM inventory_groups WHERE session_id=?
                 ORDER BY primary_locator LIMIT 1 OFFSET ?"
            };
            let offset = if drain.visited == drain.total {
                0
            } else {
                drain.visited - 1
            };
            let expected: Option<String> = sqlx::query_scalar(sql)
                .bind(i64_from_u64(id.0, "inventory")?)
                .bind(i64_from_u64(offset, "inventory cursor")?)
                .fetch_optional(tx.raw_conn())
                .await
                .map_err(db)?;
            if expected.as_deref() != Some(cursor.as_str()) {
                return Err(invalid());
            }
        }
        if let Some(walk_id) = drain.walk_id {
            let walk = self
                .mutation_session_in_tx(tx, walk_id)
                .await?
                .ok_or_else(invalid)?;
            if walk_id <= id
                || walk.storage_root_id != drain.storage_root_id
                || matches!(walk.scope, ScanScope::Verify(_))
            {
                return Err(invalid());
            }
        }
        Ok(Some(drain))
    }

    /// Validate the entire selected history once, before making it recoverable.
    pub async fn capture_inventory_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        source: &ScanSession,
        limits: &VerificationLimits,
    ) -> Result<InventoryDrain, VoomError> {
        let root = i64_from_u64(source.storage_root_id.0, "root")?;
        let id = i64_from_u64(source.id.0, "inventory")?;
        let row=sqlx::query("SELECT count(*) AS groups_count,
           (SELECT max(id) FROM scan_sessions WHERE storage_root_id=? AND scope='inventory') AS latest
           FROM inventory_groups WHERE session_id=?")
            .bind(root).bind(id).fetch_one(tx.raw_conn()).await.map_err(db)?;
        let count = checked_u64(&row, "groups_count")?;
        let lease = self.inventory_lease_in_tx(tx, source).await?;
        if source.scope != ScanScope::Inventory
            || source.status != ScanSessionStatus::Succeeded
            || optional_scan_session_id(&row, "latest")? != Some(source.id)
            || lease.is_none()
        {
            return Err(VoomError::Conflict(
                "drain requires the latest complete grouped inventory".into(),
            ));
        }
        super::validate_completion_high_watermark_in_tx(tx, source).await?;
        membership::check_groups(tx, source, count, &mut inventory::CheckedBatches::default())
            .await?;
        let budget = i64_from_u64(limits.budget_bytes, "budget")?;
        sqlx::query("INSERT INTO verification_limits(storage_root_id,budget_bytes,window_seconds,window_start,used_bytes,paused,foreground)
           VALUES(?,?,?,?,0,0,0) ON CONFLICT(storage_root_id) DO NOTHING")
            .bind(root).bind(budget).bind(limits.window_seconds).bind(&limits.window_start)
            .execute(tx.raw_conn()).await.map_err(db)?;
        sqlx::query("INSERT INTO inventory_drains(inventory_id,storage_root_id,root_epoch,original_budget,total,visited,superseded,verified)
           VALUES(?,?,?,?,?,0,0,0)")
            .bind(id).bind(root).bind(i64_from_u64(source.root_epoch,"epoch")?).bind(budget)
            .bind(i64_from_u64(count,"group count")?).execute(tx.raw_conn()).await.map_err(db)?;
        // A provisional request made during this walk can name a primary
        // that did not survive into the completed revision.
        sqlx::query(
            "UPDATE scan_requests AS r SET included=1 WHERE storage_root_id=? AND revision_id=?
            AND status IN ('waiting','retry','admitted') AND EXISTS(
                SELECT 1 FROM inventory_entries i JOIN inventory_groups g
                ON g.primary_locator=i.provider_relative_locator AND g.session_id=r.revision_id
                WHERE i.id=r.entry_id AND i.storage_root_id=r.storage_root_id)",
        )
        .bind(root)
        .bind(id)
        .execute(tx.raw_conn())
        .await
        .map_err(db)?;
        self.drain_in_tx(tx, source.id).await?.ok_or_else(invalid)
    }

    /// Only historical group keys determine page boundaries. The live entry
    /// may instead point at a later direct verification or a newer walk.
    pub async fn drain_page_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        drain: &InventoryDrain,
    ) -> Result<Vec<(InventoryEntry, bool)>, VoomError> {
        let id = i64_from_u64(drain.inventory_id.0, "inventory")?;
        let after = drain
            .cursor
            .as_ref()
            .map_or("", ProviderRelativeLocator::as_str);
        let source = self
            .mutation_session_in_tx(tx, drain.inventory_id)
            .await?
            .ok_or_else(invalid)?;
        let rows=sqlx::query("SELECT g.primary_locator,i.id,r.id AS included
            FROM inventory_groups g
            LEFT JOIN inventory_entries i ON i.storage_root_id=? AND i.provider_relative_locator=g.primary_locator
            LEFT JOIN scan_requests r ON r.revision_id=g.session_id AND r.entry_id=i.id AND r.included=1
            WHERE g.session_id=? AND g.primary_locator>=? ORDER BY g.primary_locator LIMIT 34")
            .bind(i64_from_u64(drain.storage_root_id.0,"drain root")?).bind(id).bind(after)
            .fetch_all(tx.raw_conn()).await.map_err(db)?;
        let offset = usize::from(drain.cursor.is_some());
        if offset == 1
            && string_column(rows.first().ok_or_else(invalid)?, "primary_locator")? != after
        {
            return Err(invalid());
        }
        let remaining = usize::try_from(drain.total - drain.visited).map_err(|_| invalid())?;
        if rows.len() - offset != remaining.min(34 - offset) {
            return Err(invalid());
        }
        let mut page = Vec::new();
        for row in rows.iter().skip(offset).take(32) {
            let path = ProviderRelativeLocator::parse_database(
                "captured primary",
                &string_column(row, "primary_locator")?,
            )?;
            membership::historical_group_in_tx(tx, &source, &path).await?;
            let entry = InventoryEntryId(checked_u64(row, "id")?);
            let (item, _) = Self::inventory_selection_in_tx(tx, entry).await?;
            if item.storage_root_id != drain.storage_root_id
                || item.provider_relative_locator != path
            {
                return Err(invalid());
            }
            let included = optional_u64_column(row, "included")?.map(ScanRequestId);
            if let Some(id) = included {
                let r = self.request_in_tx(tx, id).await?;
                if r.storage_root_id != drain.storage_root_id
                    || r.entry_id != Some(entry)
                    || r.expected_inventory_id != Some(drain.inventory_id)
                {
                    return Err(invalid());
                }
            }
            page.push((item, included.is_some()));
        }
        Ok(page)
    }

    pub async fn set_priority_in_tx(
        tx: &mut StoreTx<'_>,
        request: &ScanRequest,
        background: bool,
    ) -> Result<(), VoomError> {
        if request.background && !background {
            Self::reset_search_in_tx(tx, request.storage_root_id).await?;
        }
        single(sqlx::query("UPDATE scan_requests AS r SET background=?,
            included=included OR (EXISTS(SELECT 1 FROM inventory_drains d JOIN inventory_entries i ON i.id=r.entry_id
                JOIN inventory_groups g ON g.session_id=d.inventory_id AND g.primary_locator=i.provider_relative_locator
                WHERE d.inventory_id=r.revision_id AND d.storage_root_id=r.storage_root_id
                AND i.storage_root_id=r.storage_root_id
                AND (d.cursor IS NULL OR d.cursor<i.provider_relative_locator))
                AND NOT EXISTS(SELECT 1 FROM scan_requests p WHERE p.included=1
                    AND p.entry_id=r.entry_id AND p.revision_id=r.revision_id))
            WHERE id=? AND scope='verify'")
            .bind(background).bind(i64_from_u64(request.request_id.0,"request")?)
            .execute(tx.raw_conn()).await.map_err(db)?.rows_affected())
    }

    pub async fn priced_candidates_in_tx(
        tx: &mut StoreTx<'_>,
        limits: &VerificationLimits,
        background: bool,
        limit: u32,
    ) -> Result<Vec<ScanRequestId>, VoomError> {
        let after = if background {
            limits.background_after
        } else {
            limits.foreground_after
        };
        let rows = sqlx::query(
            "SELECT id FROM scan_requests
            WHERE storage_root_id=? AND background=? AND status IN ('waiting','retry')
            AND scope='verify' AND id>? ORDER BY id LIMIT ?",
        )
        .bind(i64_from_u64(limits.storage_root_id.0, "root")?)
        .bind(background)
        .bind(i64_from_u64(after.map_or(0, |id| id.0), "search cursor")?)
        .bind(limit)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(db)?;
        rows.iter()
            .map(|row| checked_u64(row, "id").map(ScanRequestId))
            .collect()
    }

    pub(super) async fn reset_search_in_tx(
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
    ) -> Result<(), VoomError> {
        if let Some(mut limits) = Self::limits_in_tx(tx, root).await?
            && limits.searching()
        {
            limits.reset();
            limits.save_search_in_tx(tx).await?;
        }
        Ok(())
    }

    pub async fn verification_cost_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        request: &ScanRequest,
    ) -> Result<u128, VoomError> {
        let ScanScope::Verify(path) = &request.scope else {
            return Err(invalid());
        };
        let id = request.expected_inventory_id.ok_or_else(invalid)?;
        let source = self
            .mutation_session_in_tx(tx, id)
            .await?
            .ok_or_else(invalid)?;
        logical_bytes(&membership::historical_group_in_tx(tx, &source, path).await?)
    }
}

pub(super) fn logical_bytes(group: &InventoryGroup) -> Result<u128, VoomError> {
    group
        .sidecars
        .iter()
        .try_fold(3 * u128::from(group.primary.size_bytes), |total, member| {
            total
                .checked_add(u128::from(member.size_bytes))
                .ok_or_else(invalid)
        })
}

impl VerificationLimits {
    pub fn new(
        storage_root_id: StorageRootId,
        budget_bytes: u64,
        window_seconds: u32,
        now: OffsetDateTime,
    ) -> Result<Self, VoomError> {
        if budget_bytes == 0 || i64::try_from(budget_bytes).is_err() || window_seconds == 0 {
            return Err(VoomError::Config(
                "expected a positive budget up to i64::MAX and positive window seconds".into(),
            ));
        }
        Ok(Self {
            storage_root_id,
            budget_bytes,
            window_seconds,
            window_start: iso8601(now)?,
            used_bytes: 0,
            paused: false,
            foreground: 0,
            foreground_after: None,
            background_after: None,
            search_bytes: None,
        })
    }
}

// One saved primary may cost more than u64 even though each size fits SQLite.
fn byte_count<S: Serializer>(n: &u128, s: S) -> Result<S::Ok, S::Error> {
    match u64::try_from(*n) {
        Ok(v) => s.serialize_u64(v),
        Err(_) => s.serialize_str(&n.to_string()),
    }
}

#[derive(Debug, Serialize)]
pub struct LogicalBytes(#[serde(serialize_with = "byte_count")] pub u128);

#[derive(Debug)]
pub struct InventoryFilter<'a> {
    pub path: Option<&'a str>,
    pub state: Option<&'a str>,
}

#[derive(Debug, Serialize)]
pub struct InventoryItem {
    #[serde(flatten)]
    pub entry: InventoryEntry,
    pub verification_age_seconds: Option<u64>,
    pub logical_bytes: Option<LogicalBytes>,
    pub oversize: bool,
    pub request: Option<ScanRequest>,
}

impl InventoryItem {
    fn status(&self) -> Option<Status> {
        self.request.as_ref().map(|r| r.status)
    }

    fn matches(&self, state: &str) -> bool {
        match state {
            "verified" => self.entry.verified_at.is_some(),
            "pending" => {
                self.entry.membership_session_id.is_some() && self.entry.verified_at.is_none()
            }
            "stale" => self.entry.stale_root,
            "missing" => self.entry.missing,
            "ungrouped" => {
                !self.entry.stale_root
                    && !self.entry.missing
                    && self.entry.membership_session_id.is_none()
            }
            "oversize" => self.oversize,
            _ => self.status().is_some_and(|status| status.as_str() == state),
        }
    }
}

#[derive(Default, Debug, Serialize)]
pub struct InventoryCoverage {
    pub total: u64,
    pub verified: u64,
    pub oldest_verification_age_seconds: Option<u64>,
    pub missing: u64,
    pub stale: u64,
    pub ungrouped: u64,
    pub pending: u64,
    #[serde(serialize_with = "byte_count")]
    pub pending_bytes: u128,
    pub oversize: u64,
    pub waiting: u64,
    pub active: u64,
    pub retry: u64,
    pub failed: u64,
    pub blocked: u64,
    pub superseded: u64,
    pub limits: Option<VerificationLimits>,
    pub drain: Option<InventoryDrain>,
    pub measured_hash_bytes: Option<u64>,
    pub measured_tool_bytes: Option<u64>,
    pub measured_network_bytes: Option<u64>,
}

impl InventoryCoverage {
    fn add(&mut self, item: &InventoryItem) -> Result<(), VoomError> {
        self.total += 1;
        self.missing += u64::from(item.entry.missing);
        self.stale += u64::from(item.entry.stale_root);
        self.ungrouped += u64::from(item.matches("ungrouped"));
        self.pending += u64::from(item.matches("pending"));
        if let Some(age) = item.verification_age_seconds {
            self.verified += 1;
            self.oldest_verification_age_seconds =
                self.oldest_verification_age_seconds.max(Some(age));
        }
        match item.status() {
            Some(Status::Waiting) => self.waiting += 1,
            Some(Status::Retry) => self.retry += 1,
            Some(Status::Admitted | Status::Running) => self.active += 1,
            Some(Status::Blocked) => self.blocked += 1,
            Some(Status::Failed) => self.failed += 1,
            _ => {}
        }
        if let Some(LogicalBytes(price)) = item.logical_bytes {
            self.oversize += u64::from(item.oversize);
            self.pending_bytes = self.pending_bytes.checked_add(price).ok_or_else(invalid)?;
        }
        Ok(())
    }
}

impl Repo {
    async fn report_page_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        path: &str,
        budget: Option<u64>,
        now: OffsetDateTime,
    ) -> Result<Vec<InventoryItem>, VoomError> {
        let rows = sqlx::query(&format!(
            "SELECT e.*,
            (SELECT max(id) FROM scan_requests WHERE entry_id=e.id) AS latest_request
            FROM ({} WHERE i.storage_root_id=? AND i.id>? AND instr(i.provider_relative_locator,?)>0
            ORDER BY i.id LIMIT 128) e ORDER BY e.id",
            inventory::SELECT_ENTRY
        ))
        .bind(i64_from_u64(root.0, "inventory root")?)
        .bind(i64_from_u64(
            after.map_or(0, |id| id.0),
            "inventory cursor",
        )?)
        .bind(path)
        .fetch_all(tx.raw_conn())
        .await
        .map_err(db)?;
        let mut items = Vec::new();
        for row in rows {
            let entry = inventory::entry(tx, &row).await?;
            let request = if let Some(id) = optional_u64_column(&row, "latest_request")? {
                Some(self.request_in_tx(tx, ScanRequestId(id)).await?)
            } else {
                None
            };
            let age = entry
                .verified_at
                .as_deref()
                .map(parse_iso8601)
                .transpose()?
                .map(|at| u64::try_from((now - at).whole_seconds()).unwrap_or_default());
            let outstanding = request
                .as_ref()
                .filter(|r| r.expected_inventory_id == entry.membership_session_id)
                .map(|r| r.status);
            let logical_bytes = if let Some(id) = entry.membership_session_id
                && !matches!(outstanding, Some(Status::Admitted | Status::Running))
                && (age.is_none() || matches!(outstanding, Some(Status::Waiting | Status::Retry)))
            {
                let source = self
                    .mutation_session_in_tx(tx, id)
                    .await?
                    .ok_or_else(invalid)?;
                let group = membership::historical_group_in_tx(
                    tx,
                    &source,
                    &entry.provider_relative_locator,
                )
                .await?;
                Some(logical_bytes(&group)?)
            } else {
                None
            };
            let oversize = logical_bytes
                .zip(budget)
                .is_some_and(|(price, cap)| price > u128::from(cap));
            items.push(InventoryItem {
                entry,
                request,
                verification_age_seconds: age,
                logical_bytes: logical_bytes.map(LogicalBytes),
                oversize,
            });
        }
        Ok(items)
    }

    pub async fn coverage_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        now: OffsetDateTime,
    ) -> Result<InventoryCoverage, VoomError> {
        let mut report = InventoryCoverage {
            limits: Self::limits_in_tx(tx, root).await?,
            drain: self.latest_drain_in_tx(tx, root).await?,
            ..InventoryCoverage::default()
        };
        if let Some(limits) = &mut report.limits {
            limits.at(now)?;
        }
        if let Some(drain) = &report.drain {
            let row = sqlx::query(
                "SELECT count(*) AS total FROM scan_requests
                WHERE revision_id=? AND included=1 AND status='superseded'",
            )
            .bind(i64_from_u64(drain.inventory_id.0, "drain")?)
            .fetch_one(tx.raw_conn())
            .await
            .map_err(db)?;
            report.superseded = checked_u64(&row, "total")? + drain.superseded;
            if report.superseded > drain.total {
                return Err(invalid());
            }
        }
        let mut after = None;
        loop {
            let items = self
                .report_page_in_tx(
                    tx,
                    root,
                    after,
                    "",
                    report.limits.as_ref().map(|l| l.budget_bytes),
                    now,
                )
                .await?;
            for item in &items {
                report.add(item)?;
                after = Some(item.entry.id);
            }
            if items.len() < 128 {
                return Ok(report);
            }
        }
    }

    pub async fn listing_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        mut after: Option<InventoryEntryId>,
        limit: u32,
        filter: InventoryFilter<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<InventoryItem>, VoomError> {
        let InventoryFilter { path, state } = filter;
        if let Some(s) = state
            && !matches!(
                s,
                "verified" | "pending" | "missing" | "stale" | "ungrouped" | "oversize"
            )
            && Status::parse_database("state", s.to_owned()).is_err()
        {
            return Err(VoomError::Config(format!("unknown inventory state {s}")));
        }
        let budget = Self::limits_in_tx(tx, root).await?.map(|l| l.budget_bytes);
        let mut result = Vec::new();
        while result.len() < limit as usize {
            let items = self
                .report_page_in_tx(tx, root, after, path.unwrap_or_default(), budget, now)
                .await?;
            let Some(last) = items.last() else { break };
            after = Some(last.entry.id);
            let remaining = limit as usize - result.len();
            result.extend(
                items
                    .into_iter()
                    .filter(|item| state.is_none_or(|s| item.matches(s)))
                    .take(remaining),
            );
        }
        Ok(result)
    }
}
