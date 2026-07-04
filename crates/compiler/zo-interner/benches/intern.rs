//! Interner concurrency strategies, measured for the parallel
//! parse wave — the decision bench PLAN_RESOLVER_PERF M6 gates
//! on. Four contestants over the same deterministic corpus
//! (5k unique identifiers, 80k total interns — a realistic
//! dedup ratio for source code):
//!
//! - `single_thread` — today's baseline, one `Interner`.
//! - `mutex_8_threads` — one shared `Mutex<Interner>`.
//! - `sharded_16` — 16 hash-picked `Mutex<Interner>` shards.
//! - `per_thread_remap` — each thread interns locally, the main
//!   thread merges and builds `local → global` remap tables
//!   (the cost a parse wave would pay per file).

use zo_interner::{Interner, Symbol};

use criterion::{Criterion, criterion_group, criterion_main};

use std::hint::black_box;

use std::sync::Mutex;

const UNIQUE: usize = 5_000;
const TOTAL: usize = 80_000;
const THREADS: usize = 8;
const SHARDS: usize = 16;

/// Deterministic pseudo-shuffled corpus: `TOTAL` identifiers
/// drawn from `UNIQUE` names, stride-permuted so neighbors
/// rarely repeat (mirrors identifier locality in real source).
fn corpus() -> Vec<String> {
  (0..TOTAL)
    .map(|i| format!("ident_{}", (i * 7919) % UNIQUE))
    .collect()
}

fn single_thread(c: &mut Criterion) {
  let corpus = corpus();

  c.bench_function("intern/single_thread", |b| {
    b.iter(|| {
      let mut interner = Interner::new();

      for s in &corpus {
        black_box(interner.intern(s));
      }
    })
  });
}

fn mutex_8_threads(c: &mut Criterion) {
  let corpus = corpus();

  c.bench_function("intern/mutex_8_threads", |b| {
    b.iter(|| {
      let interner = Mutex::new(Interner::new());
      let chunk = TOTAL / THREADS;

      std::thread::scope(|scope| {
        for t in 0..THREADS {
          let slice = &corpus[t * chunk..(t + 1) * chunk];
          let shared = &interner;

          scope.spawn(move || {
            for s in slice {
              black_box(shared.lock().unwrap().intern(s));
            }
          });
        }
      });
    })
  });
}

fn sharded_16(c: &mut Criterion) {
  let corpus = corpus();

  c.bench_function("intern/sharded_16", |b| {
    b.iter(|| {
      let shards: Vec<Mutex<Interner>> =
        (0..SHARDS).map(|_| Mutex::new(Interner::new())).collect();
      let chunk = TOTAL / THREADS;

      std::thread::scope(|scope| {
        for t in 0..THREADS {
          let slice = &corpus[t * chunk..(t + 1) * chunk];
          let shards = &shards;

          scope.spawn(move || {
            for s in slice {
              // FNV-1a shard pick — any stable hash works; the
              // point is contention spread, not distribution
              // quality.
              let mut hash = 0xcbf2_9ce4_8422_2325u64;

              for &byte in s.as_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
              }

              let shard = (hash as usize) % SHARDS;

              black_box(shards[shard].lock().unwrap().intern(s));
            }
          });
        }
      });
    })
  });
}

fn per_thread_remap(c: &mut Criterion) {
  let corpus = corpus();

  c.bench_function("intern/per_thread_remap", |b| {
    b.iter(|| {
      let chunk = TOTAL / THREADS;

      // Wave: every thread interns its slice locally and keeps
      // the symbol stream (what a parsed file would hold).
      let locals: Vec<(Interner, Vec<Symbol>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..THREADS)
          .map(|t| {
            let slice = &corpus[t * chunk..(t + 1) * chunk];

            scope.spawn(move || {
              let mut local = Interner::new();
              let symbols: Vec<Symbol> =
                slice.iter().map(|s| local.intern(s)).collect();

              (local, symbols)
            })
          })
          .collect();

        handles.into_iter().map(|h| h.join().unwrap()).collect()
      });

      // Merge: the sequential tail a parse wave pays — global
      // re-intern of each local's strings plus a per-file remap
      // of the symbol stream.
      let mut global = Interner::new();

      for (local, symbols) in locals {
        let remap: Vec<Symbol> = (0..local.len() as u32)
          .map(|i| global.intern(local.get(Symbol::new(i))))
          .collect();

        for sym in symbols {
          black_box(remap[sym.as_u32() as usize]);
        }
      }
    })
  });
}

criterion_group!(
  benches,
  single_thread,
  mutex_8_threads,
  sharded_16,
  per_thread_remap
);
criterion_main!(benches);
