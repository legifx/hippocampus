//! The embedding stage: replay, more expensive still.
//!
//! ## Why this is not part of extraction
//!
//! Extraction has the chunk text in hand, so embedding there would save a file read. It is still
//! the wrong place, and the numbers say why: on the reference corpus, extracting 100 000 files
//! costs **26 seconds**, embedding the 122 137 chunks they produce costs **hours** on a CPU.
//! Sharing one loop would hold the cheap, high-value work behind the expensive one — lexical
//! search would arrive hours late instead of in half a minute.
//!
//! So the two are separate stages over the same queue discipline. Extraction drains first and
//! makes everything findable by word; embedding follows and makes it findable by meaning. The
//! price is re-reading each chunk from its file, which is a few hundred microseconds against
//! tens of milliseconds of inference — under one per cent of the cost of the thing it decouples.
//!
//! Re-reading is also not optional in general: a model that arrives *after* the content was
//! indexed has no other way to see it, and that is the normal case, because the model is a
//! deliberate download rather than part of the install.
//!
//! ## What it guarantees
//!
//! - A chunk whose text no longer matches its stored hash is skipped rather than embedded. The
//!   vector would describe text the index does not have.
//! - Vectors go into `embeddings` (authoritative, `f32`) and into the usearch index (derived,
//!   `f16`) in that order, so a crash between the two loses only a cache.
//! - Everything runs under the same duty cycle and kill switch as extraction.

use crate::activity::Activity;
use crate::ingest::IngestState;
use crate::semantics::{Loaded, Semantics};
use cortex_core::config::Config;
use cortex_core::ids::ChunkId;
use cortex_embed::Input;
use cortex_extract::snippet::{self, Location};
use cortex_ingest::throttle;
use cortex_store::embeddings::{ChunkToEmbed, EmbeddingWrite, ModelRef};
use cortex_store::{Store, StoreError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Chunks claimed from the queue at once. A multiple of the batch size, so a claim feeds several
/// inference calls without holding much text in memory.
const CLAIM: usize = 64;

/// How many memories to claim per pass.
///
/// Smaller than the file claim on purpose: memories arrive one at a time, from a human or an
/// agent that is waiting, and a large claim would only add latency to the first one.
const MEMORY_CLAIM: usize = 32;

/// While a backlog drains, the index gets its upkeep after this many embeddings or this much
/// time, whichever comes first. Time as well, because on a throttled machine four thousand
/// embeddings are hours, and the vectors of a deleted directory crowd the search until then.
const SAVE_EVERY: usize = 4096;
const UPKEEP_EVERY: Duration = Duration::from_secs(300);

/// How often the whole index is compared with the table. In between, a settled pass looks only at
/// chunks newer than the last one it saw, because the comparison reads every chunk there is.
const RECONCILE_EVERY: Duration = Duration::from_secs(1800);

const QUEUE_EMPTY_POLL: Duration = Duration::from_secs(2);
const MAX_QUEUE_POLL: Duration = Duration::from_secs(60);
const SLEEP_GRANULARITY: Duration = Duration::from_millis(250);
/// Dead chunk ids taken per round when clearing orphan vectors. Each round saves the delta, so it
/// is large enough that removing a big directory takes a handful of them.
const DEAD_CLAIM: usize = 65_536;

/// Vectors read back from the table at once when the index is repaired.
const REPAIR_CLAIM: usize = 1024;

#[derive(Debug, Default)]
pub struct EmbedStats {
    pub chunks_embedded: AtomicU64,
    /// Chunks whose text no longer matches the hash the index holds for them.
    pub chunks_stale: AtomicU64,
    pub failures: AtomicU64,
    pub busy_us: AtomicU64,
    /// Set once the backlog has drained at least once, so `cortex status` can distinguish
    /// "still working" from "nothing to do".
    pub caught_up: std::sync::atomic::AtomicBool,
}

pub struct Embedding {
    store: Arc<Store>,
    /// The model, if there is one *yet*. Consulted per pass rather than captured, because
    /// `cortex model fetch` can make one appear while this thread is already running.
    semantics: Arc<Semantics>,
    state: Arc<IngestState>,
    activity: Arc<Activity>,
    stats: Arc<EmbedStats>,
    config: Config,
}

/// What the last settled pass knew about the index, so that the next one can be cheap.
#[derive(Default)]
struct Settled {
    /// When index and table were last compared in full.
    compared_at: Option<Instant>,
    /// The highest chunk id that comparison or a later pass has seen.
    seen_to: i64,
    /// When the upkeep last ran.
    kept_at: Option<Instant>,
}

impl Settled {
    fn upkeep_is_due(&self) -> bool {
        self.kept_at.is_none_or(|at| at.elapsed() >= UPKEEP_EVERY)
    }
}

/// One pass's view of the model: the embedder, its index, and the identity both are stored
/// under. Bundled so a reload between two batches cannot write vectors from one model under the
/// name of another.
struct Session {
    loaded: Loaded,
    model: cortex_embed::ModelId,
}

impl Session {
    fn reference(&self) -> ModelRef<'_> {
        ModelRef {
            id: self.model.id.as_str(),
            version: self.model.version.as_str(),
            dim: self.model.dim,
        }
    }
}

impl Embedding {
    pub fn new(
        store: Arc<Store>,
        semantics: Arc<Semantics>,
        state: Arc<IngestState>,
        activity: Arc<Activity>,
        stats: Arc<EmbedStats>,
        config: Config,
    ) -> Self {
        Self {
            store,
            semantics,
            state,
            activity,
            stats,
            config,
        }
    }

    fn session(&self) -> Option<Session> {
        let loaded = self.semantics.get()?;
        let model = loaded.embedder.model();
        Some(Session { loaded, model })
    }

    pub fn run(self) {
        let mut idle_wait = QUEUE_EMPTY_POLL;
        let mut since_save = 0usize;
        let mut announced = false;
        // The chunk table as it was when the queue last came back empty. While it is unchanged
        // there is provably nothing to embed, and asking again costs a scan of every chunk.
        let mut settled_at: Option<(i64, i64)> = None;
        let mut seen_generation = 0u64;
        // Where the walk through the queue stands, and what this sweep has embedded so far (D131).
        let mut cursor = 0i64;
        let mut sweep_embedded = 0usize;
        let mut settled = Settled::default();

        while !self.state.stop_requested() {
            // Not only when settled: the cross-encoder is used by searches, not by this stage, so
            // a long backlog is no reason to keep it.
            self.semantics.release_reranker_if_idle();

            if self.state.is_paused() {
                // A pause is the longest idle there is.
                self.semantics.release_embedder_if_idle();
                self.sleep(QUEUE_EMPTY_POLL);
                continue;
            }

            // No model is a normal state, not an error: the download is a deliberate user
            // action. Wait quietly for one to appear rather than logging every few seconds.
            let Some(session) = self.session() else {
                announced = false;
                self.sleep(MAX_QUEUE_POLL);
                continue;
            };
            if !announced {
                announced = true;
                tracing::info!(
                    model = %session.model.id,
                    version = %session.model.version,
                    dim = session.model.dim,
                    backend = %session.loaded.embedder.backend(),
                    "embedding stage running"
                );
            }

            // Cheap first: two indexed aggregates. Only when they differ from the last settled
            // state is the expensive queue query worth running.
            //
            // They are not sufficient on their own. A rebuild deletes every chunk and re-creates
            // it, and SQLite hands out the same row ids again — so the count and the highest id
            // come back identical while every vector in the table has just been dropped. That is
            // what the signal is for, and why it is a generation rather than a flag: extraction
            // and embedding both have to see it.
            let generation = self.state.work_generation();
            if generation != seen_generation {
                settled_at = None;
                settled = Settled::default();
                seen_generation = generation;
            }
            let watermark = self.store.chunk_watermark().ok();
            if settled_at.is_some() && watermark == settled_at {
                // The settled path is the one every idle pass takes — the branch below runs
                // once, when the queue first empties. So the release check belongs here or it
                // runs once, ten seconds after start, and never again. (Found on the first
                // deployment: no release after twenty idle minutes, and this was why.)
                self.semantics.release_embedder_if_idle();
                self.sleep(idle_wait);
                idle_wait = (idle_wait * 2).min(MAX_QUEUE_POLL);
                continue;
            }

            // Before the claim and not after it. With somebody at the machine one claim is minutes of
            // resting, and until then every search wades through the vectors of deleted chunks.
            if settled.upkeep_is_due() {
                self.settle(&session, &mut settled, watermark);
                since_save = 0;
            }

            let started = Instant::now();
            let batch = match self
                .store
                .chunks_without_embedding_after(session.reference(), cursor, CLAIM)
            {
                Ok(batch) => batch,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read the embedding queue");
                    self.sleep(QUEUE_EMPTY_POLL);
                    continue;
                }
            };

            // Memories are few and their queue is cheap to check, so it is checked on every
            // pass rather than only when the file queue is empty: a memory written during a
            // long first index run would otherwise wait hours for its vector.
            let memories_embedded = self.embed_memories(&session);

            if batch.is_empty() && cursor > 0 {
                // The end of a sweep that did not start at the head. Chunks before the cursor may
                // have been re-derived meanwhile, so go round from the start before concluding
                // anything — unless this sweep embedded nothing at all: then every chunk it found
                // was unreadable, and nothing will change until extraction rewrites the table.
                // Settle on the watermark, as an empty queue does, instead of sweeping again.
                let fruitless = sweep_embedded == 0;
                cursor = 0;
                sweep_embedded = 0;
                if fruitless {
                    settled_at = watermark;
                    // The queue is not empty and never will be: one unreadable chunk is enough.
                    // The index needs its upkeep all the same. Without this, no vector was
                    // dropped and nothing was compared for days at a time (D137).
                    self.settle(&session, &mut settled, watermark);
                    self.sleep(idle_wait);
                    idle_wait = (idle_wait * 2).min(MAX_QUEUE_POLL);
                }
                continue;
            }

            if batch.is_empty() {
                // Nothing to embed and nothing asked for a query embedding for a while: put
                // the runtime down (D103). The index is file-backed and stays where it is.
                self.semantics.release_embedder_if_idle();
                if memories_embedded > 0 {
                    // There was work after all, so this pass is not the settled one.
                    self.save_index(&session);
                    continue;
                }
                settled_at = watermark;
                self.settle(&session, &mut settled, watermark);
                if !self.stats.caught_up.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        vectors = session.loaded.vectors.len(),
                        "embedding caught up with the corpus"
                    );
                }
                self.sleep(idle_wait);
                idle_wait = (idle_wait * 2).min(MAX_QUEUE_POLL);
                continue;
            }
            settled_at = None;
            if let Some(last) = batch.last() {
                cursor = last.chunk_id.0;
            }

            // A batch in hand: bring the model back if it was put down, blocking this thread
            // and nobody else. Inference on a released model would fail the whole claim.
            if let Err(e) = self.semantics.ensure_embedder_resident() {
                tracing::warn!(error = %e, "the embedding model is not available; retrying later");
                self.sleep(QUEUE_EMPTY_POLL);
                continue;
            }
            let embedded = self.run_batch(&session, batch, started);
            sweep_embedded += embedded;
            if embedded > 0 {
                idle_wait = QUEUE_EMPTY_POLL;
            } else {
                // The claim was not empty but nothing came of it: every chunk in it was stale,
                // or inference failed. The cursor has moved past it, so this is no busy loop on
                // the same rows; but reading files back and scanning for them is work like any
                // other, and it is paid for on the same duty cycle (one core: no inference ran).
                self.rest(started.elapsed(), 1);
            }
            since_save += embedded;
            if since_save >= SAVE_EVERY {
                self.settle(&session, &mut settled, watermark);
                since_save = 0;
            }
        }

        // Whatever was learned since the last save is worth keeping. This writes the delta and not
        // the whole index, because a shutdown does not wait for a gigabyte.
        if let Some(session) = self.session() {
            self.save_index(&session);
        }
        tracing::info!("embedding stage stopped");
    }

    /// Read, embed and store one claim's worth of chunks. Returns how many were embedded.
    fn run_batch(&self, session: &Session, batch: Vec<ChunkToEmbed>, started: Instant) -> usize {
        let mut embedded = 0;
        let mut slice_started = started;

        for group in batch.chunks(self.config.embedding.batch_size) {
            if self.state.stop_requested() || self.state.is_paused() {
                break;
            }

            // Read the text back through the same path a snippet uses, which verifies the hash
            // on the way. A chunk whose file has moved on is left for the extraction stage to
            // re-chunk; embedding it would describe text nobody can find.
            let mut texts = Vec::with_capacity(group.len());
            let mut chunks = Vec::with_capacity(group.len());
            for chunk in group {
                match snippet::chunk_text(Location {
                    path: &chunk.path,
                    byte_start: chunk.byte_start as usize,
                    byte_end: chunk.byte_end as usize,
                    hash: &chunk.hash,
                }) {
                    Some(text) => {
                        texts.push(text);
                        chunks.push(chunk);
                    }
                    None => {
                        self.stats.chunks_stale.fetch_add(1, Ordering::Relaxed);
                        // Nothing takes a chunk off this queue except a vector, and a stale
                        // chunk will never get one — it would describe text the index does not
                        // have. So the *file* is queued for re-extraction, which deletes the
                        // stale chunk and produces ones that exist. Without this the stage
                        // re-reads the same dead chunk on every pass, for ever.
                        self.state.prioritise(chunk.node_id);
                    }
                }
            }
            if chunks.is_empty() {
                // Everything in this group was stale, and each one has been queued for
                // re-extraction. Pause briefly so a corpus of moving files cannot turn this
                // into a busy loop while extraction catches up.
                self.sleep(Duration::from_millis(200));
                continue;
            }

            let inputs: Vec<Input<'_>> = texts.iter().map(|t| Input::Passage(t.as_str())).collect();
            let vectors = match session.loaded.embedder.embed(&inputs) {
                Ok(vectors) => vectors,
                Err(e) => {
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %e, chunks = chunks.len(), "embedding failed");
                    self.rest(slice_started.elapsed(), session.loaded.embedder.cpu_threads());
                    slice_started = Instant::now();
                    continue;
                }
            };

            let rows: Vec<EmbeddingWrite> = chunks
                .iter()
                .zip(&vectors)
                .map(|(chunk, vector)| EmbeddingWrite {
                    chunk_id: chunk.chunk_id,
                    chunk_hash: chunk.hash.clone(),
                    vector: vector.clone(),
                })
                .collect();

            // The table first: it is authoritative, and the index can always be rebuilt from it.
            match self
                .store
                .upsert_embeddings(session.reference(), &rows, crate::ingest::unix_now())
            {
                Ok(written) => {
                    embedded += written;
                    self.stats
                        .chunks_embedded
                        .fetch_add(written as u64, Ordering::Relaxed);
                }
                Err(e) => {
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %e, "could not store embeddings");
                    continue;
                }
            }

            if let Err(e) = session
                .loaded
                .vectors
                .add_many(rows.iter().map(|r| (r.chunk_id, r.vector.as_slice())))
            {
                tracing::warn!(error = %e, "could not add vectors to the index");
            }

            self.rest(slice_started.elapsed(), session.loaded.embedder.cpu_threads());
            slice_started = Instant::now();
        }

        embedded
    }

    /// The upkeep of the index: when there is nothing left to embed, and now and then before.
    ///
    /// Nothing left to compute does not mean everything is findable. The ANN index keys by chunk
    /// id while the vectors key by content, so a chunk whose text is already known — a copied
    /// file, an unchanged paragraph of an edited one, everything after `--rebuild-index` — never
    /// enters the embedding queue and has to be added here.
    fn settle(&self, session: &Session, settled: &mut Settled, watermark: Option<(i64, i64)>) {
        // Everything here can wait for the next start, and a shutdown cannot wait for it.
        let Some((_, newest)) = watermark.filter(|_| !self.state.stop_requested()) else {
            return;
        };
        settled.kept_at = Some(Instant::now());
        // A few hundred of them, and somebody is waiting to be reminded: every time.
        self.reconcile_memory_index(session);
        // Before the comparison, or the vectors of deleted chunks would be counted as drift.
        self.drop_dead_vectors(session);

        let due = settled
            .compared_at
            .is_none_or(|at| at.elapsed() >= RECONCILE_EVERY);
        if due {
            self.reconcile_index(session);
            settled.compared_at = Some(Instant::now());
        } else if newest > settled.seen_to {
            match self
                .store
                .indexable_vector_ids_after(session.reference(), settled.seen_to)
            {
                Ok(mut ids) => {
                    ids.retain(|chunk| !session.loaded.vectors.contains(*chunk));
                    self.add_from_store(session, &ids);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not list new chunks");
                    return;
                }
            }
        }
        if self.state.stop_requested() {
            return;
        }
        settled.seen_to = newest;
        self.tidy(session);
    }

    /// Save what changed, and fold it into the base file when there is enough of it.
    ///
    /// True if that took a rebuild, which leaves nothing to add: it reads everything the store has.
    fn tidy(&self, session: &Session) -> bool {
        let vectors = &session.loaded.vectors;
        let rebuild = vectors.wants_rebuilding();
        if rebuild {
            self.rebuild_index(session);
        } else if vectors.wants_folding() {
            let started = Instant::now();
            let changes = vectors.pending();
            match vectors.fold() {
                Ok(()) => tracing::info!(
                    changes,
                    vectors = vectors.len(),
                    took_ms = started.elapsed().as_millis() as u64,
                    "vector index folded"
                ),
                Err(e) => tracing::warn!(error = %e, "could not fold the vector index"),
            }
            release_free_memory();
        }
        self.save_index(session);
        rebuild
    }

    /// Take the vectors of deleted chunks out of the index.
    ///
    /// The note about a dead chunk is kept until the index has been saved without its vector, so a
    /// crash in between repeats the work instead of losing it.
    fn drop_dead_vectors(&self, session: &Session) {
        let vectors = &session.loaded.vectors;
        loop {
            let dead = match self.store.dead_chunks(DEAD_CLAIM) {
                Ok(dead) => dead,
                Err(e) => {
                    tracing::warn!(error = %e, "could not read the dead chunk list");
                    return;
                }
            };
            if dead.is_empty() {
                return;
            }

            // SQLite hands the highest ids out again, so a dead id may belong to a live chunk by
            // now. Its vector is the new chunk's if there is one, and nobody's until then.
            let reused: Vec<ChunkId> = dead
                .iter()
                .filter(|(_, reused)| *reused)
                .map(|(chunk, _)| *chunk)
                .collect();
            let all: Vec<ChunkId> = dead.iter().map(|(chunk, _)| *chunk).collect();
            let result = vectors.remove_many(all.iter().copied()).and_then(|removed| {
                for ids in reused.chunks(REPAIR_CLAIM) {
                    let current = self.store.vectors_for_chunks(session.reference(), ids)?;
                    vectors.add_many(current.iter().map(|(id, v)| (*id, v.as_slice())))?;
                }
                vectors.save()?;
                self.store.forget_dead_chunks(&all)?;
                Ok(removed)
            });
            match result {
                Ok(removed) => tracing::debug!(dead = dead.len(), removed, "dead vectors dropped"),
                Err(e) => {
                    tracing::warn!(error = %e, "could not drop dead vectors");
                    return;
                }
            }
            if dead.len() < DEAD_CLAIM {
                return;
            }
        }
    }

    /// Make the ANN index agree with the table.
    ///
    /// Repairs what differs. This used to rebuild the whole index whenever the two counts were
    /// not equal, which on a corpus of 1.6 million vectors was eleven minutes and gigabytes of
    /// heap for a single missing one (D137).
    fn reconcile_index(&self, session: &Session) {
        if self.state.stop_requested() {
            return;
        }
        let vectors = &session.loaded.vectors;
        let expected = match self.store.indexable_vector_ids_after(session.reference(), 0) {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "could not list indexable vectors");
                return;
            }
        };
        let ceiling = self.store.chunk_watermark().map_or(0, |(_, newest)| newest);
        let drift = vectors.drift(&expected, ceiling);
        if drift.is_none() {
            return;
        }

        tracing::info!(
            expected = expected.len(),
            missing = drift.missing.len(),
            orphans = drift.orphans.len(),
            unaccounted = drift.unaccounted,
            "the vector index has drifted from the store"
        );
        // Past half, starting again is less work than repairing, and leaves a smaller file.
        let changes = drift.missing.len() + drift.orphans.len();
        if drift.unaccounted > 0 || changes > expected.len() / 2 || vectors.wants_rebuilding() {
            self.rebuild_index(session);
            return;
        }
        if let Err(e) = vectors.remove_many(drift.orphans) {
            tracing::warn!(error = %e, "could not remove orphan vectors");
        }
        self.add_from_store(session, &drift.missing);
    }

    /// Put the stored vectors of these chunks into the index, without the model.
    fn add_from_store(&self, session: &Session, chunks: &[ChunkId]) {
        for ids in chunks.chunks(REPAIR_CLAIM) {
            if self.state.stop_requested() {
                return;
            }
            let added = self
                .store
                .vectors_for_chunks(session.reference(), ids)
                .and_then(|found| {
                    session
                        .loaded
                        .vectors
                        .add_many(found.iter().map(|(id, v)| (*id, v.as_slice())))
                });
            if let Err(e) = added {
                tracing::warn!(error = %e, "could not add stored vectors to the index");
                return;
            }
            if session.loaded.vectors.wants_folding() && self.tidy(session) {
                return;
            }
        }
    }

    /// Write the index anew from the table. Searches use the old one until it is done.
    fn rebuild_index(&self, session: &Session) {
        let started = Instant::now();
        let expected = match self.store.indexable_vector_count(session.reference()) {
            Ok(count) => count,
            Err(e) => {
                tracing::warn!(error = %e, "could not count indexable vectors");
                return;
            }
        };
        tracing::info!(expected, "rebuilding the vector index from the store");
        let result = session.loaded.vectors.rebuild(expected, |sink| {
            self.store
                .for_each_indexable_vector(session.reference(), |chunk, vector| {
                    if self.state.stop_requested() {
                        return Err(StoreError::corrupt("the daemon is stopping"));
                    }
                    sink(chunk, vector)
                })?;
            Ok(())
        });
        match result {
            Ok(vectors) => tracing::info!(
                vectors,
                took_ms = started.elapsed().as_millis() as u64,
                "vector index rebuilt without the model"
            ),
            Err(_) if self.state.stop_requested() => {
                tracing::info!("vector index rebuild abandoned; the next start does it");
            }
            Err(e) => tracing::warn!(error = %e, "could not rebuild the vector index"),
        }
        release_free_memory();
    }

    fn save_index(&self, session: &Session) {
        if let Err(e) = session.loaded.vectors.save() {
            tracing::warn!(error = %e, "could not save the vector index");
        }
        if let Err(e) = session.loaded.memory_vectors.save() {
            tracing::warn!(error = %e, "could not save the memory vector index");
        }
    }

    /// Embed whatever memories have no vector yet, into the second collection.
    ///
    /// Deliberately a separate pass rather than a branch inside [`Self::run_batch`], and the
    /// reason is that the two queues differ in the one place that matters: a file chunk is
    /// re-read from the file and its hash checked before it is embedded, and a memory has no
    /// file. Threading "sometimes the text is already here" through the file path would put a
    /// conditional inside the loop that verifies the corpus, which is the loop that must stay
    /// obvious.
    ///
    /// Returns how many were embedded, so the caller knows whether it did any work.
    fn embed_memories(&self, session: &Session) -> usize {
        let batch = match self
            .store
            .memory_chunks_without_embedding(session.reference(), MEMORY_CLAIM)
        {
            Ok(batch) => batch,
            Err(e) => {
                tracing::warn!(error = %e, "could not read the memory embedding queue");
                return 0;
            }
        };
        if batch.is_empty() {
            return 0;
        }
        if let Err(e) = self.semantics.ensure_embedder_resident() {
            tracing::warn!(error = %e, "the embedding model is not available for memories; retrying later");
            return 0;
        }

        let mut embedded = 0;
        for group in batch.chunks(self.config.embedding.batch_size) {
            if self.state.stop_requested() || self.state.is_paused() {
                break;
            }
            let inputs: Vec<Input<'_>> = group
                .iter()
                .map(|chunk| Input::Passage(chunk.text.as_str()))
                .collect();
            let vectors = match session.loaded.embedder.embed(&inputs) {
                Ok(vectors) => vectors,
                Err(e) => {
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %e, memories = group.len(), "embedding a memory failed");
                    continue;
                }
            };
            let rows: Vec<EmbeddingWrite> = group
                .iter()
                .zip(&vectors)
                .map(|(chunk, vector)| EmbeddingWrite {
                    chunk_id: chunk.chunk_id,
                    chunk_hash: chunk.hash.clone(),
                    vector: vector.clone(),
                })
                .collect();

            match self
                .store
                .upsert_embeddings(session.reference(), &rows, crate::ingest::unix_now())
            {
                Ok(written) => embedded += written,
                Err(e) => {
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(error = %e, "could not store memory embeddings");
                    continue;
                }
            }
            if let Err(e) = session
                .loaded
                .memory_vectors
                .add_many(rows.iter().map(|r| (r.chunk_id, r.vector.as_slice())))
            {
                tracing::warn!(error = %e, "could not add vectors to the memory index");
            }
        }
        embedded
    }

    /// The memory collection's half of [`Self::reconcile_index`].
    fn reconcile_memory_index(&self, session: &Session) {
        let expected = match self
            .store
            .indexable_memory_vector_count(session.reference())
        {
            Ok(count) => count,
            Err(e) => {
                tracing::warn!(error = %e, "could not count indexable memory vectors");
                return;
            }
        };
        if expected == session.loaded.memory_vectors.len() {
            return;
        }
        tracing::info!(
            expected,
            present = session.loaded.memory_vectors.len(),
            "rebuilding the memory vector index from the store"
        );
        let result = session.loaded.memory_vectors.rebuild(expected, |sink| {
            self.store
                .for_each_indexable_memory_vector(session.reference(), sink)?;
            Ok(())
        });
        match result {
            Ok(vectors) => tracing::info!(vectors, "memory vector index rebuilt"),
            Err(e) => tracing::warn!(error = %e, "could not rebuild the memory vector index"),
        }
    }

    /// `cores`: how many cores the slice kept busy — the embedder's thread pool. The configured
    /// share is of one core (D22), so it is divided across them (D129).
    fn rest(&self, worked: Duration, cores: usize) {
        self.stats
            .busy_us
            .fetch_add(worked.as_micros() as u64, Ordering::Relaxed);
        let active = self
            .activity
            .is_active(Duration::from_secs(self.config.resources.idle_after_secs));
        let share = throttle::share_for(
            active,
            self.config.resources.cpu_share_active,
            self.config.resources.cpu_share_idle,
        );
        // Uncapped: one inference call can be a slice of more than a second, and `sleep` wakes for
        // a stop request every 250 ms anyway (D129).
        self.sleep(throttle::pause_after_uncapped(
            worked,
            throttle::share_per_worker(share, cores),
        ));
    }

    fn sleep(&self, total: Duration) {
        let deadline = Instant::now() + total;
        while Instant::now() < deadline && !self.state.stop_requested() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(SLEEP_GRANULARITY));
        }
    }
}

/// Hand freed heap back to the system.
///
/// glibc keeps what is freed for the next allocation, and after a rebuild or a released model that
/// is hundreds of megabytes nobody is going to ask for again.
pub(crate) fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` takes no pointer and may be called from any thread at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_embed::hashing::HashingEmbedder;
    use cortex_embed::Embedder as _;
    use cortex_extract::classify::Handling;
    use cortex_store::chunks::ChunkWrite;
    use cortex_store::queries::NodeUpsert;
    use std::path::PathBuf;

    struct Harness {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        store: Arc<Store>,
        semantics: Arc<Semantics>,
        state: Arc<IngestState>,
        stats: Arc<EmbedStats>,
        config: Config,
    }

    impl Harness {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().to_path_buf();
            let mut config = Config::default();
            config.index.content_roots = vec![root.clone()];
            config.resources.cpu_share_idle = 1.0;
            config.resources.cpu_share_active = 1.0;

            // The built-in embedder, through the same path the real one takes: no model files,
            // no download, and every other line of this stage exercised exactly as it ships.
            config.embedding.model = HashingEmbedder::ID.to_string();
            let semantics = Semantics::new(&root, config.embedding.clone(), false);
            semantics.load().expect("the hashing embedder always loads");

            Self {
                _tmp: tmp,
                root,
                store: Arc::new(Store::open_in_memory().unwrap()),
                semantics: Arc::new(semantics),
                state: Arc::new(IngestState::default()),
                stats: Arc::new(EmbedStats::default()),
                config,
            }
        }

        fn stage(&self) -> Embedding {
            Embedding::new(
                self.store.clone(),
                self.semantics.clone(),
                self.state.clone(),
                Arc::new(Activity::default()),
                self.stats.clone(),
                self.config.clone(),
            )
        }

        /// Write a file, index it and chunk it, as extraction would have.
        fn add(&self, name: &str, contents: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::write(&path, contents).unwrap();

            let id = self
                .store
                .upsert_node(
                    &NodeUpsert {
                        kind: cortex_core::model::NodeKind::File,
                        path: path.clone(),
                        parent_id: None,
                        mime: None,
                        size: contents.len() as i64,
                        mtime: 1,
                        ctime: 1,
                        inode: 1,
                        dev: 1,
                        zone_id: None,
                    },
                    1000,
                )
                .unwrap();

            let writes: Vec<ChunkWrite> = cortex_extract::chunk::chunk(contents, Handling::PlainText)
                .into_iter()
                .map(|c| ChunkWrite {
                    ordinal: c.ordinal as i64,
                    byte_start: c.byte_start as i64,
                    byte_end: c.byte_end as i64,
                    preview: Some(c.preview(240)),
                    hash: c.hash,
                    text: c.text,
                })
                .collect();
            self.store.replace_chunks(id, &writes).unwrap();
            path
        }

        /// Drain the queue the way `run` would, without the thread or the waiting.
        fn drain(&self) {
            let stage = self.stage();
            let session = stage.session().expect("the fixture loads an embedder");
            for _ in 0..20 {
                let batch = self
                    .store
                    .chunks_without_embedding(session.reference(), CLAIM)
                    .unwrap();
                if batch.is_empty() {
                    break;
                }
                if stage.run_batch(&session, batch, Instant::now()) == 0 {
                    break;
                }
            }
        }

        fn vectors(&self) -> Arc<cortex_store::vectors::VectorIndex> {
            self.semantics.get().unwrap().vectors
        }

        fn memory_vectors(&self) -> Arc<cortex_store::vectors::VectorIndex> {
            self.semantics.get().unwrap().memory_vectors
        }

        fn remember(&self, text: &str) -> cortex_core::ids::NodeId {
            use cortex_core::memory::{MemoryKind, MemoryScope};
            use cortex_core::model::Actor;
            use cortex_store::memories::NewMemory;
            self.store
                .remember(
                    &NewMemory::new(MemoryScope::Global, MemoryKind::Fact, text),
                    &Actor::Agent("a".into()),
                    1,
                )
                .unwrap()
                .node_id
        }

        fn model_ref(&self) -> cortex_store::embeddings::ModelRef<'static> {
            ModelRef {
                id: HashingEmbedder::ID,
                version: HashingEmbedder::VERSION,
                dim: cortex_embed::hashing::DIM,
            }
        }
    }

    /// The two collections stay apart, and this is the test that says so.
    ///
    /// A memory's vector belongs in the memory index and nowhere else. If it landed in the file
    /// index instead, nothing would fail loudly: search would go on working, and a memory
    /// recall would simply lose to a hundred thousand file chunks every time.
    #[test]
    fn a_memory_is_embedded_into_the_memory_collection_and_not_the_file_one() {
        let harness = Harness::new();
        harness.add("notes.txt", "an ordinary file with ordinary words in it");
        harness.drain();
        let files_before = harness.vectors().len();
        assert!(files_before > 0, "the fixture embedded no file chunks");

        harness.remember("the hygiene gate runs before every commit");
        let stage = harness.stage();
        let session = stage.session().unwrap();
        assert_eq!(stage.embed_memories(&session), 1);

        assert_eq!(harness.memory_vectors().len(), 1);
        assert_eq!(
            harness.vectors().len(),
            files_before,
            "a memory's vector was added to the file collection"
        );
    }

    /// The reconcile has to be able to tell the collections apart too, or it rebuilds one of
    /// them on every single pass because the count it compares against includes the other.
    #[test]
    fn the_file_reconcile_does_not_count_memory_vectors() {
        let harness = Harness::new();
        harness.add("notes.txt", "an ordinary file with ordinary words in it");
        harness.drain();
        harness.remember("something an agent learned");
        let stage = harness.stage();
        let session = stage.session().unwrap();
        stage.embed_memories(&session);

        let expected = harness
            .store
            .indexable_vector_count(harness.model_ref())
            .unwrap();
        assert_eq!(
            expected,
            harness.vectors().len(),
            "the file collection's expected count included a memory, so it would rebuild for ever"
        );
        assert_eq!(
            harness
                .store
                .indexable_memory_vector_count(harness.model_ref())
                .unwrap(),
            1
        );
    }

    /// Deleting the memory index is a supported way to recover from anything, exactly as it is
    /// for the file one: everything in it is in the table at full precision.
    #[test]
    fn the_memory_collection_rebuilds_from_the_table_without_the_model() {
        let harness = Harness::new();
        harness.remember("one");
        harness.remember("two");
        let stage = harness.stage();
        let session = stage.session().unwrap();
        stage.embed_memories(&session);
        assert_eq!(harness.memory_vectors().len(), 2);

        harness.memory_vectors().clear().unwrap();
        assert_eq!(harness.memory_vectors().len(), 0);

        stage.reconcile_memory_index(&session);
        assert_eq!(harness.memory_vectors().len(), 2);
    }

    #[test]
    fn chunks_become_vectors_in_the_table_and_the_index() {
        let harness = Harness::new();
        harness.add("notizen.txt", "Die Blickachse bleibt über die Sequenz konstant.\n");
        harness.drain();

        assert_eq!(harness.store.embedding_count(harness.model_ref()).unwrap(), 1);
        assert_eq!(harness.vectors().len(), 1);
        assert_eq!(harness.stats.chunks_embedded.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_re_extracted_file_leaves_no_orphan_vector_and_no_rebuild() {
        // The live finding of 2026-09-06: expected 49257, present 49258, a full rebuild every
        // idle pass. After a file's chunks are replaced, the index must agree with the table by
        // removal, not by rebuilding.
        let harness = Harness::new();
        harness.add("a.txt", "Ein Absatz über Zwiebelkuchen, lang genug für einen Chunk.");
        harness.add("b.txt", "Ein zweiter Absatz über Blickachsen, ebenfalls lang genug.");
        harness.drain();
        let stage = harness.stage();
        let session = stage.session().unwrap();
        let before = harness.vectors().len();
        assert!(before >= 2);

        // b.txt changes completely: its old chunk is deleted, a new one is written and embedded.
        harness.add("b.txt", "Etwas völlig anderes steht jetzt in dieser Datei, ganz neu.");
        harness.drain();
        assert!(!harness.store.dead_chunks(10).unwrap().is_empty(), "the deletion was noted");

        stage.drop_dead_vectors(&session);
        let expected = harness.store.indexable_vector_count(session.reference()).unwrap();
        assert_eq!(harness.vectors().len(), expected, "no orphan vector left behind");
        assert!(harness.store.dead_chunks(10).unwrap().is_empty(), "and the note is cleared");
    }

    #[test]
    fn a_second_pass_embeds_nothing_new() {
        // The queue is defined by what has no vector *for this model*. If that ever stopped
        // being true, every restart would re-embed the whole corpus.
        let harness = Harness::new();
        for i in 0..5 {
            harness.add(&format!("datei{i}.txt"), &format!("Inhalt Nummer {i}\n"));
        }
        harness.drain();
        let after_first = harness.stats.chunks_embedded.load(Ordering::Relaxed);
        assert_eq!(after_first, 5);

        harness.drain();
        assert_eq!(
            harness.stats.chunks_embedded.load(Ordering::Relaxed),
            after_first,
            "a second pass re-embedded chunks that already had vectors"
        );
    }

    #[test]
    fn a_chunk_whose_file_changed_is_not_embedded() {
        // The vector would describe text that is not in the index. Better to leave it out and
        // let re-extraction produce chunks that exist.
        let harness = Harness::new();
        let path = harness.add("wandelbar.txt", "Der ursprüngliche Inhalt der Datei.\n");
        std::fs::write(&path, "Etwas ganz anderes steht jetzt hier drin.\n").unwrap();

        harness.drain();

        assert_eq!(harness.store.embedding_count(harness.model_ref()).unwrap(), 0);
        assert_eq!(harness.stats.chunks_stale.load(Ordering::Relaxed), 1);
        assert_eq!(harness.vectors().len(), 0);
    }

    #[test]
    fn a_stale_chunk_queues_its_file_for_re_extraction() {
        // Otherwise the stage would claim the same chunk on every pass for ever, and the file
        // would never be repaired.
        let harness = Harness::new();
        let path = harness.add("wandelbar.txt", "Der ursprüngliche Inhalt.\n");
        std::fs::write(&path, "Anderer Inhalt.\n").unwrap();
        harness.state.take_prioritised(100);

        harness.drain();

        assert!(
            !harness.state.take_prioritised(10).is_empty(),
            "the file was not queued for re-extraction"
        );
    }

    #[test]
    fn the_vector_index_finds_the_chunk_it_was_given() {
        // End to end through the real index: embed a document, then look for it with a vector
        // derived from its own words.
        let harness = Harness::new();
        harness.add(
            "kamera.txt",
            "Die Kamerawinkel wurden an drei Montagepositionen verglichen.\n",
        );
        harness.add("budget.txt", "Der Haushalt wurde im Sommer freigegeben.\n");
        harness.drain();

        let query = HashingEmbedder::new()
            .embed(&[Input::Query("kamerawinkel montagepositionen")])
            .unwrap()
            .remove(0);
        let hits = harness.vectors().search(&query, 2).unwrap();

        assert!(!hits.is_empty());
        let best = harness
            .store
            .chunks_without_embedding(
                ModelRef { id: "nobody", version: "0", dim: 4 },
                1000,
            )
            .unwrap()
            .into_iter()
            .find(|c| c.chunk_id == hits[0].chunk_id)
            .expect("the hit must be a chunk that exists");
        assert!(
            best.path.ends_with("kamera.txt"),
            "the nearest vector was {}",
            best.path.display()
        );
    }

    /// An embedder that counts what it was asked to do.
    ///
    /// Definition of Done §4 says re-indexing an unchanged corpus re-embeds zero chunks and asks
    /// for it to be asserted by a call counter. Counting stored vectors would not do: it would
    /// pass just as well if the model ran and produced the same numbers again, which is the
    /// expensive failure this is about.
    #[derive(Default)]
    struct CountingEmbedder {
        inner: HashingEmbedder,
        texts: std::sync::atomic::AtomicUsize,
    }

    impl cortex_embed::Embedder for CountingEmbedder {
        fn model(&self) -> cortex_embed::ModelId {
            self.inner.model()
        }
        fn embed(&self, inputs: &[Input<'_>]) -> cortex_embed::Result<Vec<Vec<f32>>> {
            self.texts.fetch_add(inputs.len(), Ordering::Relaxed);
            self.inner.embed(inputs)
        }
        fn backend(&self) -> String {
            self.inner.backend()
        }
    }

    #[test]
    fn re_indexing_an_unchanged_corpus_asks_the_model_for_nothing() {
        let harness = Harness::new();
        for i in 0..6 {
            harness.add(&format!("doc{i}.txt"), &format!("Inhalt Nummer {i} mit etwas Text.\n"));
        }

        let counter = Arc::new(CountingEmbedder::default());
        let drain_counting = || {
            let stage = Embedding::new(
                harness.store.clone(),
                harness.semantics.clone(),
                harness.state.clone(),
                Arc::new(Activity::default()),
                harness.stats.clone(),
                harness.config.clone(),
            );
            let session = Session {
                loaded: Loaded {
                    embedder: counter.clone(),
                    vectors: harness.semantics.get().unwrap().vectors,
                    memory_vectors: harness.semantics.get().unwrap().memory_vectors,
                },
                model: counter.model(),
            };
            for _ in 0..10 {
                let batch = harness
                    .store
                    .chunks_without_embedding(session.reference(), CLAIM)
                    .unwrap();
                if batch.is_empty() {
                    break;
                }
                if stage.run_batch(&session, batch, Instant::now()) == 0 {
                    break;
                }
            }
        };

        drain_counting();
        let first = counter.texts.load(Ordering::Relaxed);
        assert_eq!(first, 6, "the first pass must embed every chunk exactly once");

        // Re-derive the chunks, exactly as `--rebuild-index` does: same text, new rows.
        for node in harness.store.all_paths_with_ids().unwrap() {
            let existing = harness.store.chunks_for_node(node.0).unwrap();
            let again: Vec<cortex_store::chunks::ChunkWrite> = existing
                .iter()
                .map(|c| cortex_store::chunks::ChunkWrite {
                    ordinal: c.ordinal,
                    byte_start: c.byte_start,
                    byte_end: c.byte_end,
                    hash: c.hash.clone(),
                    preview: c.preview.clone(),
                    text: "not read again".into(),
                })
                .collect();
            harness.store.delete_chunks(node.0).unwrap();
            harness.store.replace_chunks(node.0, &again).unwrap();
        }

        drain_counting();
        assert_eq!(
            counter.texts.load(Ordering::Relaxed),
            first,
            "a re-index called the model again"
        );
    }

    #[test]
    fn a_rebuild_is_noticed_even_though_the_chunk_ids_come_back_the_same() {
        // The bug this prevents took a live rebuild to find. Dropping every chunk and
        // re-creating it gives the new rows the same SQLite row ids, so the cheap watermark —
        // count and highest id — is byte for byte what it was. Left to that alone, the stage
        // concluded there was nothing to do while 1 721 chunks sat there with no vectors.
        let harness = Harness::new();
        harness.add("wird-neu-gebaut.txt", "Inhalt der wiederkommt.\n");
        harness.drain();
        let before = harness.store.chunk_watermark().unwrap();
        assert_eq!(harness.vectors().len(), 1);

        // Exactly what `cortex rebuild --drop-embeddings` does.
        harness.store.clear_derived(false).unwrap();
        harness.add("wird-neu-gebaut.txt", "Inhalt der wiederkommt.\n");
        assert_eq!(
            harness.store.chunk_watermark().unwrap(),
            before,
            "the fixture is wrong: the watermark did change, so this proves nothing"
        );

        // The rebuild signals; the stage must act on that rather than on the watermark.
        let generation = harness.state.work_generation();
        harness.state.signal_work();
        assert!(harness.state.work_generation() > generation);

        harness.drain();
        assert_eq!(
            harness.store.embedding_count(harness.model_ref()).unwrap(),
            1,
            "the chunk must have been embedded again"
        );
    }

    #[test]
    fn the_vector_index_is_refilled_when_it_disagrees_with_the_table() {
        // Definition of Done §8, and the bug a live rebuild found: the vectors are keyed by
        // content and survive, the index keys by chunk id and does not. Nothing else notices,
        // because the embedding queue is empty — every hash already has a vector — so semantic
        // search simply stops returning anything.
        let harness = Harness::new();
        harness.add("bleibt.txt", "Inhalt der erhalten bleibt.\n");
        harness.drain();
        assert_eq!(harness.vectors().len(), 1);

        harness.vectors().clear().unwrap();
        assert_eq!(harness.vectors().len(), 0);

        let stage = harness.stage();
        let session = stage.session().unwrap();
        assert!(
            harness
                .store
                .chunks_without_embedding(session.reference(), 10)
                .unwrap()
                .is_empty(),
            "the fixture is wrong: there is still embedding work, so this would not be the case"
        );

        stage.reconcile_index(&session);
        assert_eq!(
            harness.vectors().len(),
            1,
            "the index must be refilled from the table, without the model"
        );
    }

    /// The settled pass as `run` calls it.
    fn settle(harness: &Harness, settled: &mut Settled) {
        let stage = harness.stage();
        let session = stage.session().unwrap();
        stage.settle(&session, settled, harness.store.chunk_watermark().ok());
    }

    #[test]
    fn a_small_drift_is_repaired_and_not_rebuilt() {
        // Seen live: expected 1583271, present 1583270, and eleven minutes of rebuilding.
        let harness = Harness::new();
        for i in 0..10 {
            harness.add(&format!("datei{i}.txt"), &format!("Inhalt Nummer {i}\n"));
        }
        harness.drain();
        let mut settled = Settled::default();
        settle(&harness, &mut settled);
        assert!(harness.vectors().is_mapped());

        let ids = harness
            .store
            .indexable_vector_ids_after(harness.model_ref(), 0)
            .unwrap();
        harness.vectors().remove(ids[4]).unwrap();
        harness.vectors().add(ChunkId(3), &[1.0; cortex_embed::hashing::DIM]).unwrap();
        let orphan = ChunkId(ids.last().unwrap().0 + 5);
        harness.vectors().add(orphan, &[1.0; cortex_embed::hashing::DIM]).unwrap();

        let stage = harness.stage();
        let session = stage.session().unwrap();
        let drift = harness.vectors().drift(&ids, orphan.0);
        assert_eq!((drift.missing.len(), drift.orphans.len()), (1, 1));
        harness.vectors().remove(orphan).unwrap();
        stage.reconcile_index(&session);

        assert_eq!(harness.vectors().len(), 10);
        assert!(harness.vectors().contains(ids[4]));
        assert!(harness.vectors().pending() > 0, "a rebuild would have left nothing pending");
    }

    #[test]
    fn a_copied_file_becomes_findable_without_a_full_comparison() {
        // Its text is already embedded, so it never enters the embedding queue.
        let harness = Harness::new();
        harness.add("original.txt", "Ein Absatz über Zwiebelkuchen.\n");
        harness.drain();
        let mut settled = Settled::default();
        settle(&harness, &mut settled);
        let compared_at = settled.compared_at;

        harness.add("kopie.txt", "Ein Absatz über Zwiebelkuchen.\n");
        harness.drain();
        assert_eq!(harness.vectors().len(), 1, "the fixture is wrong: the copy was embedded");
        settle(&harness, &mut settled);
        assert_eq!(harness.vectors().len(), 2);
        assert_eq!(settled.compared_at, compared_at, "the whole index was compared for one file");
    }

    #[test]
    fn a_reused_chunk_id_gets_the_new_chunks_vector() {
        // The highest id is handed out again. If the text behind it is already known, nothing
        // embeds it, and the index would go on answering with the deleted chunk's vector.
        let harness = Harness::new();
        harness.add("bleibt.txt", "Ein Absatz über Zwiebelkuchen.\n");
        harness.add("geht.txt", "Etwas ganz anderes über Blickachsen.\n");
        harness.drain();
        let mut settled = Settled::default();
        settle(&harness, &mut settled);

        harness.add("geht.txt", "Ein Absatz über Zwiebelkuchen.\n");
        harness.drain();
        settle(&harness, &mut settled);

        let ids = harness
            .store
            .indexable_vector_ids_after(harness.model_ref(), 0)
            .unwrap();
        assert_eq!(ids.len(), 2);
        let stored = harness.store.vectors_for_chunks(harness.model_ref(), &ids).unwrap();
        let hits = harness.vectors().search(&stored[0].1, 2).unwrap();
        assert!(
            hits.len() == 2 && hits.iter().all(|hit| hit.similarity > 0.99),
            "both chunks hold the same text: {hits:?}"
        );
        assert!(harness.store.dead_chunks(10).unwrap().is_empty());
    }

    #[test]
    fn an_unreadable_chunk_does_not_stop_the_upkeep() {
        // One chunk that can never be embedded kept the queue from being empty, and with it every
        // removal and comparison from happening.
        let harness = Harness::new();
        for i in 0..4 {
            harness.add(&format!("datei{i}.txt"), &format!("Inhalt Nummer {i}\n"));
        }
        let gone = harness.add("weg.txt", "Diese Datei verschwindet gleich.\n");
        std::fs::remove_file(gone).unwrap();
        harness.drain();
        harness.add("datei0.txt", "Ganz neuer Inhalt.\n");
        assert!(!harness.store.dead_chunks(10).unwrap().is_empty());

        let stage = harness.stage();
        let store = harness.store.clone();
        let state = harness.state.clone();
        let running = std::thread::spawn(move || stage.run());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !store.dead_chunks(10).unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        state.stop();
        running.join().unwrap();
        assert!(store.dead_chunks(10).unwrap().is_empty(), "the note was never worked off");
    }

    #[test]
    fn a_shutdown_does_not_wait_for_a_rebuild() {
        let harness = Harness::new();
        for i in 0..5 {
            harness.add(&format!("datei{i}.txt"), &format!("Inhalt Nummer {i}\n"));
        }
        harness.drain();
        harness.vectors().save().unwrap();
        let stage = harness.stage();
        let session = stage.session().unwrap();
        harness.vectors().remove(ChunkId(1)).unwrap();

        harness.state.stop();
        stage.rebuild_index(&session);
        assert_eq!(harness.vectors().len(), 4, "the rebuild went through");
        let mut settled = Settled::default();
        settle(&harness, &mut settled);
        assert_eq!(harness.vectors().len(), 4, "the upkeep ran");
    }

    #[test]
    fn a_matching_index_is_left_alone() {
        // The check runs every time the queue drains, so it has to be cheap and quiet when
        // there is nothing to do.
        let harness = Harness::new();
        harness.add("unveraendert.txt", "Inhalt.\n");
        harness.drain();

        let stage = harness.stage();
        let session = stage.session().unwrap();
        stage.reconcile_index(&session);
        assert_eq!(harness.vectors().len(), 1);
    }

    #[test]
    fn pausing_stops_the_stage_rather_than_slowing_it() {
        let harness = Harness::new();
        for i in 0..40 {
            harness.add(&format!("viele{i}.txt"), &format!("Inhalt {i}\n"));
        }
        harness.state.set_paused(true);

        let stage = harness.stage();
        let session = stage.session().unwrap();
        let batch = harness
            .store
            .chunks_without_embedding(session.reference(), CLAIM)
            .unwrap();
        stage.run_batch(&session, batch, Instant::now());

        assert_eq!(harness.stats.chunks_embedded.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn an_empty_corpus_is_not_an_error() {
        let harness = Harness::new();
        harness.drain();
        assert_eq!(harness.stats.chunks_embedded.load(Ordering::Relaxed), 0);
        assert_eq!(harness.stats.failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_missing_file_costs_one_chunk_rather_than_the_batch() {
        let harness = Harness::new();
        let gone = harness.add("verschwindet.txt", "Inhalt der gleich weg ist.\n");
        harness.add("bleibt.txt", "Inhalt der bleibt.\n");
        std::fs::remove_file(&gone).unwrap();

        harness.drain();

        assert_eq!(
            harness.store.embedding_count(harness.model_ref()).unwrap(),
            1,
            "the surviving file must still be embedded"
        );
        assert!(harness.stats.chunks_stale.load(Ordering::Relaxed) >= 1);
        assert!(
            !harness.state.take_prioritised(10).is_empty(),
            "the unreadable file must be queued for re-extraction rather than retried for ever"
        );
    }

}
