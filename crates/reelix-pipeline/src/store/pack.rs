//! What a pack import did with each file (`pack_import_files`, migration 0019): the ledger that
//! makes a second run file nothing twice and that the content manual import reads.

use reelix_db::{Db, Result, now_ms};

/// One audio file (radio) or book folder (audiobooks) of a tracked download.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct PackFileRow {
    pub tracked_id: i64,
    pub download_id: String,
    /// `radio` or `audiobook`.
    pub kind: String,
    pub source: String,
    pub item_id: Option<i64>,
    /// `high`, `medium` or `low`; `manual` for a file chosen by hand.
    pub confidence: String,
    pub reason: String,
    /// `filed`, `held` or `extra`.
    pub state: String,
    pub destination: Option<String>,
    /// `auto` or `manual`.
    pub how: String,
}

pub const FILED: &str = "filed";
pub const HELD: &str = "held";
pub const EXTRA: &str = "extra";

/// Records (or replaces) what happened to one file.
pub async fn upsert(db: &Db, r: &PackFileRow) -> Result<()> {
    sqlx::query(
        "INSERT INTO pack_import_files (tracked_id, download_id, kind, source, item_id, confidence, reason, \
         state, destination, how, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (tracked_id, source) DO UPDATE SET item_id = excluded.item_id, \
         confidence = excluded.confidence, reason = excluded.reason, state = excluded.state, \
         destination = excluded.destination, how = excluded.how, updated_at = excluded.updated_at",
    )
    .bind(r.tracked_id)
    .bind(&r.download_id)
    .bind(&r.kind)
    .bind(&r.source)
    .bind(r.item_id)
    .bind(&r.confidence)
    .bind(&r.reason)
    .bind(&r.state)
    .bind(&r.destination)
    .bind(&r.how)
    .bind(now_ms())
    .execute(db.pool())
    .await?;
    Ok(())
}

/// Every recorded file of a tracked download, in path order.
pub async fn for_tracked(db: &Db, tracked_id: i64) -> Result<Vec<PackFileRow>> {
    Ok(sqlx::query_as(
        "SELECT tracked_id, download_id, kind, source, item_id, confidence, reason, state, destination, how \
         FROM pack_import_files WHERE tracked_id = ? ORDER BY source",
    )
    .bind(tracked_id)
    .fetch_all(db.pool())
    .await?)
}
