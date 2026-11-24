// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The one persistent cache, an embedded pure-Rust store (redb) on a configured path.
//!
//! Keys are strings. MOTIS answers live under `m|<data version>|<request>` and never expire: an entry dies
//! when the bundle's version changes (old versions are pruned). Google answers live under `g|<request>` with
//! an expiry. There is no size cap.

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::path::Path;
use std::sync::Arc;

/// Bodies are stored zstd-compressed (level 3) in this table. The table of the uncompressed format is
/// `answers`; it is deleted when the store is opened, so old entries are simply dropped.
const TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("answers-zstd");
const OLD_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("answers");
const ZSTD_LEVEL: i32 = 3;

/// A stored answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Unix seconds after which the entry is dead; 0 means never.
    pub expiry: u64,
    /// The response headers to replay.
    pub headers: Vec<(String, String)>,
    /// The response body.
    pub body: Vec<u8>,
}

impl Entry {
    fn encode(&self) -> Vec<u8> {
        let hdr: String = self
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\n"))
            .collect();
        let body = zstd::encode_all(self.body.as_slice(), ZSTD_LEVEL).unwrap_or_default();
        let mut out = Vec::with_capacity(12 + hdr.len() + body.len());
        out.extend(self.expiry.to_be_bytes());
        out.extend((hdr.len() as u32).to_be_bytes());
        out.extend(hdr.as_bytes());
        out.extend(body);
        out
    }

    fn decode(b: &[u8]) -> Option<Entry> {
        let expiry = u64::from_be_bytes(b.get(..8)?.try_into().ok()?);
        let n = u32::from_be_bytes(b.get(8..12)?.try_into().ok()?) as usize;
        let hdr = std::str::from_utf8(b.get(12..12 + n)?).ok()?;
        let headers = hdr
            .lines()
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Some(Entry {
            expiry,
            headers,
            body: zstd::decode_all(b.get(12 + n..)?).ok()?,
        })
    }

    fn dead(&self, now: u64) -> bool {
        self.expiry != 0 && self.expiry <= now
    }
}

/// The expiry of a stored value, without decompressing its body.
fn stored_expiry(b: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(..8)?.try_into().ok()?))
}

/// Handle to the store.
#[derive(Clone)]
pub struct Cache {
    db: Arc<Database>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Cache {
    /// Opens (or creates) the store at `path` with the store's own page cache default.
    pub fn open(path: &Path) -> Result<Cache, String> {
        Cache::open_with(path, None)
    }

    /// Opens (or creates) the store at `path`; `mem_bytes` limits the pages kept in memory, `None` leaves the
    /// store's own default.
    pub fn open_with(path: &Path, mem_bytes: Option<usize>) -> Result<Cache, String> {
        let mut b = Database::builder();
        if let Some(n) = mem_bytes {
            b.set_cache_size(n);
        }
        let db = b
            .create(path)
            .map_err(|e| format!("cache {}: {e}", path.display()))?;
        let w = db.begin_write().map_err(|e| e.to_string())?;
        // Entries of the old, uncompressed format are dropped.
        let _ = w.delete_table(OLD_TABLE);
        w.open_table(TABLE).map_err(|e| e.to_string())?;
        w.commit().map_err(|e| e.to_string())?;
        Ok(Cache { db: Arc::new(db) })
    }

    /// Looks a key up. Dead (expired) entries are removed (after checking again inside the write, so a fresh
    /// entry stored in between survives) and reported as absent.
    pub async fn get(&self, key: String) -> Option<Entry> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let r = db.begin_read().ok()?;
            let t = r.open_table(TABLE).ok()?;
            let e = Entry::decode(t.get(key.as_bytes()).ok()??.value())?;
            if e.dead(now()) {
                drop((t, r));
                if let Ok(w) = db.begin_write() {
                    if let Ok(mut t) = w.open_table(TABLE) {
                        let still_dead = t
                            .get(key.as_bytes())
                            .ok()
                            .flatten()
                            .and_then(|v| Entry::decode(v.value()))
                            .is_none_or(|e| e.dead(now()));
                        if still_dead {
                            let _ = t.remove(key.as_bytes());
                        }
                    }
                    let _ = w.commit();
                }
                return None;
            }
            Some(e)
        })
        .await
        .ok()
        .flatten()
    }

    /// Stores an entry. A failed write only means a later miss, and is logged (the class, never the content).
    pub async fn put(&self, key: String, entry: Entry) {
        let db = self.db.clone();
        let done = tokio::task::spawn_blocking(move || -> Result<(), redb::Error> {
            let mut w = db.begin_write()?;
            // A cache needs no fsync per answer; a crash or node loss may drop the newest entries.
            w.set_durability(redb::Durability::None)?;
            w.open_table(TABLE)?
                .insert(key.as_bytes(), entry.encode().as_slice())?;
            w.commit()?;
            Ok(())
        })
        .await;
        if !matches!(done, Ok(Ok(()))) {
            eprintln!("cnvg: cache write failed");
        }
    }

    /// Removes expired Google entries and, when `keep` names the current data version, MOTIS entries of every
    /// other version. With `None` MOTIS entries are left alone (the version is unknown, so nothing is known to
    /// be stale). Returns how many were removed.
    pub fn prune(&self, keep: Option<&str>) -> usize {
        let t0 = now();
        let live = keep.map(|v| format!("m|{v}|"));
        let Ok(w) = self.db.begin_write() else {
            return 0;
        };
        let mut gone = 0;
        if let Ok(mut t) = w.open_table(TABLE) {
            let mut doomed: Vec<Vec<u8>> = Vec::new();
            if let Ok(iter) = t.iter() {
                for kv in iter.flatten() {
                    let (k, v) = (kv.0.value(), kv.1.value());
                    let stale_motis = live
                        .as_ref()
                        .is_some_and(|l| k.starts_with(b"m|") && !k.starts_with(l.as_bytes()));
                    let dead_google =
                        k.starts_with(b"g|") && stored_expiry(v).is_none_or(|x| x != 0 && x <= t0);
                    if stale_motis || dead_google {
                        doomed.push(k.to_vec());
                    }
                }
            }
            for k in doomed {
                if t.remove(k.as_slice()).is_ok() {
                    gone += 1;
                }
            }
        }
        let _ = w.commit();
        gone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cnvg-cache-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("c.redb")
    }

    fn entry(expiry: u64, body: &str) -> Entry {
        Entry {
            expiry,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn bodies_are_stored_compressed_and_come_back_byte_identical() {
        let body = "{\"direct\":[{\"legs\":[{\"mode\":\"CAR\",\"legGeometry\":{\"points\":\"abcdefgh\"}}]}]}".repeat(500).into_bytes();
        let e = Entry {
            expiry: 7,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.clone(),
        };
        let stored = e.encode();
        assert!(
            stored.len() * 10 < body.len(),
            "repetitive JSON shrinks a lot: {} of {}",
            stored.len(),
            body.len()
        );
        assert_eq!(Entry::decode(&stored).unwrap().body, body);
        let odd: Vec<u8> = (0..=255u8).collect();
        let e2 = Entry {
            expiry: 0,
            headers: vec![],
            body: odd.clone(),
        };
        assert_eq!(
            Entry::decode(&e2.encode()).unwrap().body,
            odd,
            "any bytes, not only JSON"
        );
        assert_eq!(
            Entry::decode(
                &Entry {
                    expiry: 0,
                    headers: vec![],
                    body: vec![]
                }
                .encode()
            )
            .unwrap()
            .body,
            b""
        );
    }

    #[tokio::test]
    async fn entries_of_the_old_uncompressed_format_are_dropped_at_open() {
        let p = tmp("old");
        {
            let db = Database::create(&p).unwrap();
            let w = db.begin_write().unwrap();
            w.open_table(OLD_TABLE)
                .unwrap()
                .insert(b"m|v1|x".as_slice(), b"anything".as_slice())
                .unwrap();
            w.commit().unwrap();
        }
        let c = Cache::open(&p).unwrap();
        assert!(c.get("m|v1|x".into()).await.is_none());
        let r = c.db.begin_read().unwrap();
        assert!(r.open_table(OLD_TABLE).is_err(), "the old table is gone");
    }

    #[tokio::test]
    async fn the_page_cache_size_is_a_setting() {
        let c = Cache::open_with(&tmp("mem"), Some(1 << 20)).unwrap();
        c.put("g|x".into(), entry(0, "v")).await;
        assert_eq!(c.get("g|x".into()).await.unwrap().body, b"v");
    }

    #[test]
    fn entries_round_trip() {
        let e = entry(5, "{\"a\":1}\n");
        assert_eq!(Entry::decode(&e.encode()), Some(e));
        assert_eq!(Entry::decode(b"short"), None);
    }

    #[tokio::test]
    async fn get_put_expiry_and_persistence() {
        let p = tmp("a");
        let c = Cache::open(&p).unwrap();
        assert!(c.get("m|v1|x".into()).await.is_none());
        c.put("m|v1|x".into(), entry(0, "one")).await;
        c.put("g|dead".into(), entry(1, "old")).await;
        c.put("g|alive".into(), entry(now() + 3600, "new")).await;
        assert_eq!(c.get("m|v1|x".into()).await.unwrap().body, b"one");
        assert!(c.get("g|dead".into()).await.is_none(), "expired");
        assert_eq!(c.get("g|alive".into()).await.unwrap().body, b"new");
        drop(c);
        let c = Cache::open(&p).unwrap();
        assert_eq!(
            c.get("m|v1|x".into()).await.unwrap().body,
            b"one",
            "survives a restart"
        );
    }

    #[tokio::test]
    async fn prune_drops_other_versions_and_expired_google() {
        let c = Cache::open(&tmp("b")).unwrap();
        c.put("m|v1|x".into(), entry(0, "old")).await;
        c.put("m|v2|x".into(), entry(0, "cur")).await;
        c.put("g|dead".into(), entry(1, "d")).await;
        c.put("g|alive".into(), entry(now() + 3600, "a")).await;
        assert_eq!(c.prune(Some("v2")), 2);
        assert!(c.get("m|v1|x".into()).await.is_none());
        assert!(c.get("m|v2|x".into()).await.is_some());
        assert!(c.get("g|alive".into()).await.is_some());
        assert_eq!(
            c.prune(None),
            0,
            "without a version MOTIS entries are left alone"
        );
        assert!(c.get("m|v2|x".into()).await.is_some());
    }
}
