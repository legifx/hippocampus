//! The approximate-nearest-neighbour index.
//!
//! usearch holds an HNSW graph over `f16` vectors keyed by chunk id. It is **derived data and
//! nothing else**: every vector in it is also in the `embeddings` table at full precision, so
//! deleting the file and restarting rebuilds it without running the model — which is an
//! explicit Definition-of-Done item for M2 and the reason the table stores `f32`.
//!
//! ## Why `f16`
//!
//! Halving the index halves the page cache it occupies, and cosine similarity over unit vectors
//! does not notice: the quantisation error is far below the distance between a relevant result
//! and an irrelevant one. Precision that matters for anything else is still in the table.
//!
//! ## Two layers: a mapped base and a small writable delta
//!
//! The **base** is the file, opened with `view` — memory-mapped, read-only. Its pages are
//! file-backed: resident only once touched, and the kernel can drop them under pressure instead
//! of pushing the daemon into swap. It is never written to while the daemon runs.
//!
//! A mapped graph cannot take an insert, so writes go to the **delta**, a second graph on the
//! heap that holds only what changed since the base was written. A key that is removed, or
//! replaced by a newer vector in the delta, is **hidden** in the base. A search asks both and
//! merges.
//!
//! It used to be one graph that was loaded onto the heap by its first write and mapped again
//! once the corpus was embedded. The second half happened at most once per process, so the first
//! edited file after that kept the whole index on the heap for good: 1.6 million vectors, a
//! 1.4 GiB file, on a machine whose budget for the entire daemon is 250 MB (D137).
//!
//! [`VectorIndex::save`] writes the delta and is cheap. [`VectorIndex::fold`] merges it into a
//! new base file, which does need the whole graph on the heap for a moment, so it happens when
//! the delta has grown past a share of the base rather than after every edit.
//!
//! ## Locking
//!
//! One thread writes (the embedding stage) and `writer` holds it to that. Searches take `layers`
//! for reading. A fold or a rebuild prepares its graph with only `writer` held, so searches go on
//! against the old layers until the new ones are swapped in.

use crate::error::{Result, StoreError};
use cortex_core::ids::ChunkId;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

/// Smallest capacity worth reserving, so a fresh index does not grow on every one of its first
/// few hundred inserts.
const MIN_CAPACITY: usize = 1024;

/// How many candidates a search keeps while it walks the graph.
///
/// The library's default is 64, which in practice meant the number of hits asked for, 200. Against
/// an exact search over 779 100 real vectors and 30 questions that found 80 % of the ten best, and
/// a file that was the best answer could be missing altogether. 1024 finds 95 % and still missed one
/// of the 30 best answers; this finds 98 % and all 30, in 4.6 ms instead of 0.7, of a budget of 40
/// (D137).
const SEARCH_DEPTH: usize = 2048;

/// The share of holes in the base file, as a divisor, past which it is rebuilt.
const HOLES_SHARE: usize = 3;

/// Changes the delta may hold before it is folded into the base, however small the base is.
/// About 40 MB of heap at 384 dimensions.
const FOLD_AT: usize = 32_768;

/// Above that, the share of the base the changes may reach: one sixteenth. A fold rewrites the
/// whole file, so a larger corpus has to collect more changes to make one worth it.
const FOLD_SHARE: usize = 16;

/// First bytes of the sidecar that describes the delta.
const SIDECAR_MAGIC: &[u8; 8] = b"HCDELTA1";

/// One approximate match.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub chunk_id: ChunkId,
    /// Cosine similarity, higher is better.
    ///
    /// usearch reports a *distance* for the cosine metric; it is converted here, once, for the
    /// same reason BM25's sign is flipped in exactly one place.
    pub similarity: f32,
}

/// How the index differs from the ids it should hold.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drift {
    /// Expected, and not in the index.
    pub missing: Vec<ChunkId>,
    /// In the index, and not expected.
    pub orphans: Vec<ChunkId>,
    /// Vectors the index counts that no id up to the ceiling accounts for. Only a rebuild can
    /// get rid of these.
    pub unaccounted: usize,
}

impl Drift {
    pub fn is_none(&self) -> bool {
        self.missing.is_empty() && self.orphans.is_empty() && self.unaccounted == 0
    }
}

struct Layers {
    base: Index,
    /// True while `base` is a mapping of the file; false when there is no file yet.
    mapped: bool,
    /// Keys that are in `base` and must not be found there. Always a subset of its keys.
    hidden: HashSet<u64>,
    delta: Index,
    /// The keys of `delta`. usearch cannot list them, and folding has to.
    delta_keys: HashSet<u64>,
}

impl Layers {
    fn empty(dim: usize) -> Result<Self> {
        Ok(Self {
            base: new_index(dim)?,
            mapped: false,
            hidden: HashSet::new(),
            delta: new_index(dim)?,
            delta_keys: HashSet::new(),
        })
    }

    fn in_base(&self, key: u64) -> bool {
        self.base.contains(key) && !self.hidden.contains(&key)
    }

    fn contains(&self, key: u64) -> bool {
        self.delta_keys.contains(&key) || self.in_base(key)
    }

    fn len(&self) -> usize {
        self.base.size() - self.hidden.len() + self.delta_keys.len()
    }
}

#[derive(Default)]
struct Writer {
    /// Whether the layers hold something the files do not.
    dirty: bool,
    /// Names the delta file the sidecar points at.
    generation: u64,
}

pub struct VectorIndex {
    layers: RwLock<Layers>,
    writer: Mutex<Writer>,
    path: PathBuf,
    dim: usize,
}

impl VectorIndex {
    /// Open the index at `path`, or start an empty one.
    ///
    /// A file that does not match the expected dimensions is discarded rather than repaired: it
    /// belongs to a different model, and every vector it holds is in the table anyway.
    pub fn open(path: &Path, dim: usize) -> Result<Self> {
        let mut layers = Layers::empty(dim)?;
        let mut writer = Writer::default();

        // What an interrupted write left behind. Nothing refers to it.
        let _ = std::fs::remove_file(temporary_for(path));

        if let Some(base) = map_base(path, dim)? {
            layers.base = base;
            layers.mapped = true;
        }
        if let Some(sidecar) = Sidecar::read(&sidecar_for(path), dim) {
            writer.generation = sidecar.generation;
            sidecar.apply(path, dim, &mut layers)?;
        }

        if layers.mapped || !layers.delta_keys.is_empty() {
            tracing::info!(
                vectors = layers.len(),
                delta = layers.delta_keys.len(),
                path = %path.display(),
                "vector index mapped"
            );
        }
        Ok(Self {
            layers: RwLock::new(layers),
            writer: Mutex::new(writer),
            path: path.to_path_buf(),
            dim,
        })
    }

    /// Whether the bulk of the index is a mapping rather than heap.
    pub fn is_mapped(&self) -> bool {
        self.layers.read().unwrap().mapped
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.layers.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, chunk: ChunkId) -> bool {
        self.layers.read().unwrap().contains(chunk.0 as u64)
    }

    /// Changes waiting in the delta: vectors added, and base entries hidden.
    pub fn pending(&self) -> usize {
        let layers = self.layers.read().unwrap();
        layers.delta_keys.len() + layers.hidden.len()
    }

    pub fn add(&self, chunk: ChunkId, vector: &[f32]) -> Result<()> {
        self.add_many(std::iter::once((chunk, vector)))
    }

    /// Add many vectors, growing capacity once rather than per insert.
    ///
    /// Adding a key that is already there replaces it. "Here is the vector for this chunk" has to
    /// be idempotent: a re-embedding pass, a model that was re-run, or an index file left over
    /// from an earlier run all produce exactly this, and none of them is a failure.
    pub fn add_many<'a>(
        &self,
        vectors: impl IntoIterator<Item = (ChunkId, &'a [f32])>,
    ) -> Result<()> {
        let vectors: Vec<(ChunkId, &[f32])> = vectors.into_iter().collect();
        if vectors.is_empty() {
            return Ok(());
        }
        for (_, vector) in &vectors {
            self.check_dim(vector)?;
        }

        let mut writer = self.writer.lock().unwrap();
        writer.dirty = true;
        let mut layers = self.layers.write().unwrap();
        reserve_for(&layers.delta, vectors.len())?;
        for (chunk, vector) in vectors {
            // usearch keys are u64 and chunk ids are positive by construction, so this is a
            // reinterpretation rather than a conversion that could collide.
            let key = chunk.0 as u64;
            if layers.delta_keys.remove(&key) {
                // usearch refuses a duplicate key outright rather than replacing it.
                layers.delta.remove(key).map_err(vector_error)?;
            }
            layers.delta.add(key, vector).map_err(vector_error)?;
            layers.delta_keys.insert(key);
            if layers.base.contains(key) {
                layers.hidden.insert(key);
            }
        }
        Ok(())
    }

    pub fn remove(&self, chunk: ChunkId) -> Result<()> {
        self.remove_many(std::iter::once(chunk)).map(|_| ())
    }

    /// Remove several keys under one lock. A key the index does not hold is not an error: the
    /// caller is clearing a note about chunks that *may* still be in here, and most of the
    /// time — after a rebuild, or for a chunk that was never embedded — they are not.
    pub fn remove_many(&self, chunks: impl IntoIterator<Item = ChunkId>) -> Result<usize> {
        let mut writer = self.writer.lock().unwrap();
        let mut layers = self.layers.write().unwrap();
        let mut removed = 0;
        for chunk in chunks {
            let key = chunk.0 as u64;
            let in_delta = layers.delta_keys.remove(&key);
            if in_delta {
                layers.delta.remove(key).map_err(vector_error)?;
            }
            let in_base = layers.base.contains(key) && layers.hidden.insert(key);
            if in_delta || in_base {
                removed += 1;
            }
        }
        writer.dirty |= removed > 0;
        Ok(removed)
    }

    pub fn search(&self, vector: &[f32], limit: usize) -> Result<Vec<VectorHit>> {
        self.check_dim(vector)?;
        let layers = self.layers.read().unwrap();

        let mut hits = Vec::new();
        if layers.base.size() > layers.hidden.len() {
            let matches = if layers.hidden.is_empty() {
                layers.base.search(vector, limit)
            } else {
                layers
                    .base
                    .filtered_search(vector, limit, |key| !layers.hidden.contains(&key))
            };
            collect_hits(matches.map_err(vector_error)?, &mut hits);
        }
        if !layers.delta_keys.is_empty() {
            collect_hits(layers.delta.search(vector, limit).map_err(vector_error)?, &mut hits);
            hits.sort_by(|a, b| b.similarity.total_cmp(&a.similarity));
            hits.truncate(limit);
        }
        Ok(hits)
    }

    /// Compare the index with the ids it should hold. `expected` must be sorted.
    ///
    /// usearch cannot list its keys, so orphans are found by asking about every id up to
    /// `ceiling`, and only when the count says there are any.
    pub fn drift(&self, expected: &[ChunkId], ceiling: i64) -> Drift {
        debug_assert!(expected.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let layers = self.layers.read().unwrap();
        let missing: Vec<ChunkId> = expected
            .iter()
            .copied()
            .filter(|chunk| !layers.contains(chunk.0 as u64))
            .collect();

        let surplus = layers.len() - (expected.len() - missing.len());
        let mut orphans = Vec::new();
        if surplus > 0 {
            let last = expected.last().map_or(0, |chunk| chunk.0).max(ceiling);
            let mut wanted = expected.iter().map(|chunk| chunk.0).peekable();
            for id in 1..=last {
                if wanted.next_if_eq(&id).is_some() {
                    continue;
                }
                if layers.contains(id as u64) {
                    orphans.push(ChunkId(id));
                    if orphans.len() == surplus {
                        break;
                    }
                }
            }
        }
        let unaccounted = surplus - orphans.len();
        Drift { missing, orphans, unaccounted }
    }

    /// Make what is in memory durable.
    ///
    /// Writes the delta, which is small, and not the base, which is not: a shutdown that had to
    /// write 1.4 GiB was cut off a quarter of the way through (D137).
    pub fn save(&self) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        if !writer.dirty {
            return Ok(());
        }
        if !self.is_mapped() {
            // There is no base yet, so the delta is the index. Give it its file.
            return self.fold_locked(&mut writer);
        }

        let layers = self.layers.read().unwrap();
        let previous = delta_for(&self.path, writer.generation);
        let generation = writer.generation + 1;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !layers.delta_keys.is_empty() {
            write_index(&layers.delta, &delta_for(&self.path, generation))?;
        }
        // The sidecar names the delta file, so replacing it is what commits both: until the
        // rename the old pair is intact, after it the new one is.
        Sidecar {
            generation,
            hidden: layers.hidden.iter().copied().collect(),
            delta: layers.delta_keys.iter().copied().collect(),
        }
        .write(&sidecar_for(&self.path), self.dim)?;
        writer.generation = generation;
        writer.dirty = false;
        let _ = std::fs::remove_file(previous);
        Ok(())
    }

    /// Whether enough has changed for a new base file to be worth writing.
    pub fn wants_folding(&self) -> bool {
        let layers = self.layers.read().unwrap();
        layers.delta_keys.len() + layers.hidden.len() > FOLD_AT.max(layers.base.size() / FOLD_SHARE)
    }

    /// Whether a third of the base file is room for vectors that are gone. A fold keeps those holes,
    /// and loads them to the heap to do so; only [`Self::rebuild`] makes the file smaller.
    pub fn wants_rebuilding(&self) -> bool {
        let layers = self.layers.read().unwrap();
        // The capacity of a mapped index is the slots in its file, taken or not.
        let slots = layers.base.capacity();
        let taken = layers.base.size() - layers.hidden.len();
        layers.mapped && slots - taken.min(slots) > slots / HOLES_SHARE
    }

    /// Merge the delta into a new base file and map that.
    ///
    /// Holds the whole graph on the heap while it works, and gives it back at the end.
    pub fn fold(&self) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        self.fold_locked(&mut writer)
    }

    fn fold_locked(&self, writer: &mut Writer) -> Result<()> {
        let fresh = new_index(self.dim)?;
        {
            let layers = self.layers.read().unwrap();
            if layers.mapped {
                fresh.load(&self.path.to_string_lossy()).map_err(vector_error)?;
            }
            for key in &layers.hidden {
                fresh.remove(*key).map_err(vector_error)?;
            }
            // Capacity counts slots, including the ones just freed; the size does not.
            fresh
                .reserve(fresh.capacity().max(fresh.size()) + layers.delta_keys.len())
                .map_err(vector_error)?;
            let mut vector = vec![0f32; self.dim];
            for key in &layers.delta_keys {
                layers.delta.get(*key, &mut vector).map_err(vector_error)?;
                fresh.add(*key, &vector).map_err(vector_error)?;
            }
        }
        self.install(fresh, writer)
    }

    /// Replace everything with what `fill` hands over, about `expected` vectors.
    ///
    /// The old index keeps answering until the new one is complete; if `fill` fails, it stays.
    pub fn rebuild(
        &self,
        expected: usize,
        fill: impl FnOnce(&mut dyn FnMut(ChunkId, &[f32]) -> Result<()>) -> Result<()>,
    ) -> Result<usize> {
        let mut writer = self.writer.lock().unwrap();
        let fresh = new_index(self.dim)?;
        fresh.reserve(expected.max(MIN_CAPACITY)).map_err(vector_error)?;
        fill(&mut |chunk, vector| {
            self.check_dim(vector)?;
            reserve_for(&fresh, 1)?;
            fresh.add(chunk.0 as u64, vector).map_err(vector_error)
        })?;
        let vectors = fresh.size();
        self.install(fresh, &mut writer)?;
        Ok(vectors)
    }

    /// Write `fresh` as the base file, map it, and drop the delta it already contains.
    fn install(&self, fresh: Index, writer: &mut Writer) -> Result<()> {
        if fresh.size() == 0 {
            return self.clear_locked(writer);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_index(&fresh, &self.path)?;
        // Off the heap before the file is mapped, so the two are never held together.
        drop(fresh);

        let mut layers = Layers::empty(self.dim)?;
        layers.base = map_base(&self.path, self.dim)?.ok_or_else(|| {
            StoreError::corrupt("the vector index just written could not be mapped".to_string())
        })?;
        layers.mapped = true;
        *self.layers.write().unwrap() = layers;
        // A crash before this line leaves the old delta beside the new base. Opening that pair is
        // correct: the delta's keys hide the base's copies of the same vectors.
        self.discard_delta(writer);
        writer.dirty = false;
        Ok(())
    }

    fn discard_delta(&self, writer: &Writer) {
        let _ = std::fs::remove_file(sidecar_for(&self.path));
        let _ = std::fs::remove_file(delta_for(&self.path, writer.generation));
    }

    /// Throw everything away, the files included.
    pub fn clear(&self) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        self.clear_locked(&mut writer)
    }

    fn clear_locked(&self, writer: &mut Writer) -> Result<()> {
        *self.layers.write().unwrap() = Layers::empty(self.dim)?;
        self.discard_delta(writer);
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        writer.dirty = false;
        Ok(())
    }

    fn check_dim(&self, vector: &[f32]) -> Result<()> {
        if vector.len() == self.dim {
            return Ok(());
        }
        Err(StoreError::corrupt(format!(
            "vector has {} dimensions, index has {}",
            vector.len(),
            self.dim
        )))
    }
}

/// What the delta file cannot say about itself: which keys it holds, and which keys of the base
/// are no longer valid.
struct Sidecar {
    generation: u64,
    hidden: Vec<u64>,
    delta: Vec<u64>,
}

impl Sidecar {
    /// Magic, then `generation`, `dim` and the two counts, then the keys. All little-endian u64.
    fn write(&self, path: &Path, dim: usize) -> Result<()> {
        let mut bytes = Vec::with_capacity(40 + 8 * (self.hidden.len() + self.delta.len()));
        bytes.extend_from_slice(SIDECAR_MAGIC);
        let header = [
            self.generation,
            dim as u64,
            self.hidden.len() as u64,
            self.delta.len() as u64,
        ];
        for value in header.iter().chain(&self.hidden).chain(&self.delta) {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let temporary = temporary_for(path);
        std::fs::File::create(&temporary)?.write_all(&bytes)?;
        commit_file(&temporary, path)
    }

    /// `None` for a file that is absent, foreign or cut short. The delta is lost then and the
    /// reconcile finds what is missing; that is a repair, not a failure.
    fn read(path: &Path, dim: usize) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let words: Vec<u64> = bytes
            .strip_prefix(SIDECAR_MAGIC)?
            .chunks(8)
            .map(|word| Some(u64::from_le_bytes(word.try_into().ok()?)))
            .collect::<Option<_>>()?;
        let (header, keys) = words.split_at_checked(4)?;
        let (hidden, delta) = keys.split_at_checked(usize::try_from(header[2]).ok()?)?;
        if header[1] != dim as u64 || delta.len() as u64 != header[3] {
            tracing::warn!(path = %path.display(), "vector index delta is unusable; ignoring it");
            return None;
        }
        Some(Self {
            generation: header[0],
            hidden: hidden.to_vec(),
            delta: delta.to_vec(),
        })
    }

    fn apply(self, path: &Path, dim: usize, layers: &mut Layers) -> Result<()> {
        layers.hidden = self.hidden.into_iter().filter(|key| layers.base.contains(*key)).collect();
        if self.delta.is_empty() {
            return Ok(());
        }

        let file = delta_for(path, self.generation);
        let delta = new_index(dim)?;
        // The header first, for the reason given in `map_base`.
        let usable = Index::metadata(&file.to_string_lossy())
            .is_ok_and(|metadata| metadata.dimensions as usize == dim)
            && delta.load(&file.to_string_lossy()).is_ok()
            && delta.size() == self.delta.len()
            && self.delta.iter().all(|key| delta.contains(*key));
        // Hidden either way: the base's copy of a replaced vector is the outdated one, so losing
        // the delta has to leave a gap the reconcile can see rather than a wrong answer.
        for key in &self.delta {
            if layers.base.contains(*key) {
                layers.hidden.insert(*key);
            }
        }
        if usable {
            layers.delta = delta;
            layers.delta_keys = self.delta.into_iter().collect();
        } else {
            tracing::warn!(path = %file.display(), "vector index delta is unreadable; it will be refilled from the store");
        }
        Ok(())
    }
}

/// Map the base file, or `None` when there is nothing usable at `path`.
fn map_base(path: &Path, dim: usize) -> Result<Option<Index>> {
    if !path.exists() {
        return Ok(None);
    }
    // The header is read first, and it is not an optimisation. `view` maps the file and trusts
    // what it finds there: pointed at a truncated or foreign file it does not return an error, it
    // **segfaults**, which was discovered by the test that writes rubbish into the path. Reading
    // the metadata is a plain file read that fails cleanly, so nothing is mapped until the header
    // has been agreed with.
    match Index::metadata(&path.to_string_lossy()) {
        Ok(metadata) if metadata.dimensions as usize == dim => {}
        Ok(metadata) => {
            tracing::warn!(
                found = metadata.dimensions,
                expected = dim,
                "vector index belongs to another model; rebuilding from the store"
            );
            return Ok(None);
        }
        Err(e) => {
            // A corrupt cache is not a corrupt database. Say so and start again.
            tracing::warn!(error = %e, "vector index header is unreadable; rebuilding from the store");
            return Ok(None);
        }
    }
    let index = new_index(dim)?;
    if let Err(e) = index.view(&path.to_string_lossy()) {
        tracing::warn!(error = %e, "vector index could not be mapped; rebuilding from the store");
        return Ok(None);
    }
    Ok(Some(index))
}

/// Write an index through a temporary file and a rename, because a half-written index that still
/// looks loadable is worse than one that is obviously missing.
fn write_index(index: &Index, path: &Path) -> Result<()> {
    let temporary = temporary_for(path);
    index.save(&temporary.to_string_lossy()).map_err(vector_error)?;
    commit_file(&temporary, path)
}

fn commit_file(temporary: &Path, path: &Path) -> Result<()> {
    cortex_core::paths::restrict_file(temporary)?;
    std::fs::File::open(temporary)?.sync_all()?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn temporary_for(path: &Path) -> PathBuf {
    with_suffix(path, ".tmp")
}

fn sidecar_for(path: &Path) -> PathBuf {
    with_suffix(path, ".delta")
}

fn delta_for(path: &Path, generation: u64) -> PathBuf {
    with_suffix(path, &format!(".delta-{generation}"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Doubling, so a first index run does not pay for a reallocation per batch.
fn reserve_for(index: &Index, additional: usize) -> Result<()> {
    let needed = index.size() + additional;
    if needed > index.capacity() {
        let target = (index.capacity() * 2).max(needed).max(MIN_CAPACITY);
        index.reserve(target).map_err(vector_error)?;
    }
    Ok(())
}

fn collect_hits(matches: usearch::ffi::Matches, hits: &mut Vec<VectorHit>) {
    hits.extend(matches.keys.into_iter().zip(matches.distances).map(|(key, distance)| VectorHit {
        chunk_id: ChunkId(key as i64),
        similarity: 1.0 - distance,
    }));
}

fn new_index(dim: usize) -> Result<Index> {
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        // Zero means "use the library's default".
        connectivity: 0,
        expansion_add: 0,
        expansion_search: SEARCH_DEPTH,
        multi: false,
    };
    Index::new(&options).map_err(vector_error)
}

fn vector_error(e: impl std::fmt::Display) -> StoreError {
    StoreError::corrupt(format!("vector index: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(values: [f32; 4]) -> Vec<f32> {
        let norm = values.iter().map(|v| v * v).sum::<f32>().sqrt();
        values.iter().map(|v| v / norm).collect()
    }

    fn index() -> (tempfile::TempDir, VectorIndex) {
        let tmp = tempfile::tempdir().unwrap();
        let index = VectorIndex::open(&tmp.path().join("vectors.usearch"), 4).unwrap();
        (tmp, index)
    }

    #[test]
    fn holes_left_by_earlier_folds_are_counted() {
        // A fold forgets which keys it dropped, and the file keeps their room.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.usearch");
        let index = VectorIndex::open(&path, 4).unwrap();
        let vector = |i: i64| [1.0, i as f32, 0.5, 0.1];
        for i in 1..=1000 {
            index.add(ChunkId(i), &vector(i)).unwrap();
        }
        index.fold().unwrap();
        for i in 1..=200 {
            index.remove(ChunkId(i)).unwrap();
        }
        index.fold().unwrap();
        assert!(!index.wants_rebuilding(), "a fifth is not worth it");
        for i in 201..=400 {
            index.remove(ChunkId(i)).unwrap();
        }
        assert!(index.wants_rebuilding(), "the first two hundred were forgotten");
        index.fold().unwrap();
        drop(index);

        let index = VectorIndex::open(&path, 4).unwrap();
        assert!(index.wants_rebuilding(), "forgotten by the restart");
        let before = std::fs::metadata(&path).unwrap().len();
        index
            .rebuild(600, |sink| (401..=1000).try_for_each(|i| sink(ChunkId(i), &vector(i))))
            .unwrap();
        assert!(!index.wants_rebuilding());
        assert!(std::fs::metadata(&path).unwrap().len() < before * 2 / 3);
    }

    #[test]
    fn both_layers_search_at_the_measured_depth() {
        // `view` reads the file's own header, and a depth lost there would only show as worse
        // answers.
        let dir = tempfile::tempdir().unwrap();
        let index = VectorIndex::open(&dir.path().join("v.usearch"), 4).unwrap();
        index.add(ChunkId(1), &[1.0, 0.0, 0.0, 0.0]).unwrap();
        index.fold().unwrap();
        assert!(index.is_mapped());
        let layers = index.layers.read().unwrap();
        assert_eq!(layers.base.expansion_search(), SEARCH_DEPTH);
        assert_eq!(layers.delta.expansion_search(), SEARCH_DEPTH);
    }

    #[test]
    fn re_adding_a_key_does_not_grow_the_count() {
        // A chunk whose file changed is embedded again under the same id: remove, then add.
        // The count the reconcile compares against the table must not grow by one for every
        // such re-embedding, or the index "drifts" by exactly the number of files edited since
        // the last check and is rebuilt on every idle pass. (Seen live on 2026-09-06: expected
        // 49257, present 49258, a twelve-second rebuild every five minutes, for ever.)
        let tmp = tempfile::tempdir().unwrap();
        let index = VectorIndex::open(&tmp.path().join("vectors.usearch"), 4).unwrap();
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        index.add(ChunkId(2), &unit([0.0, 1.0, 0.0, 0.0])).unwrap();
        assert_eq!(index.len(), 2);
        index.add(ChunkId(1), &unit([0.0, 0.0, 1.0, 0.0])).unwrap();
        assert_eq!(index.len(), 2, "re-adding key 1 must replace it, not count twice");
        index.remove(ChunkId(2)).unwrap();
        assert_eq!(index.len(), 1, "a removed key is not counted");
    }

    #[test]
    fn a_removed_key_stays_uncounted_after_save_and_reopen() {
        // A tombstone that is not counted in memory but is counted
        // after a round trip through the file is the off-by-one the reconcile saw.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        {
            let index = VectorIndex::open(&path, 4).unwrap();
            index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
            index.add(ChunkId(2), &unit([0.0, 1.0, 0.0, 0.0])).unwrap();
            index.add(ChunkId(1), &unit([0.0, 0.0, 1.0, 0.0])).unwrap();
            index.remove(ChunkId(2)).unwrap();
            assert_eq!(index.len(), 1);
            index.save().unwrap();
        }
        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert_eq!(reopened.len(), 1, "the file must not resurrect the removed key in the count");
        reopened.add(ChunkId(3), &unit([0.0, 0.0, 0.0, 1.0])).unwrap();
        assert_eq!(reopened.len(), 2, "and not after another write either");
    }

    #[test]
    fn the_nearest_vector_comes_back_first() {
        let (_tmp, index) = index();
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        index.add(ChunkId(2), &unit([0.0, 1.0, 0.0, 0.0])).unwrap();
        index.add(ChunkId(3), &unit([0.9, 0.1, 0.0, 0.0])).unwrap();

        let hits = index.search(&unit([1.0, 0.05, 0.0, 0.0]), 3).unwrap();
        assert_eq!(hits[0].chunk_id, ChunkId(1));
        assert_eq!(hits[1].chunk_id, ChunkId(3));
        assert!(hits[0].similarity > hits[1].similarity);
        assert!(hits[2].similarity < hits[1].similarity);
    }

    #[test]
    fn similarity_is_reported_as_higher_is_better() {
        // usearch returns a distance. If this conversion is ever dropped, every vector ranking
        // inverts and nothing fails.
        let (_tmp, index) = index();
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        let hits = index.search(&unit([1.0, 0.0, 0.0, 0.0]), 1).unwrap();
        assert!(
            (hits[0].similarity - 1.0).abs() < 0.01,
            "an identical vector should have similarity 1, got {}",
            hits[0].similarity
        );
    }

    #[test]
    fn an_empty_index_answers_with_nothing_rather_than_failing() {
        let (_tmp, index) = index();
        assert!(index.search(&unit([1.0, 0.0, 0.0, 0.0]), 10).unwrap().is_empty());
        assert!(index.is_empty());
    }

    #[test]
    fn it_survives_a_save_and_a_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        {
            let index = VectorIndex::open(&path, 4).unwrap();
            index.add(ChunkId(7), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
            index.save().unwrap();
        }

        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert_eq!(reopened.len(), 1);
        let hits = reopened.search(&unit([1.0, 0.0, 0.0, 0.0]), 1).unwrap();
        assert_eq!(hits[0].chunk_id, ChunkId(7));
    }

    #[test]
    fn an_index_from_another_model_is_discarded_rather_than_misread() {
        // Changing the model changes the dimensions. Reading the old file as though it belonged
        // to the new model would return neighbours computed in a space that no longer exists.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        {
            let index = VectorIndex::open(&path, 4).unwrap();
            index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
            index.save().unwrap();
        }

        let other = VectorIndex::open(&path, 8).unwrap();
        assert_eq!(other.len(), 0, "the old index must not be adopted");
        assert_eq!(other.dim(), 8);
    }

    #[test]
    fn a_corrupt_file_is_a_rebuild_rather_than_a_crash() {
        // The index is a cache, so a bad one must cost a rebuild rather than a start. It very
        // nearly cost the process instead: `view` maps the file and trusts its header, and
        // pointing it at this fixture segfaulted rather than returning an error. The header is
        // now read with a plain file read first.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        std::fs::write(&path, b"this is not an hnsw graph").unwrap();

        let index = VectorIndex::open(&path, 4).unwrap();
        assert_eq!(index.len(), 0);
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn an_existing_index_is_mapped_rather_than_loaded() {
        // The whole reason for the mode: 1.6 million vectors are 1.4 GiB, and the daemon's entire
        // memory budget is 250 MB.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        {
            let index = VectorIndex::open(&path, 4).unwrap();
            index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
            assert!(!index.is_mapped(), "there is no file to map yet");
            index.save().unwrap();
        }

        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert!(reopened.is_mapped());
        assert_eq!(reopened.len(), 1);
        assert_eq!(
            reopened.search(&unit([1.0, 0.0, 0.0, 0.0]), 1).unwrap()[0].chunk_id,
            ChunkId(1)
        );
    }

    /// An index of `count` vectors that has been written and mapped, as after a start.
    fn mapped(path: &Path, count: i64) -> VectorIndex {
        let index = VectorIndex::open(path, 4).unwrap();
        for id in 1..=count {
            index.add(ChunkId(id), &spread(id)).unwrap();
        }
        index.save().unwrap();
        VectorIndex::open(path, 4).unwrap()
    }

    /// Distinct directions, so the nearest neighbour of `spread(n)` is `n`.
    fn spread(id: i64) -> Vec<f32> {
        let angle = id as f32 * 0.1;
        unit([angle.cos(), angle.sin(), 0.0, 0.0])
    }

    fn nearest(index: &VectorIndex, vector: &[f32]) -> ChunkId {
        index.search(vector, 1).unwrap()[0].chunk_id
    }

    #[test]
    fn writing_to_a_mapped_index_leaves_it_mapped() {
        // The point of the delta. One edited file used to put the whole index on the heap, where
        // it stayed until the daemon was restarted.
        let tmp = tempfile::tempdir().unwrap();
        let index = mapped(&tmp.path().join("vectors.usearch"), 10);
        assert!(index.is_mapped());

        index.add(ChunkId(11), &spread(11)).unwrap();
        index.remove(ChunkId(3)).unwrap();

        assert!(index.is_mapped(), "a write must not load the base");
        assert_eq!(index.len(), 10);
        assert_eq!(index.pending(), 2);
        assert_eq!(nearest(&index, &spread(11)), ChunkId(11), "found in the delta");
        assert_eq!(nearest(&index, &spread(5)), ChunkId(5), "found in the base");
        assert_ne!(nearest(&index, &spread(3)), ChunkId(3), "hidden in the base");
    }

    #[test]
    fn a_replaced_vector_is_found_at_its_new_place_only() {
        let tmp = tempfile::tempdir().unwrap();
        let index = mapped(&tmp.path().join("vectors.usearch"), 10);
        let elsewhere = unit([0.0, 0.0, 1.0, 0.0]);
        index.add(ChunkId(4), &elsewhere).unwrap();

        assert_eq!(index.len(), 10);
        assert_eq!(nearest(&index, &elsewhere), ChunkId(4));
        let hits = index.search(&spread(4), 10).unwrap();
        assert_eq!(hits.iter().filter(|h| h.chunk_id == ChunkId(4)).count(), 1);
        assert_ne!(hits[0].chunk_id, ChunkId(4), "the base's copy is outdated");
    }

    #[test]
    fn both_layers_are_merged_best_first() {
        let tmp = tempfile::tempdir().unwrap();
        let index = mapped(&tmp.path().join("vectors.usearch"), 10);
        for id in 11..=20 {
            index.add(ChunkId(id), &spread(id)).unwrap();
        }
        let hits = index.search(&spread(10), 5).unwrap();
        assert_eq!(hits.len(), 5);
        assert_eq!(hits[0].chunk_id, ChunkId(10));
        assert!(hits.windows(2).all(|pair| pair[0].similarity >= pair[1].similarity));
        assert!(hits.iter().any(|h| h.chunk_id.0 < 10) && hits.iter().any(|h| h.chunk_id.0 > 10));
    }

    #[test]
    fn saving_keeps_the_base_file_and_survives_a_reopen() {
        // A save happens at shutdown, with seconds to spare. It may cost the size of the changes,
        // never the size of the index.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        index.add(ChunkId(11), &spread(11)).unwrap();
        index.add(ChunkId(4), &unit([0.0, 0.0, 1.0, 0.0])).unwrap();
        index.remove(ChunkId(3)).unwrap();
        index.save().unwrap();
        index.remove(ChunkId(5)).unwrap();
        index.save().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);

        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert_eq!(reopened.len(), 9);
        assert!(!reopened.contains(ChunkId(3)) && !reopened.contains(ChunkId(5)));
        assert_eq!(nearest(&reopened, &spread(11)), ChunkId(11));
        assert_eq!(nearest(&reopened, &unit([0.0, 0.0, 1.0, 0.0])), ChunkId(4));
        // Base, sidecar, and one delta: the earlier generation is gone.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
    }

    #[test]
    fn folding_puts_the_changes_into_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        index.add(ChunkId(11), &spread(11)).unwrap();
        index.add(ChunkId(4), &unit([0.0, 0.0, 1.0, 0.0])).unwrap();
        index.remove(ChunkId(3)).unwrap();
        index.save().unwrap();
        index.fold().unwrap();

        for index in [index, VectorIndex::open(&path, 4).unwrap()] {
            assert!(index.is_mapped());
            assert_eq!(index.pending(), 0);
            assert_eq!(index.len(), 10);
            assert!(!index.contains(ChunkId(3)));
            assert_eq!(nearest(&index, &spread(11)), ChunkId(11));
            assert_eq!(nearest(&index, &unit([0.0, 0.0, 1.0, 0.0])), ChunkId(4));
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1, "only the base is left");
    }

    #[test]
    fn a_crash_between_the_new_base_and_the_old_delta_is_harmless() {
        // `install` renames the base first and deletes the delta second.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        index.add(ChunkId(11), &spread(11)).unwrap();
        index.remove(ChunkId(3)).unwrap();
        index.save().unwrap();
        let sidecar = std::fs::read(sidecar_for(&path)).unwrap();
        let delta = std::fs::read(delta_for(&path, 1)).unwrap();
        index.fold().unwrap();
        drop(index);
        std::fs::write(sidecar_for(&path), sidecar).unwrap();
        std::fs::write(delta_for(&path, 1), delta).unwrap();

        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert_eq!(reopened.len(), 10, "nothing is counted twice");
        let hits = reopened.search(&spread(11), 10).unwrap();
        assert_eq!(hits.iter().filter(|h| h.chunk_id == ChunkId(11)).count(), 1);
    }

    #[test]
    fn a_lost_delta_leaves_a_gap_and_not_an_outdated_vector() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        index.add(ChunkId(4), &unit([0.0, 0.0, 1.0, 0.0])).unwrap();
        index.save().unwrap();
        drop(index);
        std::fs::write(delta_for(&path, 1), b"cut short").unwrap();

        let reopened = VectorIndex::open(&path, 4).unwrap();
        assert!(!reopened.contains(ChunkId(4)));
        assert_eq!(reopened.len(), 9);
    }

    #[test]
    fn a_corrupt_sidecar_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        drop(mapped(&path, 10));
        for rubbish in [&b""[..], b"rubbish", b"HCDELTA1", b"HCDELTA1 and then not a multiple"] {
            std::fs::write(sidecar_for(&path), rubbish).unwrap();
            assert_eq!(VectorIndex::open(&path, 4).unwrap().len(), 10);
        }
    }

    #[test]
    fn drift_names_what_is_missing_and_what_is_left_over() {
        let tmp = tempfile::tempdir().unwrap();
        let index = mapped(&tmp.path().join("vectors.usearch"), 10);
        index.add(ChunkId(12), &spread(12)).unwrap();

        let ids = |ids: &[i64]| ids.iter().copied().map(ChunkId).collect::<Vec<_>>();
        assert!(index.drift(&ids(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12]), 12).is_none());
        let drift = index.drift(&ids(&[1, 2, 4, 5, 6, 7, 8, 9, 10, 11]), 12);
        assert_eq!(drift.missing, ids(&[11]));
        assert_eq!(drift.orphans, ids(&[3, 12]));
        assert_eq!(drift.unaccounted, 0);
        let drift = index.drift(&ids(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]), 10);
        assert_eq!(drift.unaccounted, 1, "id 12 lies above the ceiling");
    }

    #[test]
    fn a_rebuild_replaces_everything_and_a_failed_one_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        index.add(ChunkId(11), &spread(11)).unwrap();

        let failed = index.rebuild(1, |sink| {
            sink(ChunkId(50), &spread(50))?;
            Err(StoreError::corrupt("the store went away".to_string()))
        });
        assert!(failed.is_err());
        assert_eq!(index.len(), 11, "the old index stays in place");

        let vectors = index
            .rebuild(2, |sink| (20..2000).try_for_each(|id| sink(ChunkId(id), &spread(id))))
            .unwrap();
        assert_eq!(vectors, 1980);
        assert!(index.is_mapped());
        assert!(!index.contains(ChunkId(1)) && !index.contains(ChunkId(11)));
        assert_eq!(VectorIndex::open(&path, 4).unwrap().len(), 1980);
    }

    #[test]
    fn a_cleared_index_does_not_come_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("vectors.usearch");
        let index = mapped(&path, 10);
        index.add(ChunkId(11), &spread(11)).unwrap();
        index.save().unwrap();
        index.clear().unwrap();
        assert_eq!(index.len(), 0);
        assert_eq!(VectorIndex::open(&path, 4).unwrap().len(), 0);
    }

    #[test]
    fn a_removed_chunk_stops_being_a_neighbour() {
        let (_tmp, index) = index();
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        index.add(ChunkId(2), &unit([0.0, 1.0, 0.0, 0.0])).unwrap();
        index.remove(ChunkId(1)).unwrap();

        let hits = index.search(&unit([1.0, 0.0, 0.0, 0.0]), 5).unwrap();
        assert!(
            hits.iter().all(|h| h.chunk_id != ChunkId(1)),
            "a removed vector came back: {hits:?}"
        );
    }

    #[test]
    fn adding_the_same_chunk_twice_replaces_rather_than_failing() {
        // Found by the goldset runner against a leftover index file: usearch's wrapper refuses a
        // duplicate key outright. Re-embedding a chunk is an ordinary thing to do — after a model
        // change, or over an index that survived from an earlier run — and it must overwrite.
        let (_tmp, index) = index();
        index.add(ChunkId(1), &unit([1.0, 0.0, 0.0, 0.0])).unwrap();
        index.add(ChunkId(1), &unit([0.0, 1.0, 0.0, 0.0])).unwrap();

        assert_eq!(index.len(), 1, "the chunk must appear once, not twice");
        let hits = index.search(&unit([0.0, 1.0, 0.0, 0.0]), 1).unwrap();
        assert_eq!(hits[0].chunk_id, ChunkId(1));
        assert!(
            hits[0].similarity > 0.9,
            "the second vector must be the one that stuck, got {}",
            hits[0].similarity
        );
    }

    #[test]
    fn a_vector_of_the_wrong_size_is_refused_on_both_paths() {
        let (_tmp, index) = index();
        assert!(index.add(ChunkId(1), &[1.0, 0.0]).is_err());
        assert!(index.search(&[1.0, 0.0], 5).is_err());
    }

    #[test]
    fn capacity_grows_without_the_caller_thinking_about_it() {
        // The first thousand inserts of a first index run must not each trigger a reallocation,
        // and the thousand-and-first must not fail.
        let (_tmp, index) = index();
        let vectors: Vec<(ChunkId, Vec<f32>)> = (1..=2000)
            .map(|i| (ChunkId(i), unit([i as f32, 1.0, 0.0, 0.0])))
            .collect();
        index
            .add_many(vectors.iter().map(|(id, v)| (*id, v.as_slice())))
            .unwrap();
        assert_eq!(index.len(), 2000);
    }
}
