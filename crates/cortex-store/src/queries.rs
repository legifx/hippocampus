//! Read and write operations against the store.
//!
//! Scope for M0: enough to index paths, record episodes and answer a path query. Content
//! extraction, fusion and ranking arrive in M2 — this module is expected to grow, not to be
//! replaced.

use crate::error::{Result, StoreError};
use crate::Store;
use cortex_core::ids::{EpisodeId, NodeId, SessionId, ZoneId};
use cortex_core::model::{Action, Actor, Episode, Node, NodeKind, Tier};
use cortex_core::zones::Zone;
use rusqlite::{params, OptionalExtension, Row};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Everything needed to record a node the first time it is seen, or to refresh it.
#[derive(Debug, Clone)]
pub struct NodeUpsert {
    pub kind: NodeKind,
    pub path: PathBuf,
    pub parent_id: Option<NodeId>,
    pub mime: Option<String>,
    pub size: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub inode: i64,
    pub dev: i64,
    /// The zone this path belongs to, when the caller already knows it.
    ///
    /// `None` means "not known here", not "no zone": a bulk pass leaves this unset and lets
    /// `assign_zones` work it out for the whole index at once, while an incremental insert
    /// fills it in from the cached zone list so a newly created file is not colourless until
    /// the next reconcile.
    pub zone_id: Option<ZoneId>,
}

/// What the index believes about one path. The comparison unit for reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedNode {
    pub id: NodeId,
    pub path: PathBuf,
    pub kind: NodeKind,
    pub size: i64,
    pub mtime: i64,
    pub inode: i64,
    pub dev: i64,
}

/// Aggregate counts, for `cortex status`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub files: i64,
    pub dirs: i64,
    pub chunks: i64,
    pub episodes: i64,
    pub embeddings: i64,
    pub outbox_pending: i64,
}

/// A batch of writes sharing one transaction.
///
/// SQLite commits every statement separately unless told otherwise, and each commit is a
/// durability barrier. Indexing a hundred thousand files one autocommitted statement at a time
/// is dominated entirely by that barrier — it was the difference between four minutes and a few
/// seconds on the reference corpus. Anything that writes more than a handful of rows should go
/// through here.
pub struct Batch<'a> {
    tx: &'a rusqlite::Transaction<'a>,
}

impl Batch<'_> {
    /// The transaction this batch runs in.
    ///
    /// Visible to sibling modules so that chunk writes share one commit barrier with the node
    /// write that caused them — a document produces tens of chunks, and committing each of
    /// them separately is the cost this whole type exists to avoid.
    pub(crate) fn tx(&self) -> &rusqlite::Connection {
        self.tx
    }

    pub fn upsert_node(&self, node: &NodeUpsert, now: i64) -> Result<NodeId> {
        upsert_node_on(self.tx, node, now)
    }

    pub fn append_episode(
        &self,
        ts: i64,
        actor: &Actor,
        action: Action,
        node_id: Option<NodeId>,
        session_id: Option<&SessionId>,
        metadata: &serde_json::Value,
    ) -> Result<EpisodeId> {
        append_episode_on(self.tx, ts, actor, action, node_id, session_id, metadata)
    }

    pub fn remove_path(&self, path: &Path) -> Result<usize> {
        remove_path_on(self.tx, path)
    }

    pub fn rename_node(&self, from: &Path, to: &Path) -> Result<usize> {
        rename_node_on(self.tx, from, to)
    }
}

impl Store {
    /// Run many writes inside one transaction.
    ///
    /// The closure sees a [`Batch`]; returning `Err` rolls everything back, which is the
    /// behaviour a partially-applied index repair should have.
    pub fn batch<T>(&self, f: impl FnOnce(&Batch<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.conn();
        // `IMMEDIATE`, not the default `DEFERRED`. A deferred transaction begins as a reader
        // and takes the write lock on its first write — and if another connection holds it by
        // then, SQLite returns `SQLITE_BUSY` *immediately* rather than waiting, because a
        // reader that waited to become a writer could deadlock. `busy_timeout` does not help
        // there. Taking the write lock up front means contention is a wait, as intended.
        //
        // This did not matter while the whole store was one connection behind one mutex; it
        // matters now that it is a pool (D53).
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result = {
            let batch = Batch { tx: &tx };
            f(&batch)?
        };
        tx.commit()?;
        Ok(result)
    }

    /// Insert or refresh a node, returning its id.
    ///
    /// Identity is the path. Move detection by `(dev, inode)` belongs to the watcher in M1 and
    /// is deliberately not attempted here — a manual index pass has no way to distinguish a
    /// move from a copy-then-delete.
    pub fn upsert_node(&self, node: &NodeUpsert, now: i64) -> Result<NodeId> {
        upsert_node_on(&self.conn(), node, now)
    }

    pub fn node_by_id(&self, id: NodeId) -> Result<Option<Node>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id, kind, path, parent_id, mime, size, mtime, ctime, inode, dev,
                    content_hash, tier, salience, pinned, zone_id, first_seen, last_seen
             FROM nodes WHERE id = ?1",
            [id.0],
            row_to_node,
        )
        .optional()
        .map_err(StoreError::from)?
        .transpose()
    }

    pub fn node_by_path(&self, path: &Path) -> Result<Option<Node>> {
        let conn = self.conn();
        conn.query_row(
            "SELECT id, kind, path, parent_id, mime, size, mtime, ctime, inode, dev,
                    content_hash, tier, salience, pinned, zone_id, first_seen, last_seen
             FROM nodes WHERE path = ?1",
            [path_to_str(path)?],
            row_to_node,
        )
        .optional()
        .map_err(StoreError::from)?
        .transpose()
    }

    /// Append an episode. Episodes are never updated, so this is the only way in.
    pub fn append_episode(
        &self,
        ts: i64,
        actor: &Actor,
        action: Action,
        node_id: Option<NodeId>,
        session_id: Option<&SessionId>,
        metadata: &serde_json::Value,
    ) -> Result<EpisodeId> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO episodes (ts, actor, action, node_id, session_id, metadata_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                ts,
                actor.as_str(),
                action.as_str(),
                node_id.map(i64::from),
                session_id.map(|s| s.0.as_str()),
                serde_json::to_string(metadata)?,
            ],
        )?;
        Ok(EpisodeId(conn.last_insert_rowid()))
    }

    /// Most recent episodes first.
    pub fn recent_episodes(&self, limit: usize) -> Result<Vec<Episode>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, ts, actor, action, node_id, session_id, metadata_json
             FROM episodes ORDER BY ts DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], row_to_episode)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .collect()
    }

    /// A node's identity as the index currently records it. Used by reconciliation.
    pub fn nodes_under(&self, prefix: &Path) -> Result<Vec<IndexedNode>> {
        let conn = self.conn();
        let prefix = path_to_str(prefix)?;
        let mut stmt = conn.prepare(
            "SELECT id, path, kind, size, mtime, inode, dev
             FROM nodes
             WHERE path IS NOT NULL AND (path = ?1 OR path LIKE ?1 || '/%')
             ORDER BY path",
        )?;
        let rows = stmt.query_map([prefix], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (id, path, kind, size, mtime, inode, dev) = row?;
            out.push(IndexedNode {
                id: NodeId(id),
                path: PathBuf::from(path),
                kind: NodeKind::parse(&kind)
                    .ok_or_else(|| StoreError::corrupt(format!("unknown node kind: {kind}")))?,
                size,
                mtime,
                inode,
                dev,
            });
        }
        Ok(out)
    }

    /// Find a node by the identity the kernel gives it.
    ///
    /// This is how a move is recognised when only the reconcile scan sees it: the path changed
    /// but `(dev, inode)` did not, so it is the same file and its history should follow it.
    pub fn node_by_identity(&self, dev: i64, inode: i64) -> Result<Option<NodeId>> {
        if inode == 0 {
            return Ok(None);
        }
        let conn = self.conn();
        conn.query_row(
            "SELECT id FROM nodes WHERE dev = ?1 AND inode = ?2 LIMIT 1",
            [dev, inode],
            |r| r.get::<_, i64>(0).map(NodeId),
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Move a node to a new path, keeping its identity.
    ///
    /// Not a delete plus an insert: the node id is what edges, chunks, embeddings and episodes
    /// point at. Re-creating it would sever every one of those and force a re-embed, which is
    /// exactly the cost move detection exists to avoid.
    ///
    /// Descendants follow, because renaming a directory renames everything beneath it.
    pub fn rename_node(&self, from: &Path, to: &Path) -> Result<usize> {
        rename_node_on(&self.conn(), from, to)
    }

    /// Remove a node and everything beneath it.
    ///
    /// Episodes deliberately survive — they are the ground truth the index is rebuilt from,
    /// and an episode about a file that no longer exists is the entire point of an episodic
    /// memory.
    ///
    /// A large directory goes in portions, each its own transaction. As one it held the write lock
    /// for minutes, and nobody else could store anything until it was through (D137). Interrupted
    /// halfway, the rest is found by the next reconcile.
    pub fn remove_path(&self, path: &Path) -> Result<usize> {
        let removed = self.remove_files(&self.files_under(path)?, REMOVE_FOR)?;
        // The directories, and whatever was written meanwhile.
        Ok(removed + patiently(|| remove_path_on(&self.conn(), path))?)
    }

    /// Remove files, holding the write lock for about `slice` at a time.
    ///
    /// Time and not a number of files: one file may have no chunks and the next one thousands, and
    /// 256 of the latter kept everybody else waiting for three minutes.
    fn remove_files(&self, files: &[i64], slice: std::time::Duration) -> Result<usize> {
        let mut done = 0;
        while done < files.len() {
            if done > 0 {
                std::thread::sleep(REMOVE_PAUSE);
            }
            done += patiently(|| {
                self.batch(|batch| {
                    let started = std::time::Instant::now();
                    let mut removed = 0;
                    for file in &files[done..] {
                        bury_chunks_on(batch.tx, "n.id = ?1", file)?;
                        batch.tx.execute("DELETE FROM nodes WHERE id = ?1", [file])?;
                        removed += 1;
                        if started.elapsed() >= slice {
                            break;
                        }
                    }
                    Ok(removed)
                })
            })?;
        }
        Ok(done)
    }

    fn files_under(&self, path: &Path) -> Result<Vec<i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(FILES_BELOW)?;
        let files = stmt
            .query_map([path_to_str(path)?], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(files)
    }

    /// Set a node's parent, linking it into the directory graph.
    /// Set a node's salience.
    ///
    /// The salience *engine* is M5. The column and this writer exist now because ranking
    /// already consumes salience, and a signal that nothing can write is a signal nothing can
    /// test — the difference between "the boost is applied correctly" and "the boost is always
    /// one, so it cannot be wrong".
    pub fn set_salience(&self, node: NodeId, salience: f64) -> Result<()> {
        self.conn().execute(
            "UPDATE nodes SET salience = ?2 WHERE id = ?1",
            params![node.0, salience.clamp(0.0, 1.0)],
        )?;
        Ok(())
    }

    pub fn set_parent(&self, child: NodeId, parent: Option<NodeId>) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE nodes SET parent_id = ?2 WHERE id = ?1",
            params![child.0, parent.map(i64::from)],
        )?;
        Ok(())
    }

    /// Insert or refresh a zone, returning its id.
    ///
    /// A zone whose colour the user has chosen keeps it: regeneration may rename a zone or move
    /// its icon, but silently repainting a deliberate choice would make the setting look broken.
    pub fn upsert_zone(&self, zone: &Zone) -> Result<ZoneId> {
        let conn = self.conn();
        let root = path_to_str(&zone.root_path)?;

        conn.execute(
            "INSERT INTO zones (root_path, name, color_hue, icon, user_override)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_path) DO UPDATE SET
                 name      = excluded.name,
                 icon      = excluded.icon,
                 color_hue = CASE WHEN zones.user_override = 1
                                  THEN zones.color_hue
                                  ELSE excluded.color_hue END",
            params![
                root,
                zone.name,
                zone.color_hue as i64,
                zone.icon,
                zone.user_override as i64,
            ],
        )?;

        let id: i64 = conn.query_row("SELECT id FROM zones WHERE root_path = ?1", [root], |r| {
            r.get(0)
        })?;
        Ok(ZoneId(id))
    }

    /// Every zone, shallowest root first.
    pub fn zones(&self) -> Result<Vec<Zone>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, root_path, name, color_hue, icon, user_override FROM zones ORDER BY root_path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(Zone {
                id: Some(ZoneId(row.get(0)?)),
                root_path: PathBuf::from(row.get::<_, String>(1)?),
                name: row.get(2)?,
                color_hue: row.get::<_, i64>(3)? as u16,
                icon: row.get(4)?,
                user_override: row.get::<_, i64>(5)? != 0,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// How many nodes are currently assigned to each zone.
    pub fn zone_node_counts(&self) -> Result<HashMap<i64, i64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT zone_id, count(*) FROM nodes WHERE zone_id IS NOT NULL GROUP BY zone_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        Ok(rows.collect::<std::result::Result<HashMap<_, _>, _>>()?)
    }

    /// Set a zone's colour by hand, and mark it so regeneration leaves it alone.
    pub fn set_zone_color(&self, id: ZoneId, hue: u16) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE zones SET color_hue = ?2, user_override = 1 WHERE id = ?1",
            params![id.0, (hue % 360) as i64],
        )?;
        Ok(())
    }

    /// Remove zones whose root is no longer among the given set.
    ///
    /// Nodes pointing at a removed zone fall back to `NULL` through the schema's
    /// `ON DELETE SET NULL`, so a stale zone cannot leave dangling references behind.
    pub fn prune_zones(&self, keep: &[PathBuf]) -> Result<usize> {
        let conn = self.conn();
        let existing: Vec<(i64, String)> = {
            let mut stmt = conn.prepare("SELECT id, root_path FROM zones")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };

        let keep: std::collections::HashSet<&Path> = keep.iter().map(|p| p.as_path()).collect();
        let mut removed = 0;
        for (id, root) in existing {
            if !keep.contains(Path::new(&root)) {
                removed += conn.execute("DELETE FROM zones WHERE id = ?1", [id])?;
            }
        }
        Ok(removed)
    }

    /// Assign every node to the deepest zone containing it.
    ///
    /// Done in SQL rather than row by row: a hundred thousand individual updates would take
    /// longer than the entire index run that produced them. Zones are applied shallowest-first
    /// so that a deeper zone overwrites a shallower one and wins, which is the rule from D15.
    pub fn assign_zones(&self) -> Result<usize> {
        let mut zones = self.zones()?;
        zones.sort_by_key(|z| z.root_path.components().count());

        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // Clear first, so that a node which has left every zone does not keep a stale colour.
        tx.execute("UPDATE nodes SET zone_id = NULL WHERE zone_id IS NOT NULL", [])?;

        for zone in &zones {
            let Some(id) = zone.id else { continue };
            let root = path_to_str(&zone.root_path)?;
            tx.execute(
                "UPDATE nodes SET zone_id = ?1
                 WHERE path IS NOT NULL AND (path = ?2 OR path LIKE ?2 || '/%')",
                params![id.0, root],
            )?;
        }

        // Counted after the fact, not by summing the statements above: a node inside three
        // nested zones is written three times and assigned once, and reporting three would be
        // a number that looks like a count of nodes but is not one.
        let assigned: i64 = tx.query_row(
            "SELECT count(*) FROM nodes WHERE zone_id IS NOT NULL",
            [],
            |r| r.get(0),
        )?;

        tx.commit()?;
        Ok(assigned as usize)
    }

    /// Link every node to its parent directory.
    ///
    /// The directory graph is what `structural` queries traverse, and it is cheap to maintain
    /// but easy to forget: `parent_id` stayed `NULL` through all of M1 because nothing ever set
    /// it, and nothing complained, because nothing read it yet.
    ///
    /// Resolved in one pass over the whole index rather than per insert. Looking the parent up
    /// on every upsert would be an extra query per file during a bulk index run, for a
    /// relationship that is trivially derivable in bulk afterwards.
    pub fn link_parents(&self) -> Result<usize> {
        let known: HashMap<String, i64> = {
            let conn = self.conn();
            let mut stmt =
                conn.prepare("SELECT id, path FROM nodes WHERE path IS NOT NULL")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(0)?)))?;
            rows.collect::<std::result::Result<HashMap<_, _>, _>>()?
        };

        // Only rows whose parent is actually wrong are touched, so a steady-state index does
        // no writes at all here.
        let current: Vec<(i64, String, Option<i64>)> = {
            let conn = self.conn();
            let mut stmt =
                conn.prepare("SELECT id, path, parent_id FROM nodes WHERE path IS NOT NULL")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))
            })?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };

        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut linked = 0;

        for (id, path, parent_id) in current {
            let wanted = Path::new(&path)
                .parent()
                .and_then(|p| p.to_str())
                .and_then(|p| known.get(p))
                .copied()
                // A node must never be its own parent: the filesystem root's parent is itself
                // as far as `Path::parent` is concerned once you reach it.
                .filter(|candidate| *candidate != id);

            if wanted != parent_id {
                tx.execute(
                    "UPDATE nodes SET parent_id = ?2 WHERE id = ?1",
                    params![id, wanted],
                )?;
                linked += 1;
            }
        }

        tx.commit()?;
        Ok(linked)
    }

    /// Every indexed path with its node id, for building the in-memory path index at startup.
    pub fn all_paths_with_ids(&self) -> Result<Vec<(NodeId, String)>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT id, path FROM nodes WHERE path IS NOT NULL ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((NodeId(r.get(0)?), r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Every indexed path, sorted.
    ///
    /// This is the backbone of the canonical dump used to prove that `--rebuild-index`
    /// reproduces the same index (hard rule R10), so it is a real API rather than a test helper.
    pub fn all_paths(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT path FROM nodes WHERE path IS NOT NULL ORDER BY path")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn stats(&self) -> Result<Stats> {
        let conn = self.conn();
        let one = |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [], |r| r.get(0))?) };
        Ok(Stats {
            files: one("SELECT count(*) FROM nodes WHERE kind = 'file'")?,
            dirs: one("SELECT count(*) FROM nodes WHERE kind = 'dir'")?,
            chunks: one("SELECT count(*) FROM chunks")?,
            episodes: one("SELECT count(*) FROM episodes")?,
            embeddings: one("SELECT count(*) FROM embeddings")?,
            outbox_pending: one(
                "SELECT count(*) FROM sync_outbox WHERE acked_at IS NULL AND attempts < 100",
            )?,
        })
    }

    /// Reclaim space and rebuild indexes. Blocking and occasionally slow — never on a hot path.
    /// Throw away everything that can be derived again, keeping only what cannot.
    ///
    /// What survives: `episodes`, which is the ground truth and is never mutated (rule R10), and
    /// — unless `keep_embeddings` is false — the vectors, which are keyed by the hash of the text
    /// rather than by the rows being deleted (migration 0003). Keeping them is what makes a
    /// rebuild something a person will actually run: the same corpus comes back without the
    /// model being asked a single question.
    ///
    /// What goes: nodes and everything that cascades from them, the lexical index, and the zones.
    /// All of it is re-derived from the filesystem.
    pub fn clear_derived(&self, keep_embeddings: bool) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // The FTS index is contentless and has no foreign key to cascade through, so it has to
        // be told. `delete-all` is the documented command for exactly this; deleting rows one by
        // one from a table that has just lost its companion would need the text back.
        tx.execute("INSERT INTO chunks_fts(chunks_fts) VALUES('delete-all')", [])?;
        // Chunks, edges and salience entries all cascade from nodes.
        tx.execute("DELETE FROM nodes", [])?;
        tx.execute("DELETE FROM zones", [])?;
        if !keep_embeddings {
            tx.execute("DELETE FROM embeddings", [])?;
        }

        tx.commit()?;
        Ok(())
    }

    /// A stable, sorted description of everything the index believes.
    ///
    /// Two dumps taken before and after `--rebuild-index` must be identical — that is the test
    /// rule R10 asks for, and it is only a test if the format leaves out everything that is
    /// *allowed* to differ. Row ids change on a rebuild and are excluded; so are `first_seen`
    /// and `last_seen`, which record when this index learned something rather than anything
    /// about the filesystem.
    ///
    /// What is included is what a rebuild must reproduce exactly: the path, what kind of thing it
    /// is, its stat, what its content hashed to, how far extraction got, and the hash of every
    /// chunk in order. If a rebuild produced different chunk boundaries, this would say so.
    pub fn canonical_dump(&self) -> Result<String> {
        let conn = self.conn();
        let mut out = String::new();

        let mut nodes = conn.prepare(
            "SELECT id, kind, path, size, mtime, coalesce(content_hash, '-'), tier,
                    extract_state, coalesce(mime, '-')
             FROM nodes WHERE path IS NOT NULL ORDER BY path",
        )?;
        let mut chunks = conn.prepare(
            "SELECT hash FROM chunks WHERE node_id = ?1 ORDER BY ordinal",
        )?;

        let mut rows = nodes.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let kind: String = row.get(1)?;
            let path: String = row.get(2)?;
            let size: i64 = row.get(3)?;
            let mtime: i64 = row.get(4)?;
            let content_hash: String = row.get(5)?;
            let tier: String = row.get(6)?;
            let extract_state: String = row.get(7)?;
            let mime: String = row.get(8)?;

            out.push_str(&format!(
                "{path}\t{kind}\t{size}\t{mtime}\t{content_hash}\t{tier}\t{extract_state}\t{mime}"
            ));
            let hashes: Vec<String> = chunks
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for hash in hashes {
                out.push('\t');
                out.push_str(&hash);
            }
            out.push('\n');
        }

        // Memories have no path, so the loop above cannot see them — and a dump that cannot see
        // them is a dump that would call a rebuild successful after losing every one. M11's
        // Definition of Done §2 is exactly this: the identity is (scope, kind, text), because
        // node ids are renumbered by the rebuild being verified, and the columns that follow
        // are the ones a replay has to reproduce rather than merely recreate.
        let mut memories = conn.prepare(
            "SELECT m.scope, m.kind, m.text, m.confidence, m.usefulness, m.helped_count,
                    m.noise_count, m.retrieved_count, m.human_confirmed,
                    coalesce(s.path, '-'),
                    CASE WHEN m.superseded_by IS NULL THEN '-'
                         ELSE coalesce((SELECT b.scope || '/' || b.kind || '/' || b.text
                                        FROM memories b WHERE b.node_id = m.superseded_by), '?')
                    END,
                    coalesce(m.expires_at, -1),
                    (SELECT coalesce(group_concat(c.hash, ','), '-')
                     FROM chunks c WHERE c.node_id = m.node_id),
                    n.origin, m.authority
             FROM memories m
             LEFT JOIN nodes s ON s.id = m.subject_id
             JOIN nodes n ON n.id = m.node_id
             ORDER BY m.scope, m.kind, m.text",
        )?;
        let mut rows = memories.query([])?;
        while let Some(row) = rows.next()? {
            let scope: String = row.get(0)?;
            let kind: String = row.get(1)?;
            // Newlines in a memory would break one row into several and make two different
            // dumps compare equal. Escaped rather than rejected: a memory is prose.
            let text: String = row.get::<_, String>(2)?.replace('\n', "\\n");
            let confidence: f64 = row.get(3)?;
            let usefulness: f64 = row.get(4)?;
            let helped: i64 = row.get(5)?;
            let noise: i64 = row.get(6)?;
            let retrieved: i64 = row.get(7)?;
            let confirmed: i64 = row.get(8)?;
            let subject: String = row.get(9)?;
            let superseded: String = row.get::<_, String>(10)?.replace('\n', "\\n");
            let expires: i64 = row.get(11)?;
            let hashes: String = row.get(12)?;
            // Last two, so that the line's older positions keep their meaning: who wrote it and
            // what it may be used as. Both are *derived* on write and re-derived on replay, so
            // a replay that decided differently has to show up here rather than in a pack
            // nobody was watching (D98, M12 criterion 1).
            let origin: String = row.get(13)?;
            let authority: String = row.get(14)?;
            out.push_str(&format!(
                "memory\t{scope}\t{kind}\t{text}\t{confidence:.6}\t{usefulness:.6}\t\
                 {helped}\t{noise}\t{retrieved}\t{confirmed}\t{subject}\t{superseded}\t\
                 {expires}\t{hashes}\t{origin}\t{authority}\n"
            ));
        }

        Ok(out)
    }

    /// Read a value from the small key/value table the daemon keeps beside the index.
    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn();
        Ok(conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn vacuum(&self) -> Result<()> {
        let conn = self.conn();
        conn.execute_batch("VACUUM; ANALYZE;")?;
        Ok(())
    }
}


// ---------------------------------------------------------------------------
// Operations expressed against a bare connection.
//
// `Transaction` derefs to `Connection`, so each of these works identically inside a batch and
// on its own. Having one implementation rather than two is the point: a batched path that
// slowly drifts from the unbatched one is a bug waiting for a busy day.
// ---------------------------------------------------------------------------

fn upsert_node_on(conn: &rusqlite::Connection, node: &NodeUpsert, now: i64) -> Result<NodeId> {
    let path = path_to_str(&node.path)?;

    conn.execute(
        "INSERT INTO nodes
             (kind, path, parent_id, mime, size, mtime, ctime, inode, dev, zone_id,
              first_seen, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?11, ?10, ?10)
         -- The unique index on `path` is partial (it excludes pathless concept and
         -- annotation nodes), so the conflict target has to repeat its WHERE clause.
         ON CONFLICT(path) WHERE path IS NOT NULL DO UPDATE SET
             kind      = excluded.kind,
             parent_id = excluded.parent_id,
             mime      = excluded.mime,
             size      = excluded.size,
             mtime     = excluded.mtime,
             ctime     = excluded.ctime,
             inode     = excluded.inode,
             dev       = excluded.dev,
             -- A bulk caller passes no zone; keeping the existing one stops a metadata
             -- refresh from wiping an assignment it simply had no opinion about.
             zone_id   = coalesce(excluded.zone_id, nodes.zone_id),
             -- A file whose size or mtime moved has to be read again; one whose stat is
             -- unchanged must not be, or every reconcile would re-queue the entire index and
             -- extraction would never reach a steady state.
             extract_state = CASE
                 WHEN nodes.size != excluded.size OR nodes.mtime != excluded.mtime
                 THEN 'pending' ELSE nodes.extract_state END,
             last_seen = excluded.last_seen",
        params![
            node.kind.as_str(),
            path,
            node.parent_id.map(i64::from),
            node.mime,
            node.size,
            node.mtime,
            node.ctime,
            node.inode,
            node.dev,
            now,
            node.zone_id.map(|z| z.0),
        ],
    )?;

    let id: i64 = conn.query_row("SELECT id FROM nodes WHERE path = ?1", [path], |r| r.get(0))?;
    Ok(NodeId(id))
}

fn append_episode_on(
    conn: &rusqlite::Connection,
    ts: i64,
    actor: &Actor,
    action: Action,
    node_id: Option<NodeId>,
    session_id: Option<&SessionId>,
    metadata: &serde_json::Value,
) -> Result<EpisodeId> {
    conn.execute(
        "INSERT INTO episodes (ts, actor, action, node_id, session_id, metadata_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            ts,
            actor.as_str(),
            action.as_str(),
            node_id.map(i64::from),
            session_id.map(|s| s.0.as_str()),
            serde_json::to_string(metadata)?,
        ],
    )?;
    Ok(EpisodeId(conn.last_insert_rowid()))
}

/// Note the chunks of every node `filter` selects as dead and drop their FTS rows, ahead of a
/// `DELETE FROM nodes` that cascades the chunks themselves away.
///
/// The cascade reaches neither the contentless FTS index nor the vector index. Before this, a
/// deleted build directory left thousands of orphan vectors behind, the embedding stage saw
/// `present > expected` and rebuilt the whole index — minutes of CPU and disk on a large corpus,
/// again after every churn of that directory (0009 migration, D128).
fn bury_chunks_on(conn: &rusqlite::Connection, filter: &str, value: impl rusqlite::ToSql) -> Result<()> {
    let chunks =
        format!("SELECT c.id FROM chunks c JOIN nodes n ON n.id = c.node_id WHERE {filter}");
    conn.execute(&format!("DELETE FROM chunks_fts WHERE rowid IN ({chunks})"), [&value])?;
    conn.execute(&format!("INSERT OR IGNORE INTO dead_chunks (chunk_id) {chunks}"), [&value])?;
    Ok(())
}

/// Everything below the directory `?1`: `0` is the character after `/`.
///
/// A range and not `LIKE ?1 || '/%'`, which reads every node there is, and in which the underscore
/// of `my_project` also matches the hyphen of `my-project`.
const BELOW: &str = "path > ?1 || '/' AND path < ?1 || '0'";

/// The files below the directory `?1`. `+kind` keeps the planner off the index on `kind`, which lists
/// every file there is: half a second for each directory of a large tree.
const FILES_BELOW: &str =
    "SELECT id FROM nodes WHERE +kind = 'file' AND path > ?1 || '/' AND path < ?1 || '0'";

/// How long a removal holds the write lock, and the gap it leaves for other writers. SQLite asks
/// again every 100 ms while it waits for the lock, so a shorter gap is one a waiting writer mostly
/// sleeps through.
const REMOVE_FOR: std::time::Duration = std::time::Duration::from_millis(200);
pub const REMOVE_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// How often a removal is tried again when the database stays busy, each time after a full
/// `busy_timeout`. Giving up on a directory at the first refusal meant that everything below it
/// was then removed path by path.
const REMOVE_RETRIES: usize = 12;

fn patiently<T>(mut write: impl FnMut() -> Result<T>) -> Result<T> {
    for _ in 0..REMOVE_RETRIES {
        match write() {
            Err(e) if e.is_busy() => {}
            result => return result,
        }
    }
    write()
}

fn remove_path_on(conn: &rusqlite::Connection, path: &Path) -> Result<usize> {
    let path = path_to_str(path)?;
    bury_chunks_on(conn, &format!("n.path = ?1 OR {BELOW}"), path)?;
    Ok(conn.execute(&format!("DELETE FROM nodes WHERE path = ?1 OR {BELOW}"), [path])?)
}

fn rename_node_on(conn: &rusqlite::Connection, from: &Path, to: &Path) -> Result<usize> {
    let from = path_to_str(from)?;
    let to = path_to_str(to)?;

    // Refuse to do anything if the source is not there. Without this guard the destination
    // clean-up below would delete a perfectly good row on behalf of a source that does not
    // exist — which is exactly what a stale caller does after an earlier rename already
    // moved the subtree.
    let source_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM nodes WHERE path = ?1)",
        [from],
        |r| r.get::<_, i64>(0),
    )? == 1;
    if !source_exists {
        return Ok(0);
    }

    // The destination may already exist if the move overwrote something. Its row has to go
    // first, or the unique index on `path` rejects the rename.
    bury_chunks_on(conn, "n.path = ?1", to)?;
    conn.execute("DELETE FROM nodes WHERE path = ?1", [to])?;

    let moved = conn.execute("UPDATE nodes SET path = ?2 WHERE path = ?1", [from, to])?;
    let descendants = conn.execute(
        "UPDATE nodes SET path = ?2 || substr(path, length(?1) + 1)
         WHERE path LIKE ?1 || '/%'",
        [from, to],
    )?;

    Ok(moved + descendants)
}

fn row_to_node(row: &Row<'_>) -> rusqlite::Result<Result<Node>> {
    let kind: String = row.get(1)?;
    let tier: String = row.get(3 + 8)?; // column 11: tier
    let path: Option<String> = row.get(2)?;

    Ok((|| {
        Ok(Node {
            id: NodeId(row.get(0)?),
            kind: NodeKind::parse(&kind)
                .ok_or_else(|| StoreError::corrupt(format!("unknown node kind: {kind}")))?,
            path: PathBuf::from(path.unwrap_or_default()),
            parent_id: row.get::<_, Option<i64>>(3)?.map(NodeId),
            mime: row.get(4)?,
            size: row.get(5)?,
            mtime: row.get(6)?,
            ctime: row.get(7)?,
            inode: row.get(8)?,
            dev: row.get(9)?,
            content_hash: row.get(10)?,
            tier: Tier::parse(&tier)
                .ok_or_else(|| StoreError::corrupt(format!("unknown tier: {tier}")))?,
            salience: row.get(12)?,
            pinned: row.get::<_, i64>(13)? != 0,
            zone_id: row.get::<_, Option<i64>>(14)?.map(cortex_core::ids::ZoneId),
            first_seen: row.get(15)?,
            last_seen: row.get(16)?,
        })
    })())
}

pub(crate) fn row_to_episode(row: &Row<'_>) -> rusqlite::Result<Result<Episode>> {
    let actor: String = row.get(2)?;
    let action: String = row.get(3)?;
    let metadata: String = row.get(6)?;

    Ok((|| {
        Ok(Episode {
            id: EpisodeId(row.get(0)?),
            ts: row.get(1)?,
            actor: Actor::parse(&actor)
                .ok_or_else(|| StoreError::corrupt(format!("unknown actor: {actor}")))?,
            action: Action::parse(&action)
                .ok_or_else(|| StoreError::corrupt(format!("unknown action: {action}")))?,
            node_id: row.get::<_, Option<i64>>(4)?.map(NodeId),
            session_id: row.get::<_, Option<String>>(5)?.map(SessionId),
            metadata: serde_json::from_str(&metadata)?,
        })
    })())
}

/// Paths that are not valid UTF-8 are rejected rather than lossily converted.
///
/// A lossy conversion would produce an index entry that can never be matched back to the real
/// file, which is worse than declining to index it and saying so.
pub(crate) fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| {
        StoreError::corrupt(format!("path is not valid UTF-8: {}", path.display()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upsert(kind: NodeKind, path: &str) -> NodeUpsert {
        NodeUpsert {
            kind,
            path: PathBuf::from(path),
            parent_id: None,
            mime: None,
            size: 0,
            mtime: 0,
            ctime: 0,
            inode: 0,
            dev: 0,
            zone_id: None,
        }
    }

    fn store_with(paths: &[&str]) -> Store {
        let store = Store::open_in_memory().unwrap();
        for p in paths {
            store.upsert_node(&upsert(NodeKind::File, p), 0).unwrap();
        }
        store
    }

    #[test]
    fn a_node_round_trips() {
        let store = Store::open_in_memory().unwrap();
        let mut u = upsert(NodeKind::File, "/home/user/notes.md");
        u.size = 1234;
        u.mtime = 99;
        u.mime = Some("text/markdown".into());

        let id = store.upsert_node(&u, 10).unwrap();
        let node = store.node_by_id(id).unwrap().expect("node must exist");

        assert_eq!(node.path, PathBuf::from("/home/user/notes.md"));
        assert_eq!(node.size, 1234);
        assert_eq!(node.mtime, 99);
        assert_eq!(node.mime.as_deref(), Some("text/markdown"));
        assert_eq!(node.tier, Tier::Stm);
        assert!(!node.pinned);
    }

    #[test]
    fn upserting_the_same_path_updates_rather_than_duplicates() {
        let store = Store::open_in_memory().unwrap();
        let mut u = upsert(NodeKind::File, "/a");
        let first = store.upsert_node(&u, 1).unwrap();

        u.size = 500;
        let second = store.upsert_node(&u, 2).unwrap();

        assert_eq!(first, second, "the same path must keep its node id");
        let node = store.node_by_id(first).unwrap().unwrap();
        assert_eq!(node.size, 500);
        assert_eq!(node.first_seen, 1, "first_seen must not move");
        assert_eq!(node.last_seen, 2, "last_seen must advance");
    }

    #[test]
    fn lookup_by_path_and_by_id_agree() {
        let store = store_with(&["/a/b.txt"]);
        let by_path = store.node_by_path(Path::new("/a/b.txt")).unwrap().unwrap();
        let by_id = store.node_by_id(by_path.id).unwrap().unwrap();
        assert_eq!(by_path.id, by_id.id);
    }

    #[test]
    fn a_missing_node_is_none_rather_than_an_error() {
        let store = Store::open_in_memory().unwrap();
        assert!(store.node_by_id(NodeId(999)).unwrap().is_none());
        assert!(store.node_by_path(Path::new("/nope")).unwrap().is_none());
    }






    #[test]
    fn episodes_append_and_read_back_in_reverse_order() {
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_node(&upsert(NodeKind::File, "/a"), 0).unwrap();

        store
            .append_episode(1, &Actor::Human, Action::Open, Some(id), None, &serde_json::json!({}))
            .unwrap();
        store
            .append_episode(
                2,
                &Actor::Agent("claude".into()),
                Action::Search,
                None,
                Some(&SessionId("s1".into())),
                &serde_json::json!({ "query": "foo" }),
            )
            .unwrap();

        let episodes = store.recent_episodes(10).unwrap();
        assert_eq!(episodes.len(), 2);
        assert_eq!(episodes[0].ts, 2, "most recent first");
        assert_eq!(episodes[0].actor, Actor::Agent("claude".into()));
        assert_eq!(episodes[0].metadata["query"], "foo");
        assert_eq!(episodes[1].actor, Actor::Human);
    }

    fn chunked(store: &Store, path: &str, text: &str) -> NodeId {
        let id = store.upsert_node(&upsert(NodeKind::File, path), 0).unwrap();
        let chunk = crate::chunks::ChunkWrite {
            ordinal: 0,
            byte_start: 0,
            byte_end: text.len() as i64,
            hash: format!("h-{text}"),
            preview: None,
            text: text.to_string(),
        };
        store.replace_chunks(id, &[chunk]).unwrap();
        id
    }

    fn searchable(store: &Store) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH 'alpha OR beta OR gamma'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn removing_a_directory_notes_its_chunks_as_dead() {
        // A cascade from `nodes` reaches `chunks` but neither the FTS rows nor the vector
        // index. Unnoted, every deleted build directory forced a full vector index rebuild.
        let store = Store::open_in_memory().unwrap();
        chunked(&store, "/build/a", "alpha");
        chunked(&store, "/build/sub/b", "beta");
        chunked(&store, "/keep", "gamma");

        store.remove_path(Path::new("/build")).unwrap();

        assert_eq!(store.dead_chunks(10).unwrap().len(), 2, "both buried chunks are noted");
        assert_eq!(searchable(&store), 1, "and only the survivor is still searchable");
    }

    #[test]
    fn a_rename_onto_an_existing_file_notes_the_overwritten_chunks() {
        let store = Store::open_in_memory().unwrap();
        chunked(&store, "/a", "alpha");
        chunked(&store, "/b", "beta");

        store.rename_node(Path::new("/a"), Path::new("/b")).unwrap();

        assert_eq!(store.dead_chunks(10).unwrap().len(), 1, "the overwritten chunk is noted");
        assert_eq!(searchable(&store), 1);
    }

    #[test]
    fn an_episode_survives_its_node_being_removed() {
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_node(&upsert(NodeKind::File, "/gone"), 0).unwrap();
        store
            .append_episode(1, &Actor::Human, Action::Open, Some(id), None, &serde_json::json!({}))
            .unwrap();

        store
            .conn()
            .execute("DELETE FROM nodes WHERE id = ?1", [id.0])
            .unwrap();

        assert_eq!(store.recent_episodes(10).unwrap().len(), 1);
    }

    #[test]
    fn stats_count_what_is_there() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_node(&upsert(NodeKind::File, "/a"), 0).unwrap();
        store.upsert_node(&upsert(NodeKind::File, "/b"), 0).unwrap();
        store.upsert_node(&upsert(NodeKind::Dir, "/d"), 0).unwrap();
        store
            .append_episode(1, &Actor::System, Action::Create, None, None, &serde_json::json!({}))
            .unwrap();

        let stats = store.stats().unwrap();
        assert_eq!(stats.files, 2);
        assert_eq!(stats.dirs, 1);
        assert_eq!(stats.episodes, 1);
        assert_eq!(stats.chunks, 0);
    }

    #[test]
    fn nodes_under_returns_a_subtree_and_nothing_else() {
        let store = store_with(&[
            "/home/user/proj",
            "/home/user/proj/src/main.rs",
            "/home/user/project-other/file.rs",
            "/home/user/elsewhere.txt",
        ]);
        let under: Vec<String> = store
            .nodes_under(Path::new("/home/user/proj"))
            .unwrap()
            .into_iter()
            .map(|n| n.path.display().to_string())
            .collect();

        assert_eq!(under, vec!["/home/user/proj", "/home/user/proj/src/main.rs"]);
        assert!(
            !under.iter().any(|p| p.contains("project-other")),
            "a sibling sharing a name prefix must not be swept in"
        );
    }

    #[test]
    fn renaming_a_file_keeps_its_node_id() {
        // The node id is what edges, chunks and embeddings point at. Losing it on a rename
        // would sever all of them and force a re-embed.
        let store = store_with(&["/a/old.txt"]);
        let before = store.node_by_path(Path::new("/a/old.txt")).unwrap().unwrap();

        assert_eq!(store.rename_node(Path::new("/a/old.txt"), Path::new("/a/new.txt")).unwrap(), 1);

        let after = store.node_by_path(Path::new("/a/new.txt")).unwrap().unwrap();
        assert_eq!(before.id, after.id, "a rename must preserve identity");
        assert!(store.node_by_path(Path::new("/a/old.txt")).unwrap().is_none());
    }

    #[test]
    fn renaming_a_directory_carries_its_descendants() {
        let store = store_with(&["/a/old", "/a/old/one.txt", "/a/old/deep/two.txt"]);
        let moved = store.rename_node(Path::new("/a/old"), Path::new("/a/new")).unwrap();
        assert_eq!(moved, 3);

        let paths = store.all_paths().unwrap();
        assert_eq!(paths, vec!["/a/new", "/a/new/deep/two.txt", "/a/new/one.txt"]);
    }

    #[test]
    fn renaming_over_an_existing_path_replaces_it() {
        // `mv a b` where b exists is legal and common; without clearing the destination first,
        // the unique index on `path` would reject the rename.
        let store = store_with(&["/a/source.txt", "/a/target.txt"]);
        store
            .rename_node(Path::new("/a/source.txt"), Path::new("/a/target.txt"))
            .unwrap();

        assert_eq!(store.all_paths().unwrap(), vec!["/a/target.txt"]);
    }

    #[test]
    fn removing_a_directory_spares_its_neighbours() {
        let store = store_with(&[
            "/a/my_dir/x.md",
            "/a/my-dir/x.md",
            "/a/my_dir2/x.md",
            "/a/my_dir.md",
        ]);
        assert_eq!(store.remove_path(Path::new("/a/my_dir")).unwrap(), 1);
        for path in ["/a/my-dir/x.md", "/a/my_dir2/x.md", "/a/my_dir.md"] {
            assert!(store.node_by_path(Path::new(path)).unwrap().is_some(), "{path} is gone");
        }
    }

    #[test]
    fn a_busy_database_is_asked_again_and_a_broken_one_is_not() {
        let busy = || {
            let code = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
            StoreError::from(rusqlite::Error::SqliteFailure(code, None))
        };
        let mut calls = 0;
        let result = patiently(|| {
            calls += 1;
            if calls < 3 { Err(busy()) } else { Ok(calls) }
        });
        assert_eq!(result.unwrap(), 3);

        let mut calls = 0;
        let result: Result<()> = patiently(|| {
            calls += 1;
            Err(StoreError::corrupt("broken"))
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);

        assert!(patiently(|| Err::<(), _>(busy())).unwrap_err().is_busy(), "it gives up in the end");
    }

    #[test]
    fn a_removal_in_many_steps_removes_everything_once() {
        // A slice of zero is one transaction per file. Every chunk is noted for the vector index.
        let store = Store::open_in_memory().unwrap();
        for i in 0..4 {
            chunked(&store, &format!("/big/{i}.md"), &format!("alpha {i}"));
        }
        chunked(&store, "/bigger/stays.md", "beta");
        let files = store.files_under(Path::new("/big")).unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(store.remove_files(&files, std::time::Duration::ZERO).unwrap(), 4);
        assert_eq!(store.dead_chunks(10).unwrap().len(), 4);
        assert!(store.nodes_under(Path::new("/big")).unwrap().is_empty());
        assert_eq!(store.all_paths().unwrap(), vec!["/bigger/stays.md"]);
    }

    #[test]
    fn the_files_of_a_directory_are_found_by_path() {
        // By `kind` it would read every file in the index, for every directory removed.
        let store = Store::open_in_memory().unwrap();
        let conn = store.conn();
        let plan: String = conn
            .query_row(&format!("EXPLAIN QUERY PLAN {FILES_BELOW}"), ["/a"], |r| r.get(3))
            .unwrap();
        assert!(plan.contains("path>? AND path<?"), "{plan}");
    }

    #[test]
    fn removing_a_path_takes_its_subtree_but_leaves_history() {
        let store = store_with(&["/a/dir", "/a/dir/file.txt", "/a/keep.txt"]);
        let node = store.node_by_path(Path::new("/a/dir/file.txt")).unwrap().unwrap();
        store
            .append_episode(1, &Actor::Human, Action::Open, Some(node.id), None, &serde_json::json!({}))
            .unwrap();

        assert_eq!(store.remove_path(Path::new("/a/dir")).unwrap(), 2);
        assert_eq!(store.all_paths().unwrap(), vec!["/a/keep.txt"]);
        assert_eq!(
            store.recent_episodes(10).unwrap().len(),
            1,
            "removing a node must not erase what happened to it"
        );
    }

    #[test]
    fn a_node_can_be_found_by_its_kernel_identity() {
        let store = Store::open_in_memory().unwrap();
        let mut u = upsert(NodeKind::File, "/a/file.txt");
        u.dev = 42;
        u.inode = 1234;
        let id = store.upsert_node(&u, 0).unwrap();

        assert_eq!(store.node_by_identity(42, 1234).unwrap(), Some(id));
        assert_eq!(store.node_by_identity(42, 9999).unwrap(), None);
    }

    #[test]
    fn identity_lookup_ignores_the_unknown_inode() {
        // Zero is the placeholder for "we did not record one", and it would otherwise match
        // every node that was indexed without stat information.
        let store = store_with(&["/a/one.txt", "/a/two.txt"]);
        assert_eq!(store.node_by_identity(0, 0).unwrap(), None);
    }

    #[test]
    fn parents_can_be_linked() {
        let store = store_with(&["/a", "/a/b.txt"]);
        let parent = store.node_by_path(Path::new("/a")).unwrap().unwrap();
        let child = store.node_by_path(Path::new("/a/b.txt")).unwrap().unwrap();

        store.set_parent(child.id, Some(parent.id)).unwrap();

        let reread = store.node_by_id(child.id).unwrap().unwrap();
        assert_eq!(reread.parent_id, Some(parent.id));
    }

    fn zone(path: &str) -> Zone {
        Zone::derived(path, cortex_core::zones::name_for(Path::new(path)), None)
    }

    #[test]
    fn a_zone_round_trips() {
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_zone(&zone("/home/user/Projects")).unwrap();

        let zones = store.zones().unwrap();
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].id, Some(id));
        assert_eq!(zones[0].name, "Projects");
        assert_eq!(zones[0].color_hue, cortex_core::zones::hue_for(Path::new("/home/user/Projects")));
        assert!(!zones[0].user_override);
    }

    #[test]
    fn re_registering_a_zone_updates_rather_than_duplicates() {
        let store = Store::open_in_memory().unwrap();
        let first = store.upsert_zone(&zone("/home/user/Projects")).unwrap();

        let mut renamed = zone("/home/user/Projects");
        renamed.name = "Work".into();
        let second = store.upsert_zone(&renamed).unwrap();

        assert_eq!(first, second);
        assert_eq!(store.zones().unwrap()[0].name, "Work");
    }

    #[test]
    fn a_hand_picked_colour_survives_regeneration() {
        // Silently repainting a deliberate choice makes the setting look broken, which is worse
        // than not offering it.
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        store.set_zone_color(id, 200).unwrap();

        store.upsert_zone(&zone("/home/user/Projects")).unwrap();

        let stored = &store.zones().unwrap()[0];
        assert_eq!(stored.color_hue, 200, "a user override must not be regenerated away");
        assert!(stored.user_override);
    }

    #[test]
    fn nodes_are_assigned_to_the_deepest_containing_zone() {
        let store = store_with(&[
            "/home/user/notes.md",
            "/home/user/Projects/readme.md",
            "/home/user/Projects/aurora/src/main.rs",
        ]);
        let home = store.upsert_zone(&zone("/home/user")).unwrap();
        let projects = store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        let aurora = store.upsert_zone(&zone("/home/user/Projects/aurora")).unwrap();

        assert_eq!(store.assign_zones().unwrap(), 3);

        let zone_of = |p: &str| store.node_by_path(Path::new(p)).unwrap().unwrap().zone_id;
        assert_eq!(zone_of("/home/user/notes.md"), Some(home));
        assert_eq!(zone_of("/home/user/Projects/readme.md"), Some(projects));
        assert_eq!(zone_of("/home/user/Projects/aurora/src/main.rs"), Some(aurora));
    }

    #[test]
    fn an_incremental_insert_can_carry_its_own_zone() {
        // The incremental path knows the zone from its cached list, so a newly created file is
        // coloured immediately rather than staying blank until the next reconcile.
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_zone(&zone("/home/user/Pictures")).unwrap();

        let mut u = upsert(NodeKind::File, "/home/user/Pictures/new.jpg");
        u.zone_id = Some(id);
        store.upsert_node(&u, 0).unwrap();

        let node = store.node_by_path(Path::new("/home/user/Pictures/new.jpg")).unwrap().unwrap();
        assert_eq!(node.zone_id, Some(id));
    }

    #[test]
    fn a_metadata_refresh_without_a_zone_keeps_the_existing_one() {
        // A bulk pass passes no zone. Treating that as "no zone" would blank every assignment
        // the moment a file's size changed.
        let store = Store::open_in_memory().unwrap();
        let id = store.upsert_zone(&zone("/home/user/Pictures")).unwrap();

        let mut u = upsert(NodeKind::File, "/home/user/Pictures/new.jpg");
        u.zone_id = Some(id);
        store.upsert_node(&u, 0).unwrap();

        u.zone_id = None;
        u.size = 4096;
        store.upsert_node(&u, 1).unwrap();

        let node = store.node_by_path(Path::new("/home/user/Pictures/new.jpg")).unwrap().unwrap();
        assert_eq!(node.zone_id, Some(id), "an unopinionated update must not clear the zone");
        assert_eq!(node.size, 4096);
    }

    #[test]
    fn a_node_outside_every_zone_has_no_zone() {
        let store = store_with(&["/srv/elsewhere/file.txt"]);
        store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        store.assign_zones().unwrap();

        let node = store.node_by_path(Path::new("/srv/elsewhere/file.txt")).unwrap().unwrap();
        assert_eq!(node.zone_id, None);
    }

    #[test]
    fn reassigning_clears_a_stale_zone() {
        // A node that has left every zone must lose its colour, not keep the old one.
        let store = store_with(&["/home/user/Projects/file.txt"]);
        let id = store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        store.assign_zones().unwrap();
        assert!(store.node_by_path(Path::new("/home/user/Projects/file.txt")).unwrap().unwrap().zone_id.is_some());

        store.prune_zones(&[]).unwrap();
        store.assign_zones().unwrap();

        let node = store.node_by_path(Path::new("/home/user/Projects/file.txt")).unwrap().unwrap();
        assert_eq!(node.zone_id, None);
        let _ = id;
    }

    #[test]
    fn pruning_keeps_what_it_is_told_to() {
        let store = Store::open_in_memory().unwrap();
        store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        store.upsert_zone(&zone("/home/user/Documents")).unwrap();

        let removed = store.prune_zones(&[PathBuf::from("/home/user/Projects")]).unwrap();

        assert_eq!(removed, 1);
        assert_eq!(store.zones().unwrap().len(), 1);
        assert_eq!(store.zones().unwrap()[0].root_path, PathBuf::from("/home/user/Projects"));
    }

    #[test]
    fn deleting_a_zone_does_not_delete_its_nodes() {
        let store = store_with(&["/home/user/Projects/file.txt"]);
        store.upsert_zone(&zone("/home/user/Projects")).unwrap();
        store.assign_zones().unwrap();

        store.prune_zones(&[]).unwrap();

        assert_eq!(store.all_paths().unwrap(), vec!["/home/user/Projects/file.txt"]);
    }

    #[test]
    fn parents_are_linked_across_the_whole_tree() {
        let store = store_with(&[
            "/home/user",
            "/home/user/Projects",
            "/home/user/Projects/aurora",
            "/home/user/Projects/aurora/main.rs",
        ]);

        assert!(store.link_parents().unwrap() > 0);

        let node = |p: &str| store.node_by_path(Path::new(p)).unwrap().unwrap();
        let user = node("/home/user");
        let projects = node("/home/user/Projects");
        let aurora = node("/home/user/Projects/aurora");
        let main = node("/home/user/Projects/aurora/main.rs");

        assert_eq!(main.parent_id, Some(aurora.id));
        assert_eq!(aurora.parent_id, Some(projects.id));
        assert_eq!(projects.parent_id, Some(user.id));
        assert_eq!(user.parent_id, None, "the topmost indexed node has no indexed parent");
    }

    #[test]
    fn linking_parents_is_idempotent_and_quiet_when_nothing_changed() {
        let store = store_with(&["/a", "/a/b", "/a/b/c.txt"]);
        assert!(store.link_parents().unwrap() > 0);
        assert_eq!(
            store.link_parents().unwrap(),
            0,
            "a steady-state index must produce no writes"
        );
    }

    #[test]
    fn a_gap_in_the_tree_leaves_the_parent_unset_rather_than_guessing() {
        // The intermediate directory is not indexed, so there is nothing correct to point at.
        let store = store_with(&["/a", "/a/b/c.txt"]);
        store.link_parents().unwrap();

        let child = store.node_by_path(Path::new("/a/b/c.txt")).unwrap().unwrap();
        assert_eq!(child.parent_id, None);
    }

    #[test]
    fn no_node_is_ever_its_own_parent() {
        let store = store_with(&["/"]);
        store.link_parents().unwrap();
        let root = store.node_by_path(Path::new("/")).unwrap().unwrap();
        assert_ne!(root.parent_id, Some(root.id));
    }

    #[test]
    fn meta_values_round_trip_and_absent_keys_are_none() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.meta_get("nothing").unwrap(), None);

        store.meta_set("marker", "one").unwrap();
        assert_eq!(store.meta_get("marker").unwrap().as_deref(), Some("one"));
        store.meta_set("marker", "two").unwrap();
        assert_eq!(store.meta_get("marker").unwrap().as_deref(), Some("two"));

        // The lamport clock lives in the same table and must not be disturbed by any of this.
        assert_eq!(store.meta_get("lamport").unwrap().as_deref(), Some("0"));
    }

    #[test]
    fn a_non_utf8_path_is_refused_with_a_clear_error() {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let store = Store::open_in_memory().unwrap();
            let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/\xff\xfe"));
            let mut u = upsert(NodeKind::File, "/placeholder");
            u.path = bad;

            let err = store.upsert_node(&u, 0).unwrap_err();
            assert!(
                matches!(err, StoreError::Corrupt(ref m) if m.contains("UTF-8")),
                "expected a clear corruption error, got {err:?}"
            );
        }
    }
}
