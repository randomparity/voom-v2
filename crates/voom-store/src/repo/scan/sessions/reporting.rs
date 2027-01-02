//! Checked inventory coverage and live ID pagination (ADR 0193).
use super::{
    InventoryEntry, ScanRequest, SqliteScanSessionRepo as Repo, StoreTx, i64_from_u64, inventory,
    optional_u64_column, parse_iso8601,
};
use serde::{Serialize, Serializer};
use time::OffsetDateTime;
use voom_core::{
    InventoryEntryId, InventoryGroup, ScanRequestId, ScanRequestStatus as Status, StorageRootId,
    VoomError,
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
    async fn report_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        filter: InventoryFilter<'_>,
        now: OffsetDateTime,
        mut visit: impl FnMut(InventoryItem) -> Result<bool, VoomError>,
    ) -> Result<(), VoomError> {
        let root = i64_from_u64(root.0, "inventory root")?;
        let mut cursor = after
            .map(|id| i64_from_u64(id.0, "inventory cursor"))
            .transpose()?;
        let mut page = inventory::PublicationPage::default();
        loop {
            let op = if cursor.is_some() { ">" } else { ">=" };
            let sql = inventory::page_sql(&format!(
                "SELECT e.*, (SELECT max(id) FROM scan_requests WHERE entry_id=e.incoming_ordinal) AS latest_request
                FROM ({} WHERE i.storage_root_id=? AND i.id {op} ? AND instr(i.provider_relative_locator,?)>0
                ORDER BY i.id LIMIT 128) e",
                inventory::SELECT_ENTRY
            ));
            let rows = sqlx::query(&sql)
                .bind(root)
                .bind(cursor.unwrap_or(i64::MIN))
                .bind(filter.path.unwrap_or_default())
                .fetch_all(tx.raw_conn())
                .await
                .map_err(db)?;
            for row in &rows {
                let (entry, group) = inventory::entry(tx, row, &mut page).await?;
                if entry.id.0 == 0 {
                    return Err(invalid());
                }
                cursor = Some(i64_from_u64(entry.id.0, "inventory cursor")?);
                let request = if let Some(id) = optional_u64_column(row, "latest_request")? {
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
                let logical_bytes = if entry.membership_session_id.is_some()
                    && !matches!(outstanding, Some(Status::Admitted | Status::Running))
                    && (age.is_none()
                        || matches!(outstanding, Some(Status::Waiting | Status::Retry)))
                {
                    Some(LogicalBytes(logical_bytes(&group.ok_or_else(invalid)?)?))
                } else {
                    None
                };
                let item = InventoryItem {
                    entry,
                    request,
                    verification_age_seconds: age,
                    logical_bytes,
                };
                if filter.state.is_none_or(|state| item.matches(state)) && !visit(item)? {
                    return Ok(());
                }
            }
            if rows.len() < 128 {
                return Ok(());
            }
        }
    }

    pub async fn coverage_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        now: OffsetDateTime,
    ) -> Result<InventoryCoverage, VoomError> {
        let mut report = InventoryCoverage::default();
        self.report_in_tx(
            tx,
            root,
            None,
            InventoryFilter {
                path: None,
                state: None,
            },
            now,
            |item| {
                report.add(&item)?;
                Ok(true)
            },
        )
        .await?;
        Ok(report)
    }

    pub async fn listing_in_tx(
        &self,
        tx: &mut StoreTx<'_>,
        root: StorageRootId,
        after: Option<InventoryEntryId>,
        limit: u32,
        filter: InventoryFilter<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<InventoryItem>, VoomError> {
        if let Some(s) = filter.state
            && !matches!(
                s,
                "verified" | "pending" | "missing" | "stale" | "ungrouped"
            )
            && Status::parse_database("state", s.to_owned()).is_err()
        {
            return Err(VoomError::Config(format!("unknown inventory state {s}")));
        }
        let mut result = Vec::new();
        if limit > 0 {
            self.report_in_tx(tx, root, after, filter, now, |item| {
                result.push(item);
                Ok(result.len() < limit as usize)
            })
            .await?;
        }
        Ok(result)
    }
}
