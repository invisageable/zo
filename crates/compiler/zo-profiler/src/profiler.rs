use crate::quotes::QUOTES;

use zo_buffer::Buffer;

use rustc_hash::FxHashMap as HashMap;

use std::time::{Duration, Instant};

/// A profiler for tracking compilation phases.
#[derive(Debug, Clone)]
pub struct Profiler {
  /// The zimes for each phase.
  phase_times: HashMap<String, Duration>,
  /// Accumulated durations for sub-phases (`parent:child`).
  /// Kept out of `phase_times` so `total_time` — and the
  /// untracked line derived from it — never double-counts
  /// work already inside a parent phase.
  sub_phase_times: HashMap<String, Duration>,
  /// The start times for active phases.
  active_phases: HashMap<String, Instant>,
  /// The total lines processed.
  total_lines: usize,
  /// The output file generated.
  output: String,
  /// Number of tokens processed.
  tokens_count: usize,
  /// Number of nodes parsed.
  nodes_count: usize,
  /// Number of nodes annotated.
  inferences_count: usize,
  /// Number of modules the resolver compiled.
  modules_count: usize,
  /// Number of code artifacts generated.
  artifacts_count: usize,
  /// Number of artifacts linked.
  artifacts_linked: usize,
  /// Wall-clock start, set when the first phase begins.
  wall_start: Option<Instant>,
}

impl Profiler {
  /// Create a new profiler.
  pub fn new() -> Self {
    Self {
      phase_times: HashMap::default(),
      sub_phase_times: HashMap::default(),
      active_phases: HashMap::default(),
      total_lines: 0,
      output: "".into(),
      tokens_count: 0,
      nodes_count: 0,
      inferences_count: 0,
      modules_count: 0,
      artifacts_count: 0,
      artifacts_linked: 0,
      wall_start: None,
    }
  }

  /// Adds a new start timing a phase.
  pub fn start_phase(&mut self, phase_name: &str) {
    // The first phase marks the start of compilation — anchor the
    // wall clock here so work outside any phase still counts.
    self.wall_start.get_or_insert_with(Instant::now);
    self.active_phases.insert(phase_name.into(), Instant::now());
  }

  /// Adds a new end timing a phase. Durations accumulate, so a
  /// phase spanned once per file (or per module) reports its sum.
  pub fn end_phase(&mut self, phase_name: &str) {
    if let Some(start_time) = self.active_phases.remove(phase_name) {
      let duration = start_time.elapsed();

      *self.phase_times.entry(phase_name.into()).or_default() += duration;
    }
  }

  /// Starts timing a sub-phase (`parent:child`) — a span nested
  /// inside an already-running phase, reported under it.
  pub fn start_sub_phase(&mut self, sub_phase_name: &str) {
    self
      .active_phases
      .insert(sub_phase_name.into(), Instant::now());
  }

  /// Ends a sub-phase span; durations accumulate across the many
  /// spans a per-module loop opens.
  pub fn end_sub_phase(&mut self, sub_phase_name: &str) {
    if let Some(start_time) = self.active_phases.remove(sub_phase_name) {
      let duration = start_time.elapsed();

      *self
        .sub_phase_times
        .entry(sub_phase_name.into())
        .or_default() += duration;
    }
  }

  /// The `(name, duration)` sub-phases of `parent`, largest first —
  /// the cost buckets the summary renders under the parent's line.
  pub fn sub_phases_of(&self, parent: &str) -> Vec<(&str, Duration)> {
    let prefix = format!("{parent}:");
    let mut subs: Vec<(&str, Duration)> = self
      .sub_phase_times
      .iter()
      .filter(|(name, _)| name.starts_with(&prefix))
      .map(|(name, duration)| (name.as_str(), *duration))
      .collect();

    subs.sort_by_key(|(_, duration)| std::cmp::Reverse(*duration));
    subs
  }

  /// Gets the duration for a specific phase.
  pub fn phase_time(&self, phase_name: &str) -> Option<Duration> {
    self.phase_times.get(phase_name).copied()
  }

  /// Gets total frontend time (tokenizer + parser + resolver +
  /// analyzer).
  pub fn frontend_time(&self) -> Duration {
    let tokenizer = self.phase_time("tokenizer").unwrap_or(Duration::ZERO);
    let parser = self.phase_time("parser").unwrap_or(Duration::ZERO);
    let resolver = self.phase_time("resolver").unwrap_or(Duration::ZERO);
    let analyzer = self.phase_time("analyzer").unwrap_or(Duration::ZERO);

    tokenizer + parser + resolver + analyzer
  }

  /// Gets total mid-end time (SIR→SIR passes: dce + inline +
  /// ownership).
  pub fn midend_time(&self) -> Duration {
    let dce = self.phase_time("dce").unwrap_or(Duration::ZERO);
    let inline = self.phase_time("inline").unwrap_or(Duration::ZERO);
    let ownership = self.phase_time("ownership").unwrap_or(Duration::ZERO);

    dce + inline + ownership
  }

  /// Gets total backend time (codegen phases)
  pub fn backend_time(&self) -> Duration {
    let codegen = self.phase_time("codegen").unwrap_or(Duration::ZERO);
    let linker = self.phase_time("linker").unwrap_or(Duration::ZERO);

    codegen + linker
  }

  /// Gets the summed time of all measured phases.
  pub fn total_time(&self) -> Duration {
    self.phase_times.values().sum()
  }

  /// Gets wall-clock compile time, from the first phase to now.
  pub fn wall_time(&self) -> Duration {
    match self.wall_start {
      Some(start) => start.elapsed(),
      None => self.total_time(),
    }
  }

  /// Format time duration with appropriate unit
  fn format_time(&self, duration: Duration) -> String {
    let nanos = duration.as_nanos();
    let micros = nanos as f64 / 1000.0;

    if micros < 1000.0 {
      format!("{micros:.3} μs")
    } else if micros < 1_000_000.0 {
      format!("{:.3} ms", duration.as_secs_f64() * 1000.0)
    } else {
      format!("{:.6} {}", duration.as_secs_f64(), "seconds")
    }
  }

  /// Format percentage with one decimal place
  fn format_percent(&self, percent: f64) -> String {
    format!("{percent:.1}")
  }

  /// Format speed with appropriate unit (LoC/s, K LoC/s, M LoC/s)
  fn format_speed(&self, speed: f64) -> String {
    if speed >= 1_000_000.0 {
      format!("{:.2}M", speed / 1_000_000.0)
    } else if speed >= 1000.0 {
      format!("{:.2}K", speed / 1000.0)
    } else {
      format!("{speed:.2}")
    }
  }

  fn percentage(&self, current_time: Duration, total_secs: f64) -> f64 {
    if total_secs > 0.0 {
      (current_time.as_secs_f64() / total_secs) * 100.0
    } else {
      0.0
    }
  }

  /// Sets the total number of lines processed.
  pub fn set_total_lines(&mut self, lines: usize) {
    self.total_lines = lines;
  }

  /// Adds lines to the total count.
  pub fn add_lines(&mut self, lines: usize) {
    self.total_lines += lines;
  }

  pub fn set_output(&mut self, output: String) {
    self.output = output;
  }

  /// Sets the number of tokens processed.
  pub fn set_tokens_count(&mut self, count: usize) {
    self.tokens_count = count;
  }

  /// Sets the number of tokens processed.
  pub fn set_nodes_count(&mut self, count: usize) {
    self.nodes_count = count;
  }

  /// Sets the number of symbols analyzed.
  pub fn set_inferences_count(&mut self, count: usize) {
    self.inferences_count = count;
  }

  /// Sets the number of modules the resolver compiled.
  pub fn set_modules_count(&mut self, count: usize) {
    self.modules_count = count;
  }

  /// Sets the number of artifacts generated.
  pub fn set_artifacts_count(&mut self, count: usize) {
    self.artifacts_count = count;
  }

  /// Sets the number of artifacts linked.
  pub fn set_artifacts_linked(&mut self, count: usize) {
    self.artifacts_linked = count;
  }

  /// Sets the number of artifacts linked.
  pub fn quote(&self) -> &str {
    let index = fastrand::usize(0..QUOTES.len());

    QUOTES[index]
  }

  /// Prints the profiling summary — zo's Cargo-style build
  /// status — to stderr.
  ///
  /// @note — `_use_colors` is the human-channel color decision,
  /// threaded for the banner's styling. The banner is plain text,
  /// so it is unused; the wiring keeps the color-suppression
  /// contract ready for when the banner gains color.
  pub fn summary(&self, target_name: &str, _use_colors: bool) {
    let mut buffer = Buffer::new();

    buffer.newline();
    buffer.str("[zo] lines processed (including blank lines and comments) — ");
    buffer.u32(self.total_lines as u32);
    buffer.str(".");
    buffer.newline();
    buffer.str("│");
    buffer.newline();

    let quote = self.quote();

    buffer.str("├── ");
    buffer.str(quote);
    buffer.newline();
    buffer.str("│");
    buffer.newline();

    let total_time = self.wall_time();
    let total_secs = total_time.as_secs_f64();
    let frontend_time = self.frontend_time();
    let percentage = self.percentage(frontend_time, total_secs);

    buffer.str("├── ✓ [zo@front-end] time — ");
    buffer.str(&self.format_time(frontend_time));
    buffer.str(" (");
    buffer.str(&self.format_percent(percentage));
    buffer.str("%).");
    buffer.newline();

    if let Some(tokenizer_time) = self.phase_time("tokenizer") {
      let percentage = self.percentage(tokenizer_time, total_secs);

      buffer.str("│   ├── ⏺ [zo@tokenizer] time — ");
      buffer.str(&self.format_time(tokenizer_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      if self.tokens_count > 0 {
        buffer.str("│   │   └── ⏺ processed — ");
        buffer.u32(self.tokens_count as u32);
        buffer.str(" tokens.");
        buffer.newline();
      }
    }

    if let Some(parser_time) = self.phase_time("parser") {
      let percentage = self.percentage(parser_time, total_secs);

      buffer.str("│   ├── ⏺ [zo@parser] time — ");
      buffer.str(&self.format_time(parser_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      if self.nodes_count > 0 {
        buffer.str("│   │   └── ⏺ parsed — ");
        buffer.u32(self.nodes_count as u32);
        buffer.str(" nodes.");
        buffer.newline();
      }
    }

    if let Some(resolver_time) = self.phase_time("resolver") {
      let percentage = self.percentage(resolver_time, total_secs);

      buffer.str("│   ├── ⏺ [zo@resolver] time — ");
      buffer.str(&self.format_time(resolver_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      let subs = self.sub_phases_of("resolver");

      for (index, (name, duration)) in subs.iter().enumerate() {
        let is_last = index + 1 == subs.len() && self.modules_count == 0;

        buffer.str(if is_last {
          "│   │   └── ⏺ [zo@"
        } else {
          "│   │   ├── ⏺ [zo@"
        });
        buffer.str(name);
        buffer.str("] time — ");
        buffer.str(&self.format_time(*duration));
        buffer.str(" (");
        buffer
          .str(&self.format_percent(self.percentage(*duration, total_secs)));
        buffer.str("%).");
        buffer.newline();
      }

      if self.modules_count > 0 {
        buffer.str("│   │   └── ⏺ compiled — ");
        buffer.u32(self.modules_count as u32);
        buffer.str(" modules.");
        buffer.newline();
      }
    }

    if let Some(analyzer_time) = self.phase_time("analyzer") {
      let percentage = self.percentage(analyzer_time, total_secs);

      buffer.str("│   └── ⏺ [zo@analyzer] time — ");
      buffer.str(&self.format_time(analyzer_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      if self.inferences_count > 0 {
        buffer.str("│       └── ⏺ annotated — ");
        buffer.u32(self.inferences_count as u32);
        buffer.str(" nodes.");
        buffer.newline();
      }
    }

    let midend_time = self.midend_time();

    if midend_time > Duration::ZERO {
      let percentage = self.percentage(midend_time, total_secs);

      buffer.str("├── ✓ [zo@mid-end] time — ");
      buffer.str(&self.format_time(midend_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      let passes = [
        ("dce", "│   ├── ⏺ [zo@dce] time — "),
        ("inline", "│   ├── ⏺ [zo@inline] time — "),
        ("ownership", "│   └── ⏺ [zo@ownership] time — "),
      ];

      for (name, branch) in passes {
        if let Some(pass_time) = self.phase_time(name) {
          buffer.str(branch);
          buffer.str(&self.format_time(pass_time));
          buffer.str(" (");
          buffer
            .str(&self.format_percent(self.percentage(pass_time, total_secs)));
          buffer.str("%).");
          buffer.newline();
        }
      }
    }

    let backend_time = self.backend_time();
    let percentage = self.percentage(backend_time, total_secs);

    buffer.str("├── ✓ [zo@back-end] time — ");
    buffer.str(&self.format_time(backend_time));
    buffer.str(" (");
    buffer.str(&self.format_percent(percentage));
    buffer.str("%).");
    buffer.newline();

    if let Some(codegen_time) = self.phase_time("codegen") {
      let percentage = self.percentage(codegen_time, total_secs);

      buffer.str("│   ├── ⏺ [zo@codegen:");
      buffer.str(target_name);
      buffer.str("] time — ");
      buffer.str(&self.format_time(codegen_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      if self.artifacts_count > 0 {
        buffer.str("│   │   └── ⏺ generated — ");
        buffer.u32(self.artifacts_count as u32);
        buffer.str(" artifacts.");
        buffer.newline();
      }
    }

    if let Some(linker_time) = self.phase_time("linker") {
      let percentage = self.percentage(linker_time, total_secs);

      buffer.str("│   └── ⏺ [zo@linker] time — ");
      buffer.str(&self.format_time(linker_time));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();

      if self.artifacts_linked > 0 {
        buffer.str("│       └── ⏺ linked — ");
        buffer.u32(self.artifacts_linked as u32);
        buffer.str(" files.");
        buffer.newline();
      }
    }

    let untracked = total_time.saturating_sub(self.total_time());

    if untracked > Duration::from_micros(1) {
      let percentage = self.percentage(untracked, total_secs);

      buffer.str("├── ⏺ [zo@untracked] time — ");
      buffer.str(&self.format_time(untracked));
      buffer.str(" (");
      buffer.str(&self.format_percent(percentage));
      buffer.str("%).");
      buffer.newline();
    }

    buffer.str("└── ✓ [zo@total] time — ");
    buffer.str(&self.format_time(total_time));
    buffer.str(" (100.0%).");
    buffer.newline();
    buffer.newline();

    let speed = self.total_lines as f64 / total_secs;

    buffer.str("⚡ speed: ");
    buffer.str(&self.format_speed(speed));
    buffer.str(" LoC/s.");
    buffer.newline();
    buffer.newline();

    eprint!("{}", String::from_utf8_lossy(&buffer.finish()));
  }
}

impl Default for Profiler {
  fn default() -> Self {
    Self::new()
  }
}
