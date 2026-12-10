//! Reactivity micro-benchmarks — the fine-grained headline.
//!
//! - `refresh/one_slot/N` vs `refresh/all_slots/N`: writing one
//!   of N bound labels is flat (the dirty refresh walks only the
//!   written slot's commands), while the old walk-all grows with
//!   N. The O(1)-vs-O(N) split made visible.
//! - `reconcile/mutate_one/N`: the keyed diff for a single-item
//!   change — a cheap linear scan producing a constant (2-edit)
//!   script regardless of N.
//! - `computed_dispatch/{scan,csr}/N`: the CSR reverse-index vs the
//!   current `dep_slots` linear scan for computed `{expr}`
//!   dispatch, swept over N to locate the crossover K.

use criterion::{
  BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main,
};

use zo_runtime_render::aot::ComputedBindingDecoded;
use zo_runtime_render::reactive::{
  BindingGraph, BindingRef, DirtyCommands, RefreshTarget, reconcile_list,
  refresh_dirty,
};
use zo_ui_protocol::UiCommand;

use std::hint::black_box;

/// N text commands, each bound 1:1 to its own state slot.
fn labels(n: usize) -> (BindingGraph, Vec<UiCommand>) {
  let edges: Vec<(u32, BindingRef)> = (0..n as u32)
    .map(|i| (i, BindingRef::Text { cmd_idx: i }))
    .collect();
  let cmds = (0..n).map(|i| UiCommand::Text(i.to_string())).collect();

  (BindingGraph::from_edges(n, &edges), cmds)
}

fn bench_refresh(c: &mut Criterion) {
  let mut group = c.benchmark_group("refresh");

  for n in [10usize, 100, 1000] {
    let (graph, base) = labels(n);
    let one = vec![(n / 2) as u32];
    let all: Vec<u32> = (0..n as u32).collect();

    // One slot written — flat as N grows. The dirty-set is allocated in
    // the untimed setup so the timed routine is just the O(1) walk.
    group.bench_with_input(BenchmarkId::new("one_slot", n), &n, |b, _| {
      b.iter_batched(
        || (base.clone(), DirtyCommands::with_capacity(n)),
        |(mut cmds, mut out)| {
          refresh_dirty(
            &graph,
            &one,
            &[],
            RefreshTarget::template(&mut cmds, &mut out),
            |slot| Some(format!("v{slot}")),
          );

          black_box(&out);
        },
        BatchSize::SmallInput,
      );
    });

    // Every slot written — the walk-all baseline, grows with N.
    group.bench_with_input(BenchmarkId::new("all_slots", n), &n, |b, _| {
      b.iter_batched(
        || (base.clone(), DirtyCommands::with_capacity(n)),
        |(mut cmds, mut out)| {
          refresh_dirty(
            &graph,
            &all,
            &[],
            RefreshTarget::template(&mut cmds, &mut out),
            |slot| Some(format!("v{slot}")),
          );

          black_box(&out);
        },
        BatchSize::SmallInput,
      );
    });
  }

  group.finish();
}

fn bench_reconcile(c: &mut Criterion) {
  let mut group = c.benchmark_group("reconcile");

  for n in [10usize, 100, 1000] {
    let old: Vec<u32> = (0..n as u32).collect();
    let mut new = old.clone();

    new[n / 2] = u32::MAX;

    group.bench_with_input(BenchmarkId::new("mutate_one", n), &n, |b, _| {
      b.iter(|| black_box(reconcile_list(black_box(&old), black_box(&new))));
    });
  }

  group.finish();
}

/// CSR reverse-index vs the `dep_slots` linear scan for computed
/// `{expr}` dispatch, swept over binding count N to locate the
/// crossover K.
///
/// Setup: N computed bindings, each reading one distinct slot
/// (slot i drives binding i). A single event writes one slot, so
/// exactly one binding recomputes — the "big component, one cell
/// changed" case. Both arms run the identical recompute stub, so
/// the timed delta is pure dispatch: `scan` (the production path)
/// tests every binding's deps against `written`, O(N); `csr`
/// indexes straight to `targets(slot)`, O(affected). Below K the
/// scan's straight-line loop beats the CSR offset lookup; above K
/// its linear cost dominates and CSR wins.
fn bench_dispatch(c: &mut Criterion) {
  let mut group = c.benchmark_group("computed_dispatch");

  for n in [1usize, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024] {
    let dirty_slot = (n / 2) as u32;
    // One written slot — the real `should_fire` probes this Vec.
    let written = vec![dirty_slot];

    // dep_slots arm — the real decoded binding, scanned in full.
    let scan: Vec<ComputedBindingDecoded> = (0..n as u32)
      .map(|i| ComputedBindingDecoded {
        cmd_idx: i as usize,
        code_ptr: 0,
        dep_slots: vec![i],
      })
      .collect();

    // CSR arm — the real reverse index over Computed edges.
    let edges: Vec<(u32, BindingRef)> = (0..n as u32)
      .map(|i| {
        (
          i,
          BindingRef::Computed {
            cmd_idx: i,
            computed_id: i,
          },
        )
      })
      .collect();
    let graph = BindingGraph::from_edges(n, &edges);

    group.bench_with_input(BenchmarkId::new("scan", n), &n, |b, _| {
      let mut values = vec![0u64; n];

      b.iter(|| {
        for binding in &scan {
          if binding.dep_slots.iter().any(|s| written.contains(s)) {
            values[binding.cmd_idx] =
              black_box(binding.cmd_idx as u64 * 2 + dirty_slot as u64);
          }
        }

        black_box(&values);
      });
    });

    group.bench_with_input(BenchmarkId::new("csr", n), &n, |b, _| {
      let mut values = vec![0u64; n];

      b.iter(|| {
        for &slot in &written {
          for target in graph.targets(slot) {
            if let BindingRef::Computed { computed_id, .. } = target {
              let id = *computed_id as usize;

              values[id] = black_box(id as u64 * 2 + slot as u64);
            }
          }
        }

        black_box(&values);
      });
    });
  }

  group.finish();
}

criterion_group!(benches, bench_refresh, bench_reconcile, bench_dispatch);
criterion_main!(benches);
