//! Checked inventory coverage and live ID pagination (ADR 0193).
use super::{
    InventoryEntry, ScanRequest, SqliteScanSessionRepo as Repo, StoreTx, i64_from_u64, inventory,
    membership, optional_u64_column, parse_iso8601,
};
use serde::{Serialize, Serializer};
use time::OffsetDateTime;
use voom_core::{
    InventoryEntryId, InventoryGroup, ScanRequestId, ScanRequestStatus as Status, ScanSessionId,
    StorageRootId, VoomError,
};

fn db(e: sqlx::Error) -> VoomError {
    VoomError::database_context("inventory report", e)
}
fn invalid() -> VoomError {
    VoomError::database("invalid inventory cost or source")
}

fn logical_bytes(group: &InventoryGroup) -> Result<u128, VoomError> {
    group
        .sidecars
        .iter()
        .try_fold(3 * u128::from(group.primary.size_bytes), |total, member| {
            total
                .checked_add(u128::from(member.size_bytes))
                .ok_or_else(invalid)
        })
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
    pub waiting: u64,
    pub active: u64,
    pub retry: u64,
    pub failed: u64,
    pub blocked: u64,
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
        boundary: &mut Option<(ScanSessionId, u64)>,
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
            let entry = inventory::entry(tx, &row, boundary).await?;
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
            items.push(InventoryItem {
                entry,
                request,
                verification_age_seconds: age,
                logical_bytes: logical_bytes.map(LogicalBytes),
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
        let mut report = InventoryCoverage::default();
        let mut boundary = None;
        let mut after = None;
        loop {
            let items = self
                .report_page_in_tx(tx, root, after, "", &mut boundary, now)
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
                "verified" | "pending" | "missing" | "stale" | "ungrouped"
            )
            && Status::parse_database("state", s.to_owned()).is_err()
        {
            return Err(VoomError::Config(format!("unknown inventory state {s}")));
        }
        let mut boundary = None;
        let mut result = Vec::new();
        while result.len() < limit as usize {
            let items = self
                .report_page_in_tx(
                    tx,
                    root,
                    after,
                    path.unwrap_or_default(),
                    &mut boundary,
                    now,
                )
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
