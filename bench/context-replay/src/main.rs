//! Replays every `brain.context` request a store has recorded and writes the packs as JSON
//! lines, one per request and variant (D134).
//!
//! **Give it a copy.** It walks the requests from newest to oldest and deletes what was written
//! after each one, so that a pack is built from what the memory held at that moment. Without
//! that, the memory an agent wrote *after* finishing a task answers the task, and every variant
//! looks better than it was.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

use clap::Parser;
use cortex_core::memory::ReaderScope;
use cortex_core::tools::ContextParams as Request;
use cortex_embed::Embedder;
use cortex_query::context::{build, ContextParams, Semantic};
use cortex_store::embeddings::ModelRef;
use cortex_store::vectors::VectorIndex;
use cortex_store::Store;

#[derive(Parser)]
struct Args {
    /// A **copy** of a store. It is emptied on the way through.
    #[arg(long)]
    db: PathBuf,
    /// The memory vector collection that belongs to it.
    #[arg(long)]
    vectors: Option<PathBuf>,
    #[arg(long)]
    runtime: Option<PathBuf>,
    #[arg(long)]
    model: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
    /// `name=preference share,working set share`, repeatable.
    #[arg(long, required = true)]
    variant: Vec<String>,
}

fn main() {
    let args = Args::parse();
    let variants: Vec<(String, f64, f64)> = args
        .variant
        .iter()
        .map(|v| {
            let (name, shares) = v.split_once('=').expect("name=share,share");
            let (preference, working) = shares.split_once(',').expect("two shares");
            (name.to_string(), preference.parse().unwrap(), working.parse().unwrap())
        })
        .collect();

    let store = Store::open(&args.db).expect("could not open the store");
    let raw = rusqlite::Connection::open(&args.db).expect("could not open the store");
    raw.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = OFF;").unwrap();

    let embedder = match (&args.runtime, &args.model) {
        (Some(runtime), Some(model)) => Some(
            cortex_embed::onnx::OnnxEmbedder::load(
                runtime,
                model,
                cortex_embed::E5_SMALL,
                cortex_embed::onnx::Device::Cpu,
                4,
                1024,
            )
            .expect("could not load the model"),
        ),
        _ => None,
    };
    let model = embedder.as_ref().map(|e| e.model());
    let vectors = match (&args.vectors, &model) {
        (Some(path), Some(model)) => {
            Some(VectorIndex::open(path, model.dim).expect("could not open the vectors"))
        }
        _ => None,
    };

    let requests: Vec<(i64, i64, String, String)> = raw
        .prepare(
            "SELECT id, ts, actor, args_json FROM audit_log
             WHERE tool = 'brain.context' AND allowed = 1 ORDER BY id DESC",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    let mut out = std::io::BufWriter::new(std::fs::File::create(&args.out).unwrap());
    let mut seen: HashSet<(String, i64)> = HashSet::new();
    for (id, ts, actor, args_json) in requests {
        let Ok(request) = serde_json::from_str::<Request>(&args_json) else {
            eprintln!("request {id} cannot be read");
            continue;
        };
        if !seen.insert((request.task.clone(), ts / 3600)) {
            continue;
        }
        // Back to what was known then. A memory superseded later was still in force.
        raw.execute(
            "UPDATE memories SET superseded_by = NULL
             WHERE superseded_by IN (SELECT node_id FROM memories WHERE ts >= ?1)",
            [ts],
        )
        .unwrap();
        raw.execute("DELETE FROM memories WHERE ts >= ?1", [ts]).unwrap();
        raw.execute("DELETE FROM episodes WHERE ts >= ?1", [ts]).unwrap();

        let mut reader = ReaderScope::for_agent(actor.trim_start_matches("agent:"));
        for path in &request.project_paths {
            if let Ok(Some(node)) = store.node_by_path(path) {
                if let Some(zone) = node.zone_id {
                    reader = reader.with_project(zone.0);
                }
            }
        }
        for (name, preference_share, working_set_share) in &variants {
            let semantic = match (&embedder, &vectors, &model) {
                (Some(embedder), Some(vectors), Some(model)) => Some(Semantic {
                    embedder,
                    memory_vectors: vectors,
                    model: ModelRef { id: &model.id, version: &model.version, dim: model.dim },
                }),
                _ => None,
            };
            let budget = request.budget_tokens.unwrap_or(2048);
            let pack = build(
                ContextParams {
                    semantic,
                    include_files: request.include_files.unwrap_or(true),
                    preference_share: *preference_share,
                    working_set_share: *working_set_share,
                    ..ContextParams::new(&store, &reader, &request.task, budget, ts)
                },
                "replay",
            );
            let items: Vec<_> = pack
                .items
                .iter()
                .map(|i| serde_json::json!({"id": i.node_id, "arm": i.arm, "tokens": i.tokens, "text": i.text}))
                .collect();
            writeln!(
                out,
                "{}",
                serde_json::json!({
                    "request": id, "ts": ts, "variant": name, "task": request.task,
                    "projects": request.project_paths.len(), "budget": budget,
                    "used": pack.used_tokens, "dropped": pack.dropped, "notes": pack.notes, "items": items,
                })
            )
            .unwrap();
        }
    }
}
