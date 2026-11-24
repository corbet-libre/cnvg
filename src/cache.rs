// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The one persistent cache, an embedded pure-Rust store (redb) on a configured path.
//!
//! Keys are strings. MOTIS answers live under `m|<data version>|<request>` and never expire: an entry dies
//! when the bundle's version changes (old versions are pruned). Google answers live under `g|<request>` with
//! an expiry. There is no size cap.

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::path::Path;
use std::sync::Arc;

const TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("answers");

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
        let mut out = Vec::with_capacity(12 + hdr.len() + self.body.len());
        out.extend(self.expiry.to_be_bytes());
        out.extend((hdr.len() as u32).to_be_bytes());
        out.extend(hdr.as_bytes());
        out.extend(&self.body);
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
            body: b.get(12 + n..)?.to_vec(),
        })
    }

    fn dead(&self, now: u64) -> bool {
        self.expiry != 0 && self.expiry <= now
    }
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
    /// Opens (or creates) the store at `path`.
    pub fn open(path: &Path) -> Result<Cache, String> {
        let db = Database::create(path).map_err(|e| format!("cache {}: {e}", path.display()))?;
        let w = db.begin_write().map_err(|e| e.to_string())?;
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
                        k.starts_with(b"g|") && Entry::decode(v).is_none_or(|e| e.dead(t0));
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
