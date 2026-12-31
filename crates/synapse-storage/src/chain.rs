//! Links between action log rows, so a changed, removed or slipped-in row shows.
//!
//! Every write to `CF_ACTION_LOG` adds one link per row to `CF_ACTION_CHAIN` in the
//! same atomic batch. A link holds the row's hash and the hash of the link before
//! it. The storage writer thread builds the links, so no caller waits for another.
//!
//! Someone able to rewrite the whole database could rebuild every link. The proof
//! against that is a head hash kept somewhere else: `verify` checks one if given.

use std::collections::{HashMap, HashSet};

use rocksdb::{ColumnFamilyRef, DB, IteratorMode, WriteBatch};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{StorageError, StorageResult, cf, compaction};

const START: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// `ts_ns` must keep its name: the age filter looks for it.
#[derive(Serialize, Deserialize)]
struct Link {
    ts_ns: u64,
    key: String,
    /// Hash of the row, or `None` when Synapse itself deleted it.
    row: Option<String>,
    prev: String,
    hash: String,
}

impl Link {
    fn compute_hash(&self, seq: u64) -> String {
        let mut hasher = Sha256::new();
        hasher.update(seq.to_be_bytes());
        hasher.update(self.ts_ns.to_be_bytes());
        for part in [
            &self.prev,
            &self.key,
            self.row.as_deref().unwrap_or("deleted"),
        ] {
            hasher.update(part.as_bytes());
            hasher.update([0]);
        }
        hex(&hasher.finalize())
    }
}

/// Newest link: its number and hash.
#[derive(Clone, Debug)]
pub struct Head {
    seq: u64,
    hash: String,
}

/// What a check of the whole log found. Row lists hold action log keys in hex.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ChainReport {
    /// No row was changed, removed or added behind Synapse's back.
    pub intact: bool,
    pub links: u64,
    pub first_seq: Option<u64>,
    pub head_seq: Option<u64>,
    pub head_hash: Option<String>,
    /// Rows present whose content matches their link.
    pub rows_matching: u64,
    /// Rows older than the retention age, removed as planned.
    pub rows_aged_out: u64,
    /// Rows written before linking existed, which cannot be checked.
    pub rows_before_linking: u64,
    pub rows_changed: Vec<String>,
    /// Also lists rows dropped early because the log reached its size limit.
    pub rows_removed: Vec<String>,
    pub rows_added: Vec<String>,
    /// Link numbers that do not follow from the link before them.
    pub broken_links: Vec<u64>,
    /// Whether the given earlier head is still part of the log.
    pub known_head_present: Option<bool>,
}

/// Adds links for `rows` to `batch`. The caller stores the new head once written.
pub fn link_rows<'a>(
    db: &DB,
    batch: &mut WriteBatch,
    head: Option<Head>,
    rows: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
) -> StorageResult<Head> {
    let links = handle(db, cf::CF_ACTION_CHAIN)?;
    let mut head = match head {
        Some(head) => head,
        None => load_head(db, &links)?,
    };
    let ts_ns = compaction::current_time_ns();
    for (key, value) in rows {
        let seq = head.seq + 1;
        let mut link = Link {
            ts_ns,
            key: hex(key),
            row: value.map(|value| hex(&Sha256::digest(value))),
            prev: head.hash,
            hash: String::new(),
        };
        link.hash = link.compute_hash(seq);
        let encoded = serde_json::to_vec(&link).map_err(|error| StorageError::WriteFailed {
            cf_name: cf::CF_ACTION_CHAIN.to_owned(),
            detail: error.to_string(),
        })?;
        batch.put_cf(&links, seq.to_be_bytes(), encoded);
        head = Head {
            seq,
            hash: link.hash,
        };
    }
    Ok(head)
}

fn load_head(db: &DB, links: &ColumnFamilyRef<'_>) -> StorageResult<Head> {
    let Some(newest) = db.iterator_cf(links, IteratorMode::End).next() else {
        return Ok(Head {
            seq: 0,
            hash: START.to_owned(),
        });
    };
    let (key, value) = newest.map_err(|error| read_failed(error.to_string()))?;
    let (seq, link) = decode(&key, &value)?;
    Ok(Head {
        seq,
        hash: link.hash,
    })
}

/// Reads every link and row and compares them, all as of one moment.
pub fn verify(db: &DB, known_head: Option<&str>) -> StorageResult<ChainReport> {
    let links = handle(db, cf::CF_ACTION_CHAIN)?;
    let rows = handle(db, cf::CF_ACTION_LOG)?;
    let snapshot = db.snapshot();
    let mut report = ChainReport {
        known_head_present: known_head.map(|_| false),
        ..ChainReport::default()
    };
    // The newest link of a key says what that row must look like now.
    let mut expected: HashMap<String, (u64, Option<String>)> = HashMap::new();
    let mut before: Option<Head> = None;
    let mut linking_began = u64::MAX;
    for item in snapshot.iterator_cf(&links, IteratorMode::Start) {
        let (key, value) = item.map_err(|error| read_failed(error.to_string()))?;
        let (seq, link) = decode(&key, &value)?;
        let follows = match &before {
            Some(before) => seq == before.seq + 1 && link.prev == before.hash,
            // Older links have aged out, unless this is the very first.
            None => seq != 1 || link.prev == START,
        };
        if !follows || link.hash != link.compute_hash(seq) {
            report.broken_links.push(seq);
        }
        report.links += 1;
        report.first_seq.get_or_insert(seq);
        linking_began = linking_began.min(link.ts_ns);
        if known_head == Some(link.hash.as_str()) {
            report.known_head_present = Some(true);
        }
        before = Some(Head {
            seq,
            hash: link.hash,
        });
        expected.insert(link.key, (link.ts_ns, link.row));
    }
    if let Some(head) = before {
        report.head_seq = Some(head.seq);
        report.head_hash = Some(head.hash);
    }

    let mut seen = HashSet::new();
    for item in snapshot.iterator_cf(&rows, IteratorMode::Start) {
        let (key, value) = item.map_err(|error| read_failed(error.to_string()))?;
        let key = hex(&key);
        match expected.get(&key) {
            Some((_, Some(hash))) if *hash == hex(&Sha256::digest(&value)) => {
                report.rows_matching += 1;
            }
            Some((_, Some(_))) => report.rows_changed.push(key.clone()),
            None if compaction::extract_ts_ns(&value).is_some_and(|ts| ts < linking_began) => {
                report.rows_before_linking += 1;
            }
            _ => report.rows_added.push(key.clone()),
        }
        if expected.contains_key(&key) {
            seen.insert(key);
        }
    }
    let now = compaction::current_time_ns();
    let max_age = compaction::ttl_ns_for_cf(cf::CF_ACTION_LOG).unwrap_or(u64::MAX);
    for (key, (ts_ns, row)) in &expected {
        if row.is_none() || seen.contains(key) {
            continue;
        }
        if now.saturating_sub(*ts_ns) > max_age {
            report.rows_aged_out += 1;
        } else {
            report.rows_removed.push(key.clone());
        }
    }
    report.rows_removed.sort_unstable();
    report.intact = report.rows_changed.is_empty()
        && report.rows_removed.is_empty()
        && report.rows_added.is_empty()
        && report.broken_links.is_empty()
        && report.known_head_present != Some(false);
    Ok(report)
}

fn decode(key: &[u8], value: &[u8]) -> StorageResult<(u64, Link)> {
    let seq = <[u8; 8]>::try_from(key)
        .map(u64::from_be_bytes)
        .map_err(|_| read_failed(format!("link key {} is not 8 bytes", hex(key))))?;
    let link = serde_json::from_slice(value)
        .map_err(|error| read_failed(format!("link {seq} is unreadable: {error}")))?;
    Ok((seq, link))
}

fn handle<'db>(db: &'db DB, name: &str) -> StorageResult<ColumnFamilyRef<'db>> {
    db.cf_handle(name)
        .ok_or_else(|| read_failed(format!("column family handle missing: {name}")))
}

fn read_failed(detail: String) -> StorageError {
    StorageError::ReadFailed {
        cf_name: cf::CF_ACTION_CHAIN.to_owned(),
        detail,
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
