//! Shared layout solve: `&[UiCommand]` → `(cmd_idx, Rect)` via Taffy.
//!
//! Every native runtime (egui, UIKit, Android later) calls this so
//! geometry is identical across targets; only the placement of native
//! widgets at the solved rects differs per target. Web keeps emitting
//! HTML/CSS and the browser lays out — Taffy just mirrors that spec.
//!
//! Containers become geometry-only Taffy nodes; only the leaves a
//! runtime actually paints (buttons, free text, images, inputs,
//! text tags) carry a `(cmd_index, NodeId)` entry. Text is measured
//! by a deterministic, font-free closure so the boxes match exactly
//! on every platform (swap for a `cosmic-text` shaper when tight
//! glyph metrics are needed — a separate plan).

use crate::aot::MovedItems;
use crate::reactive::DirtyCommands;

use zo_ui_protocol::style::{
  Align, AlignSelf, ComputedStyle, Display, Edges, FlexDirection, FlexWrap,
  Justify, Material, Overflow, Size, StylePatch, cascade, css,
};
use zo_ui_protocol::{Attr, ElementTag, UiCommand};

use rustc_hash::FxHashMap as HashMap;
use taffy::style_helpers::{length, percent};
use taffy::{
  AlignItems, AvailableSpace, Dimension, Display as TaffyDisplay,
  FlexDirection as TaffyFlexDirection, FlexWrap as TaffyFlexWrap,
  JustifyContent, LengthPercentage, LengthPercentageAuto, NodeId,
  Overflow as TaffyOverflow, Point as TaffyPoint, Rect as TaffyRect,
  Size as TaffySize, Style as TaffyStyle, TaffyTree, compute_leaf_layout,
};

/// Default image side when an `<img>` declares no dimensions, matching
/// the egui renderer's fallback.
const IMAGE_FALLBACK: f32 = 256.0;

/// Default width given to a text `<input>`/`<textarea>` leaf; its
/// height falls out of the line measure.
const INPUT_WIDTH: f32 = 180.0;

/// Default box of a `<progress>` gauge leaf — browsers render
/// roughly a 160×16 bar; egui's `ProgressBar` fills whatever box
/// it is given.
const PROGRESS_WIDTH: f32 = 160.0;
const PROGRESS_HEIGHT: f32 = 16.0;

/// Intrinsic box for a checkbox / radio leaf (`<input
/// type="checkbox|radio">`). The native control (egui checkbox,
/// `UISwitch`/radio `UIButton`) draws inside this; without an
/// explicit size the leaf measures from its empty text to ~0 and
/// the drawn control overflows into its siblings.
const TOGGLE_WIDTH: f32 = 52.0;
const TOGGLE_HEIGHT: f32 = 32.0;

/// Intrinsic box for a `<select>` leaf (egui `ComboBox` /
/// `UISegmentedControl`). Width is generous enough for a few
/// options; height matches the other controls' line box.
const SELECT_WIDTH: f32 = 200.0;
const SELECT_HEIGHT: f32 = 32.0;

/// Solved box for one command, in the root's coordinate space.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
  pub x: f32,
  pub y: f32,
  pub width: f32,
  pub height: f32,
}

/// Leaf payload Taffy hands back to the measure closure: the text to
/// size and the style that governs its font + padding.
struct Leaf {
  text: String,
  style: ComputedStyle,
}

/// The enclosing context a placement records: the paintable parent
/// (retained-mode runtimes reparent into it) and the nearest
/// SCROLLING ancestor (renderers chain its offset and clip through
/// every descendant).
#[derive(Clone, Copy)]
struct Enclosing {
  paint: Option<usize>,
  scroll: Option<usize>,
}

/// A built Taffy tree plus the command-index ↔ node mapping. Built
/// once per command stream and kept alive: `solve` re-runs whenever
/// the viewport changes, and `reconcile` folds a new command stream
/// into the existing tree so a retained-mode runtime (UIKit, …)
/// updates only what changed instead of rebuilding every widget.
pub struct LayoutTree {
  tree: TaffyTree<Leaf>,
  root: NodeId,
  /// `nodes[i]` is the Taffy node for `commands[cmd_index[i]]`. Only
  /// placed leaves (Element-leaf / free Text) get an entry; the four
  /// side tables below stay parallel to it.
  cmd_index: Vec<usize>,
  nodes: Vec<NodeId>,
  /// Resolved style per placed leaf — kept so `reconcile` can rebuild
  /// a leaf's measure context when its text changes.
  styles: Vec<ComputedStyle>,
  /// The author patch per placed leaf (`EMPTY` when no rule targets
  /// it). Its `Some` fields tell a runtime which declared properties
  /// to paint over a native widget's defaults.
  authors: Vec<StylePatch>,
  /// Interaction-state patches per placement, parallel to `authors`.
  /// The renderer overlays the patch matching the element's current
  /// state (hover/active/focus/disabled) at paint time.
  interactions: Vec<InteractionAuthors>,
  /// The enclosing paintable container per placed leaf, as a placement
  /// index into this same parallel order (`None` for a leaf that sits
  /// directly on the root). A retained-mode runtime that nests glass
  /// (UIKit: a child must live in the effect view's `contentView` so
  /// the glass composites it) reads this to reparent; a flat runtime
  /// (egui) ignores it.
  parents: Vec<Option<usize>>,
  /// Nearest scrolling ancestor per placement (a placement index),
  /// `None` when no ancestor clips or scrolls. Ancestors precede
  /// descendants in placement order, so renderers fold offset and
  /// clip chains in one forward pass.
  scroll_ancestors: Vec<Option<usize>>,
  /// Solved content extent per placement — Taffy's scrollable
  /// overflow rect re-based to the border-box origin — refreshed
  /// by every `solve`. A scroll container's overhang is
  /// `content − box`; everything else reads as its box.
  content_sizes: Vec<(f32, f32)>,
  /// Last text per placed leaf, diffed against the next stream.
  texts: Vec<String>,
  /// The command stream this tree was built from. `reconcile`
  /// compares a new stream against it to decide fast-path vs rebuild.
  source: Vec<UiCommand>,
  /// The stylesheet image catalog: `images[id]` is the URL for a
  /// `background_image` handle on any resolved `ComputedStyle`.
  images: Vec<String>,
  /// The resolved `body` style — the root container's backdrop
  /// (`background-image` / `background`) when the program declares one.
  root_style: ComputedStyle,
}

/// One list item to splice into a live [`LayoutTree`]: the command
/// range to read, the placement + list node to clone shape from, and
/// where in the list it lands. Shared by the tail-append and mid-list
/// insert fast paths.
struct ItemSplice<'a> {
  /// First command of the item (its container `Element`).
  cursor: usize,
  /// One past the last command the splice may read.
  end: usize,
  /// The post-splice command stream the new item is read from.
  commands: &'a [UiCommand],
  /// Placement whose resolved shape the new item clones.
  anchor: usize,
  /// The list container the new item attaches under.
  list_node: NodeId,
  /// The Taffy style cloned onto the new item's container.
  item_style: &'a TaffyStyle,
  /// Child index within `list_node` — `None` appends at the tail.
  child_index: Option<usize>,
}

impl LayoutTree {
  /// Build the tree. Top-level siblings (fragment children) hang off a
  /// synthetic root flex container sized to the viewport in `solve`.
  pub fn build(commands: &[UiCommand]) -> Self {
    let (author, images) = collect_author(commands);

    // The container backdrop comes from the `body` rule (image or
    // colour); resolve it before `author` moves into the builder.
    let body_style = cascade::resolve(
      "body",
      css::author_patch(&author, "body").as_ref(),
      None,
    );

    let mut builder = Builder::new(author);
    let children = builder.children(
      commands,
      Enclosing {
        paint: None,
        scroll: None,
      },
      ComputedStyle::ROOT,
    );

    // Synthetic root: just another container, styled by `body`'s
    // cascaded rule — the browser contract. Direction follows the
    // block/inline emulation unless `body` declares flex; justify and
    // align default to Start/Stretch from `ComputedStyle::ROOT`, so
    // nothing centers unless an author writes it. Body's margin
    // folds into root padding — a browser insets body content the
    // same way, and a margin on the outermost node has no parent to
    // act in.
    let mut root_css = body_style;

    root_css.padding = Edges {
      top: root_css.padding.top + root_css.margin.top,
      right: root_css.padding.right + root_css.margin.right,
      bottom: root_css.padding.bottom + root_css.margin.bottom,
      left: root_css.padding.left + root_css.margin.left,
    };
    root_css.margin = Edges::ZERO;

    let direction = container_direction(&root_css, commands, 0);
    let mut root_style = to_taffy(&root_css, direction);

    root_style.size = percent(1.0_f32);

    let root = builder
      .tree
      .new_with_children(root_style, &children)
      .expect("taffy root");

    Self {
      tree: builder.tree,
      root,
      cmd_index: builder.cmd_index,
      nodes: builder.nodes,
      styles: builder.styles,
      authors: builder.authors,
      interactions: builder.interactions,
      parents: builder.parents,
      scroll_ancestors: builder.scroll_ancestors,
      content_sizes: Vec::new(),
      texts: builder.texts,
      source: commands.to_vec(),
      images,
      root_style: body_style,
    }
  }

  /// Fold a new command stream into this tree without rebuilding it.
  ///
  /// When the new stream is structurally identical (same elements in
  /// the same order — only text/attribute content differs), this is
  /// the fast path: each changed leaf's measure context is swapped in
  /// place (which dirties just that node), and the changed
  /// `(placement index, new text)` pairs are returned so the runtime
  /// repaints only those widgets. A following `solve` re-lays out
  /// incrementally — Taffy reuses every clean subtree.
  ///
  /// Returns `None` when the stream changed structurally (items
  /// added/removed); the caller then rebuilds.
  pub fn reconcile(
    &mut self,
    commands: &[UiCommand],
  ) -> Option<Vec<(usize, String)>> {
    if !structurally_equal(&self.source, commands) {
      return None;
    }

    let mut changed = Vec::new();

    for i in 0..self.cmd_index.len() {
      let text = leaf_text(commands, self.cmd_index[i]);

      if text != self.texts[i] {
        self.texts[i] = text.clone();

        let leaf = Leaf {
          text: text.clone(),
          style: self.styles[i],
        };

        self
          .tree
          .set_node_context(self.nodes[i], Some(leaf))
          .expect("taffy set context");

        changed.push((i, text));
      }
    }

    self.source = commands.to_vec();

    Some(changed)
  }

  /// Patch only the placements whose source commands are dirty —
  /// the fine-grained half of [`Self::reconcile`]. The caller
  /// guarantees the dirty refresh rewrote text/attrs in place (no
  /// structural edits), so neither the structural scan nor the
  /// full-stream clone happens here: cost is O(dirty), not O(N).
  /// Returns the touched placements as `(placement, new_text)`.
  pub fn apply_dirty(
    &mut self,
    dirty: &DirtyCommands,
    commands: &[UiCommand],
  ) -> Vec<(usize, String)> {
    let mut changed = Vec::new();

    dirty.for_each_set(|cmd| {
      let cmd = cmd as usize;

      // Map the dirty command to its placement: an exact
      // `cmd_index` hit is a free-text leaf; otherwise the dirty
      // index is a text/attr command inside the preceding
      // placement's region. `cmd_index` is ascending (built in
      // walk order), so partition_point finds it.
      let at = self.cmd_index.partition_point(|&idx| idx <= cmd);

      if at == 0 {
        return;
      }

      let placement = at - 1;
      let source_idx = self.cmd_index[placement];
      let text = leaf_text(commands, source_idx);

      if text != self.texts[placement] {
        self.texts[placement] = text.clone();

        let leaf = Leaf {
          text: text.clone(),
          style: self.styles[placement],
        };

        self
          .tree
          .set_node_context(self.nodes[placement], Some(leaf))
          .expect("taffy set context");

        changed.push((placement, text));
      } else if matches!(commands.get(cmd), Some(UiCommand::Element { .. }))
        && changed.last().map(|(p, _)| *p) != Some(placement)
      {
        // An attr-only patch (`value`, `class`) moves no text but
        // the view must still repaint the widget. Geometry is
        // text-driven, so no Taffy re-measure.
        changed.push((placement, text));
      }

      // Keep `source` in sync entry-wise — the next structural
      // comparison must see the patched stream without paying a
      // full-stream clone per event.
      if cmd < self.source.len() {
        self.source[cmd] = commands[cmd].clone();
      }
    });

    changed
  }

  /// Build one recipe item's Taffy subtree from `commands[cursor..end)`,
  /// clone `anchor`'s placement shape into the parallel side tables,
  /// and attach the item under `list_node` — at `child_index`
  /// (mid-list insert) or the end (`None`, tail append). Recipe items
  /// are homogeneous, so cloning the anchor's container style and leaf
  /// style rows is exact. Returns the cursor past the item, or `None`
  /// when the item is deeper than the two-node shape the fast path
  /// mirrors (the caller then rebuilds).
  fn splice_list_item(&mut self, splice: ItemSplice<'_>) -> Option<usize> {
    let ItemSplice {
      cursor,
      end,
      commands,
      anchor,
      list_node,
      item_style,
      child_index,
    } = splice;

    // Each item group: a container Element, its text content, its
    // EndElement. Anything deeper than the anchor's two-node shape
    // bails to the rebuild.
    let UiCommand::Element { tag, .. } = &commands[cursor] else {
      return None;
    };

    if is_leaf_tag(tag) {
      return None;
    }

    // The text content up to the matching EndElement.
    let text = collapse_text(commands, cursor + 1);
    let text_idx = cursor + 1;
    let mut depth = 1usize;
    let mut cursor = cursor + 1;

    while cursor < end && depth > 0 {
      match &commands[cursor] {
        UiCommand::Element {
          self_closing: false,
          ..
        } => return None,
        UiCommand::EndElement => depth -= 1,
        _ => {}
      }

      cursor += 1;
    }

    let style = self.styles[anchor];
    let leaf = Leaf {
      text: text.clone(),
      style,
    };
    let taffy_leaf_style = TaffyStyle {
      margin: edges_to_margin(&style),
      size: TaffySize {
        width: Dimension::auto(),
        height: Dimension::auto(),
      },
      ..Default::default()
    };

    let leaf_node = self
      .tree
      .new_leaf_with_context(taffy_leaf_style, leaf)
      .expect("taffy leaf");
    let item_node = self
      .tree
      .new_with_children(item_style.clone(), &[leaf_node])
      .expect("taffy item");

    match child_index {
      Some(index) => self
        .tree
        .insert_child_at_index(list_node, index, item_node)
        .expect("taffy insert child"),
      None => self
        .tree
        .add_child(list_node, item_node)
        .expect("taffy child"),
    }

    self.cmd_index.push(text_idx);
    self.nodes.push(leaf_node);
    self.styles.push(style);
    self.authors.push(self.authors[anchor]);
    self.interactions.push(self.interactions[anchor].clone());
    self.parents.push(self.parents[anchor]);
    self.texts.push(text);

    Some(cursor)
  }

  /// Append a list's tail items without rebuilding the tree — the
  /// push fast path. Each new item clones the ANCHOR item's shape
  /// (the last existing item): its container node's Taffy style and
  /// its text leaf's resolved style rows. Placements after the splice
  /// shift their command indices; `source` splices the new commands
  /// in. Returns the new placement indices, or `None` when the shape
  /// disqualifies the fast path (no existing item to anchor on, or an
  /// item too deep to mirror) — the caller falls back to a rebuild.
  pub fn append_list_items(
    &mut self,
    at: usize,
    added: usize,
    commands: &[UiCommand],
  ) -> Option<std::ops::Range<usize>> {
    // The anchor: the placement of the last existing item's text
    // leaf — the one whose command sits immediately before the
    // splice. Its parent node is the item container (`<li>`),
    // whose parent is the list container (`<ul>`).
    let anchor = (0..self.cmd_index.len())
      .rev()
      .find(|&i| self.cmd_index[i] < at)?;

    let anchor_item = self.tree.parent(self.nodes[anchor])?;
    let list_node = self.tree.parent(anchor_item)?;
    let item_style = self.tree.style(anchor_item).ok()?.clone();

    // Shift downstream placements past the splice point.
    for idx in self.cmd_index.iter_mut() {
      if *idx >= at {
        *idx += added;
      }
    }

    let first_new = self.cmd_index.len();
    let mut cursor = at;

    while cursor < at + added {
      cursor = self.splice_list_item(ItemSplice {
        cursor,
        end: at + added,
        commands,
        anchor,
        list_node,
        item_style: &item_style,
        child_index: None,
      })?;
    }

    self
      .source
      .splice(at..at, commands[at..at + added].iter().cloned());

    Some(first_new..self.cmd_index.len())
  }

  /// Drop a list's removed items without rebuilding the tree — the
  /// inverse of `append_list_items`. Detaches each removed item's
  /// Taffy subtree (the placed leaf's parent is the item container),
  /// drops its parallel side-table rows, shifts downstream command
  /// indices back over the gap, and splices the removed commands out of
  /// `source`. `at`/`removed` are command-space, mirroring
  /// `append_list_items`. Returns the dropped placement range so the
  /// view layer detaches exactly those item views; `None` when nothing
  /// is placed in the range (the caller rebuilds).
  pub fn remove_list_item(
    &mut self,
    at: usize,
    removed: usize,
  ) -> Option<std::ops::Range<usize>> {
    let first = self.cmd_index.partition_point(|&idx| idx < at);
    let end = self.cmd_index.partition_point(|&idx| idx < at + removed);

    if first == end {
      return None;
    }

    // Detach each item's subtree bottom-up: the placed leaf first, then
    // its item container — Taffy's `remove` detaches a node from its
    // parent but leaves children as roots, so both must go.
    for placement in first..end {
      let leaf = self.nodes[placement];
      let item = self.tree.parent(leaf);

      self.tree.remove(leaf).expect("taffy remove leaf");

      if let Some(item) = item {
        self.tree.remove(item).expect("taffy remove item");
      }
    }

    self.cmd_index.drain(first..end);
    self.nodes.drain(first..end);
    self.styles.drain(first..end);
    self.authors.drain(first..end);
    self.interactions.drain(first..end);
    self.parents.drain(first..end);
    self.texts.drain(first..end);

    for idx in self.cmd_index.iter_mut() {
      if *idx >= at + removed {
        *idx -= removed;
      }
    }

    // `parents` holds placement indices (a glass/backdrop container per
    // leaf); the drain shifted every placement after the gap down by
    // `end - first`, so a parent pointing past it must follow.
    let shift = end - first;

    for parent in self.parents.iter_mut() {
      if let Some(p) = parent
        && *p >= end
      {
        *p -= shift;
      }
    }

    let take = (at + removed).min(self.source.len());

    if at < take {
      self.source.splice(at..take, std::iter::empty());
    }

    Some(first..end)
  }

  /// Insert a list item without rebuilding the tree — the mid-list
  /// counterpart of `append_list_items` (which handles the tail). The
  /// new item clones the shape of the item currently at the insert
  /// point (the one that shifts right) and splices its container into
  /// the list at that child index so it lays out in place. Placements
  /// at/after the splice shift their command indices up; `source`
  /// splices the new commands in. Returns the new placement range, or
  /// `None` when nothing is placed at the insert point (the caller
  /// rebuilds). New placements are pushed to the array tail (like
  /// `append_list_items`), so no side-table position shifts — only
  /// command indices move.
  pub fn insert_list_item(
    &mut self,
    at: usize,
    added: usize,
    commands: &[UiCommand],
  ) -> Option<std::ops::Range<usize>> {
    // The anchor: the item at the insert point — its text leaf is the
    // placement with the smallest command index >= `at`. Chosen by
    // value (not array order), so a prior append's unsorted
    // `cmd_index` can't mispick it.
    let anchor = (0..self.cmd_index.len())
      .filter(|&i| self.cmd_index[i] >= at)
      .min_by_key(|&i| self.cmd_index[i])?;

    let anchor_item = self.tree.parent(self.nodes[anchor])?;
    let list_node = self.tree.parent(anchor_item)?;
    let item_style = self.tree.style(anchor_item).ok()?.clone();

    // The new item lands before the anchor in the list's children, so
    // the anchor and its followers shift one slot right.
    let siblings = self.tree.children(list_node).ok()?;
    let child_index = siblings.iter().position(|&c| c == anchor_item)?;

    for idx in self.cmd_index.iter_mut() {
      if *idx >= at {
        *idx += added;
      }
    }

    let first_new = self.cmd_index.len();
    let mut cursor = at;
    let mut placed = 0usize;

    while cursor < at + added {
      cursor = self.splice_list_item(ItemSplice {
        cursor,
        end: at + added,
        commands,
        anchor,
        list_node,
        item_style: &item_style,
        child_index: Some(child_index + placed),
      })?;
      placed += 1;
    }

    self
      .source
      .splice(at..at, commands[at..at + added].iter().cloned());

    Some(first_new..self.cmd_index.len())
  }

  /// Reorder a list item without rebuilding the tree — relocate its
  /// container among the list's children and remap the shifted command
  /// indices, keeping every view (and its state) alive. `block` is the
  /// item's old and new command blocks; `commands` the post-move stream
  /// the `source` mirror tracks. Returns `Some(())` on the fast path,
  /// `None` when the item isn't placed (the caller rebuilds).
  pub fn move_list_item(
    &mut self,
    block: MovedItems,
    commands: &[UiCommand],
  ) -> Option<()> {
    let MovedItems {
      from_at,
      to_at,
      count,
    } = block;

    if from_at == to_at {
      return Some(());
    }

    // The moved item's placement: the leaf whose command sits in the
    // old block.
    let moved = (0..self.cmd_index.len()).find(|&i| {
      self.cmd_index[i] >= from_at && self.cmd_index[i] < from_at + count
    })?;
    let item = self.tree.parent(self.nodes[moved])?;
    let list_node = self.tree.parent(item)?;
    let siblings = self.tree.children(list_node).ok()?;
    let cur = siblings.iter().position(|&c| c == item)?;

    // Item-index shift = (to - from); relocate the container that many
    // slots, clamped into the list.
    let step = (to_at as isize - from_at as isize) / count as isize;
    let target = (cur as isize + step).max(0) as usize;
    let target = target.min(siblings.len().saturating_sub(1));

    self.tree.remove_child(list_node, item).ok()?;
    self
      .tree
      .insert_child_at_index(list_node, target, item)
      .ok()?;

    // Remap command indices: the moved block by (to - from); the items
    // it passed by ∓count.
    let delta = to_at as isize - from_at as isize;

    for idx in self.cmd_index.iter_mut() {
      let cmd = *idx;

      if cmd >= from_at && cmd < from_at + count {
        *idx = (cmd as isize + delta) as usize;
      } else if from_at < to_at && cmd >= from_at + count && cmd < to_at + count
      {
        *idx = cmd - count;
      } else if from_at > to_at && cmd >= to_at && cmd < from_at {
        *idx = cmd + count;
      }
    }

    // Keep `source` in step with the reordered stream for the next diff.
    if self.source.len() == commands.len() {
      self.source.clone_from_slice(commands);
    }

    Some(())
  }

  /// Insert a list item at its `index`-th position without rebuilding —
  /// the multi-edit counterpart of `insert_list_item`, robust to any
  /// position. Anchors on the item currently before the target (the
  /// `index - 1`th, insert after) or the current first item (`index`
  /// 0, insert before) so a mid, tail, or front insert all ride one
  /// path; the shape clones from that live neighbour. `at` is the new
  /// item's command block, `commands` the post-insert stream. Returns
  /// the new placement range, or `None` when no neighbour is placed
  /// (an empty list — the caller rebuilds).
  pub fn insert_list_item_general(
    &mut self,
    at: usize,
    count: usize,
    index: usize,
    commands: &[UiCommand],
  ) -> Option<std::ops::Range<usize>> {
    // Anchor: the preceding item's leaf (its command block is
    // `[at - count, at)`) for a mid/tail insert, or the current first
    // item's (`[at, at + count)`) for a front insert. Exactly one
    // placement falls in the span, so array order doesn't matter.
    let anchor = if index > 0 {
      let lo = at.saturating_sub(count);

      self.cmd_index.iter().position(|&i| i >= lo && i < at)?
    } else {
      self
        .cmd_index
        .iter()
        .position(|&i| i >= at && i < at + count)?
    };

    let anchor_item = self.tree.parent(self.nodes[anchor])?;
    let list_node = self.tree.parent(anchor_item)?;
    let item_style = self.tree.style(anchor_item).ok()?.clone();

    for idx in self.cmd_index.iter_mut() {
      if *idx >= at {
        *idx += count;
      }
    }

    let first_new = self.cmd_index.len();
    let mut cursor = at;

    while cursor < at + count {
      cursor = self.splice_list_item(ItemSplice {
        cursor,
        end: at + count,
        commands,
        anchor,
        list_node,
        item_style: &item_style,
        child_index: Some(index),
      })?;
    }

    self
      .source
      .splice(at..at, commands[at..at + count].iter().cloned());

    Some(first_new..self.cmd_index.len())
  }

  /// The resolved style for each placed leaf, parallel to `solve`'s
  /// returned order. Runtimes read it to paint native widgets (font,
  /// colour) so the on-screen text matches the measured geometry.
  pub fn styles(&self) -> &[ComputedStyle] {
    &self.styles
  }

  /// The author patch for each placed leaf, parallel to `solve`'s
  /// returned order. A runtime paints a declared colour only where
  /// the patch's field is `Some`, leaving native defaults otherwise.
  pub fn authors(&self) -> &[StylePatch] {
    &self.authors
  }

  /// The interaction-state patches for each placement, parallel to
  /// `authors`. Empty entries mean no state rule targets the element
  /// — the renderer skips state tracking for those.
  pub fn scroll_ancestors(&self) -> &[Option<usize>] {
    &self.scroll_ancestors
  }

  pub fn content_sizes(&self) -> &[(f32, f32)] {
    &self.content_sizes
  }

  pub fn interactions(&self) -> &[InteractionAuthors] {
    &self.interactions
  }

  /// The enclosing paintable container for each placed leaf, as a
  /// placement index into the same parallel order `solve` returns
  /// (`None` for a leaf placed directly on the root). A runtime that
  /// nests glass reparents a leaf into its parent's surface; a flat
  /// runtime leaves every leaf on the root container.
  pub fn parents(&self) -> &[Option<usize>] {
    &self.parents
  }

  /// Source command index for each placement, parallel to `solve`'s
  /// returned order — `commands[cmd_index()[i]]` is the element the
  /// i-th view renders. A runtime reads this to map a placed view
  /// back to its command (e.g. radio group exclusivity).
  pub fn cmd_index(&self) -> &[usize] {
    &self.cmd_index
  }

  /// The stylesheet image catalog. A `ComputedStyle`'s
  /// `background_image` is an index into this slice.
  pub fn images(&self) -> &[String] {
    &self.images
  }

  /// The resolved `body` style — the root container's backdrop. A
  /// runtime paints the container from its `background_image` /
  /// `background` instead of a hardcoded colour.
  pub fn root_style(&self) -> ComputedStyle {
    self.root_style
  }

  /// Solve against the viewport and return one absolute `Rect` per
  /// placed leaf. Taffy reports each node's position relative to its
  /// parent, so a post-solve walk accumulates ancestor offsets into
  /// the root's coordinate space.
  pub fn solve(&mut self, available: (f32, f32)) -> Vec<(usize, Rect)> {
    let space = TaffySize {
      width: AvailableSpace::Definite(available.0),
      height: AvailableSpace::Definite(available.1),
    };

    // Taffy hands leaves the raw layout request; `compute_leaf_layout`
    // applies the leaf's own size / padding / border styles around
    // our text measure. zo styles carry no `calc()`, so the calc
    // resolver is a constant zero.
    self
      .tree
      .compute_layout_with_measure(
        self.root,
        space,
        |input, node, leaf, style| {
          compute_leaf_layout(
            input,
            style,
            |_, _| 0.0,
            |known, available| {
              measure_leaf(known, available, node, leaf, style)
            },
          )
        },
      )
      .expect("taffy solve");

    let mut absolute: HashMap<NodeId, Rect> = HashMap::default();
    self.collect_absolute(self.root, (0.0, 0.0), &mut absolute);

    self.content_sizes = self
      .nodes
      .iter()
      .map(|node| {
        let layout = self.tree.layout(*node).expect("taffy layout");
        let overflow = layout.scrollable_overflow_rect;

        // Taffy measures the reachable extent from the padding-box
        // corner; renderers subtract the border box to get the
        // scroll overhang, so re-base onto the border-box origin.
        (
          overflow.right + layout.border.left,
          overflow.bottom + layout.border.top,
        )
      })
      .collect();

    self
      .cmd_index
      .iter()
      .zip(&self.nodes)
      .map(|(&idx, node)| (idx, absolute[node]))
      .collect()
  }

  /// Walk the solved tree, folding each node's parent-relative
  /// location into an absolute rect.
  fn collect_absolute(
    &self,
    node: NodeId,
    origin: (f32, f32),
    out: &mut HashMap<NodeId, Rect>,
  ) {
    let layout = self.tree.layout(node).expect("taffy layout");
    let x = origin.0 + layout.location.x;
    let y = origin.1 + layout.location.y;

    out.insert(
      node,
      Rect {
        x,
        y,
        width: layout.size.width,
        height: layout.size.height,
      },
    );

    for child in self.tree.children(node).unwrap_or_default() {
      self.collect_absolute(child, (x, y), out);
    }
  }
}

/// Accumulates the placed-leaf side tables while walking the command
/// stream into a Taffy tree. Containers become geometry-only nodes;
/// every leaf (and free text) gets a row in `cmd_index` / `nodes` /
/// `styles` / `texts`. Keeping the stream in a method parameter (not a
/// field) lets each arm borrow it immutably while the walk mutates the
/// builder.
struct Builder {
  tree: TaffyTree<Leaf>,
  /// Author rules parsed from the stream's stylesheets, scanned per
  /// element to resolve its style and record what it declared.
  author: Vec<css::CssRule>,
  cursor: usize,
  cmd_index: Vec<usize>,
  nodes: Vec<NodeId>,
  styles: Vec<ComputedStyle>,
  authors: Vec<StylePatch>,
  /// Interaction-state patches per placement — see
  /// `LayoutTree::interactions`.
  interactions: Vec<InteractionAuthors>,
  /// The enclosing paintable container per placement, parallel to
  /// `cmd_index` — see `LayoutTree::parents`.
  parents: Vec<Option<usize>>,
  /// Nearest scrolling ancestor per placement — see
  /// `LayoutTree::scroll_ancestors`.
  scroll_ancestors: Vec<Option<usize>>,
  texts: Vec<String>,
}

impl Builder {
  fn new(author: Vec<css::CssRule>) -> Self {
    Self {
      tree: TaffyTree::new(),
      author,
      cursor: 0,
      cmd_index: Vec::new(),
      nodes: Vec::new(),
      styles: Vec::new(),
      authors: Vec::new(),
      interactions: Vec::new(),
      parents: Vec::new(),
      scroll_ancestors: Vec::new(),
      texts: Vec::new(),
    }
  }

  /// Walk one container's children up to its `EndElement`, returning
  /// the child node ids so the parent can attach them. Buttons and
  /// text-tags collapse their text children into one leaf (Taffy has
  /// no inline-formatting context). `parent` is the placement index of
  /// the enclosing paintable container, recorded on every placement so
  /// a nesting runtime can reparent — `None` directly under the root.
  fn children(
    &mut self,
    cmds: &[UiCommand],
    enclosing: Enclosing,
    parent_style: ComputedStyle,
  ) -> Vec<NodeId> {
    let mut children = Vec::new();

    while self.cursor < cmds.len() {
      match &cmds[self.cursor] {
        UiCommand::EndElement => {
          self.cursor += 1;
          return children;
        }

        // Events + stylesheets carry no geometry.
        UiCommand::Event { .. } | UiCommand::StyleSheet { .. } => {
          self.cursor += 1;
        }

        // Free-standing text (`{count}`) → a measured leaf carrying its
        // container's inherited typography (CSS font/colour inherit), so
        // `<div class="card">{face}</div>` renders `face` at the card's
        // font size, not the 16px root.
        UiCommand::Text(text) => {
          let idx = self.cursor;
          let text = text.clone();
          let node = self.leaf(LeafPlacement {
            idx,
            text,
            style: parent_style.inherited(),
            author: StylePatch::EMPTY,
            interactions: InteractionAuthors::default(),
            size: None,
            enclosing,
          });

          children.push(node);
          self.cursor += 1;
        }

        UiCommand::Element {
          tag,
          attrs,
          self_closing,
        } => {
          let idx = self.cursor;
          let self_closing = *self_closing;
          let author = resolve_author(&self.author, tag.as_str(), attrs);
          let interactions =
            resolve_interactions(&self.author, tag.as_str(), attrs);
          let style = cascade::resolve(tag.as_str(), author.as_ref(), None);
          let leaf = is_leaf_tag(tag);
          let size = leaf_size_override(tag, attrs);

          self.cursor += 1;

          if leaf {
            let text = if self_closing {
              String::new()
            } else {
              collapse_text(cmds, self.cursor)
            };
            let author = author.unwrap_or(StylePatch::EMPTY);
            let node = self.leaf(LeafPlacement {
              idx,
              text,
              style,
              author,
              interactions,
              size,
              enclosing,
            });

            children.push(node);

            if !self_closing {
              skip_to_end(cmds, &mut self.cursor);
            }
          } else {
            // Container. Its main axis follows a declared `display:
            // flex` direction, else the inline-vs-block flow of kids.
            let direction = container_direction(&style, cmds, self.cursor);

            // A scrolling/clipping container needs a placement even
            // without a painted surface: the renderer hit-tests its
            // rect for wheel input and clips descendants against it.
            let scrolls = !matches!(style.overflow, Overflow::Visible);

            if is_paintable(&style, author.as_ref()) || scrolls {
              // A declared surface (colour / image / glass): record the
              // placement BEFORE its children so the flat subview order
              // is back-to-front — the surface sits behind the content
              // it wraps. The text mirrors `leaf_text` so `reconcile`
              // sees no spurious change (the backdrop ignores it).
              let node = self
                .tree
                .new_leaf(to_taffy(&style, direction))
                .expect("taffy container");

              // This container's own placement index — its children
              // point here as their parent.
              let placement = self.cmd_index.len();

              self.cmd_index.push(idx);
              self.nodes.push(node);
              self.styles.push(style);
              self.authors.push(author.unwrap_or(StylePatch::EMPTY));
              self.interactions.push(interactions);
              self.parents.push(enclosing.paint);
              self.scroll_ancestors.push(enclosing.scroll);
              self.texts.push(leaf_text(cmds, idx));

              if !self_closing {
                // Only glass nests its children: UIKit composites a
                // child into the glass effect view's `contentView`. A
                // colour / image surface stays a flat sibling, with its
                // children layered on top (no compositing requirement).
                let inner = if matches!(style.material, Material::Glass(_)) {
                  Some(placement)
                } else {
                  enclosing.paint
                };
                let kids = self.children(
                  cmds,
                  Enclosing {
                    paint: inner,
                    scroll: if scrolls {
                      Some(placement)
                    } else {
                      enclosing.scroll
                    },
                  },
                  style,
                );

                self
                  .tree
                  .set_children(node, &kids)
                  .expect("taffy set_children");
              }

              children.push(node);
            } else {
              // Geometry-only: no surface, so no view — the common
              // container pays nothing. Its children keep the incoming
              // parent (this node paints nothing to nest them into).
              let kids = if self_closing {
                Vec::new()
              } else {
                self.children(cmds, enclosing, style)
              };
              let node = self
                .tree
                .new_with_children(to_taffy(&style, direction), &kids)
                .expect("taffy container");

              children.push(node);
            }
          }
        }
      }
    }

    children
  }

  /// Create a measured leaf node, recording it in the side tables.
  /// `size` pins an explicit box (images, inputs); otherwise the box
  /// is `auto` and the measure closure sizes it from the text.
  /// `parent` is the enclosing paintable container's placement index.
  fn leaf(&mut self, placement: LeafPlacement) -> NodeId {
    let LeafPlacement {
      idx,
      text,
      style,
      author,
      interactions,
      size,
      enclosing,
    } = placement;
    let taffy_style = TaffyStyle {
      // Padding is folded into the text measure, so the leaf's own box
      // padding stays zero — setting both would double-count it.
      margin: edges_to_margin(&style),
      align_self: to_align_self(style.align_self),
      size: size.unwrap_or(TaffySize {
        width: Dimension::auto(),
        height: Dimension::auto(),
      }),
      ..Default::default()
    };

    let node = self
      .tree
      .new_leaf_with_context(
        taffy_style,
        Leaf {
          text: text.clone(),
          style,
        },
      )
      .expect("taffy leaf");

    self.cmd_index.push(idx);
    self.nodes.push(node);
    self.styles.push(style);
    self.authors.push(author);
    self.interactions.push(interactions);
    self.parents.push(enclosing.paint);
    self.scroll_ancestors.push(enclosing.scroll);
    self.texts.push(text);

    node
  }
}

/// Everything one measured leaf records in the side tables.
struct LeafPlacement {
  /// Index of the element's command in the source stream.
  idx: usize,
  /// The collapsed text the measure closure sizes.
  text: String,
  /// The cascaded style (UA + author).
  style: ComputedStyle,
  /// The author patch (declared properties to paint).
  author: StylePatch,
  /// Interaction-state patches for the paint-time overlay.
  interactions: InteractionAuthors,
  /// Explicit box override (images, inputs); `None` sizes from text.
  size: Option<TaffySize<Dimension>>,
  /// Enclosing paint + scroll context this placement records.
  enclosing: Enclosing,
}

/// Parse every `StyleSheet` command into one ordered list of author
/// rules plus the combined image catalog the cascade folds in. Each
/// sheet's `background_image` handles are offset into the combined
/// catalog so indices stay valid when several sheets are concatenated.
fn collect_author(commands: &[UiCommand]) -> (Vec<css::CssRule>, Vec<String>) {
  let mut rules = Vec::new();
  let mut images = Vec::new();

  for cmd in commands {
    if let UiCommand::StyleSheet { css, .. } = cmd {
      let mut sheet = css::parse(css);
      let base = images.len() as u32;

      if base > 0 {
        for rule in &mut sheet.rules {
          if let Some(id) = rule.patch.background_image.as_mut() {
            *id += base;
          }
        }
      }

      rules.extend(sheet.rules);
      images.extend(sheet.images);
    }
  }

  (rules, images)
}

/// Resolve an element's author patch: its tag rule, then every
/// `.class` rule its `class` attribute names folded on top (class wins
/// — higher specificity). Keeps native styling in step with the web,
/// where `.card { … }` already applies. `None` when nothing targets it.
fn resolve_author(
  rules: &[css::CssRule],
  tag: &str,
  attrs: &[Attr],
) -> Option<StylePatch> {
  let mut author = css::author_patch(rules, tag);

  if let Some(classes) = class_attr(attrs) {
    for class in classes.split_whitespace() {
      if let Some(patch) = css::author_patch(rules, &format!(".{class}")) {
        author.get_or_insert(StylePatch::EMPTY).overlay(&patch);
      }
    }
  }

  author
}

/// Per-element patches for each interaction state, resolved once at
/// build (the rules are static); the renderer overlays the one
/// matching the element's current state at paint time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InteractionAuthors {
  pub hover: Option<StylePatch>,
  pub active: Option<StylePatch>,
  pub focus: Option<StylePatch>,
  pub disabled: Option<StylePatch>,
}

impl InteractionAuthors {
  /// True when no state rule targets the element — the renderer's
  /// fast path skips state tracking entirely.
  pub fn is_empty(&self) -> bool {
    self.hover.is_none()
      && self.active.is_none()
      && self.focus.is_none()
      && self.disabled.is_none()
  }
}

/// Resolve an element's interaction-state patches: tag rules, then
/// `.class` rules folded on top — the same specificity order as
/// `resolve_author`.
fn resolve_interactions(
  rules: &[css::CssRule],
  tag: &str,
  attrs: &[Attr],
) -> InteractionAuthors {
  let fold = |state: css::Interaction| {
    let mut merged = css::author_state_patch(rules, tag, state);

    if let Some(classes) = class_attr(attrs) {
      for class in classes.split_whitespace() {
        if let Some(patch) =
          css::author_state_patch(rules, &format!(".{class}"), state)
        {
          merged.get_or_insert(StylePatch::EMPTY).overlay(&patch);
        }
      }
    }

    merged
  };

  InteractionAuthors {
    hover: fold(css::Interaction::Hover),
    active: fold(css::Interaction::Active),
    focus: fold(css::Interaction::Focus),
    disabled: fold(css::Interaction::Disabled),
  }
}

/// The element's `class` attribute value, if any.
fn class_attr(attrs: &[Attr]) -> Option<&str> {
  attrs.iter().find(|attr| attr.name() == "class")?.as_str()
}

/// True when two command streams place the same widgets in the same
/// order — only text / attribute content may differ. The fast-path
/// gate for `reconcile`; a `false` means structure changed (items
/// added or removed) and the tree must be rebuilt.
fn structurally_equal(a: &[UiCommand], b: &[UiCommand]) -> bool {
  a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_shape(x, y))
}

fn same_shape(x: &UiCommand, y: &UiCommand) -> bool {
  match (x, y) {
    (
      UiCommand::Element {
        tag: a,
        self_closing: sa,
        ..
      },
      UiCommand::Element {
        tag: b,
        self_closing: sb,
        ..
      },
    ) => a == b && sa == sb,
    (UiCommand::EndElement, UiCommand::EndElement) => true,
    (UiCommand::Text(_), UiCommand::Text(_)) => true,
    (UiCommand::Event { .. }, UiCommand::Event { .. }) => true,
    (UiCommand::StyleSheet { .. }, UiCommand::StyleSheet { .. }) => true,
    _ => false,
  }
}

/// The text a placed leaf renders: a free `Text` node's own content,
/// or an element leaf's collapsed children (button / text-tag label).
fn leaf_text(cmds: &[UiCommand], idx: usize) -> String {
  match &cmds[idx] {
    UiCommand::Text(text) => text.clone(),
    UiCommand::Element {
      self_closing: false,
      ..
    } => collapse_text(cmds, idx + 1),
    _ => String::new(),
  }
}

/// `ComputedStyle` → `taffy::Style` for a container: display, the
/// resolved main axis, distribution, size, gap, padding, margin. The
/// single conversion point.
fn to_taffy(
  style: &ComputedStyle,
  direction: TaffyFlexDirection,
) -> TaffyStyle {
  TaffyStyle {
    display: match style.display {
      Display::None => TaffyDisplay::None,
      _ => TaffyDisplay::Flex,
    },
    flex_direction: direction,
    flex_wrap: match style.flex_wrap {
      FlexWrap::Wrap => TaffyFlexWrap::Wrap,
      FlexWrap::NoWrap => TaffyFlexWrap::NoWrap,
    },
    flex_grow: style.flex_grow,
    flex_shrink: style.flex_shrink,
    justify_content: Some(to_justify(style.justify_content)),
    // An explicit `display: flex` honours declared alignment
    // (CSS default Stretch). A block/inline-EMULATED container
    // mirrors the browser instead: an inline row sizes children
    // to their content — a button next to text never stretches
    // to the container's cross axis — while a block column
    // stretches children to the container width, exactly like
    // block boxes fill their parent.
    align_items: Some(if matches!(style.display, Display::Flex) {
      to_align(style.align_items)
    } else {
      match direction {
        TaffyFlexDirection::Row => AlignItems::START,
        _ => AlignItems::STRETCH,
      }
    }),
    gap: TaffySize {
      width: length(style.column_gap),
      height: length(style.row_gap),
    },
    align_self: to_align_self(style.align_self),
    size: to_size(style.width, style.height),
    max_size: to_bound_size(style.max_width, style.max_height),
    // `Auto` scrolls like `Scroll` in the solve (min-size 0, no
    // reserved gutter — scrollbar_width stays 0); `Hidden` clips.
    overflow: TaffyPoint {
      x: to_overflow(style.overflow),
      y: to_overflow(style.overflow),
    },
    aspect_ratio: (style.aspect_ratio > 0.0).then_some(style.aspect_ratio),
    padding: edges_to_padding(style),
    margin: edges_to_margin(style),
    ..Default::default()
  }
}

/// A container's main axis: an explicit `display: flex` honours its
/// declared direction; a block/inline container flows `Row` when all
/// its children are inline-level, else stacks in a `Column`.
fn container_direction(
  style: &ComputedStyle,
  cmds: &[UiCommand],
  children_start: usize,
) -> TaffyFlexDirection {
  if matches!(style.display, Display::Flex) {
    return match style.flex_direction {
      FlexDirection::Row => TaffyFlexDirection::Row,
      FlexDirection::Column => TaffyFlexDirection::Column,
    };
  }

  if children_are_inline_flow(cmds, children_start) {
    TaffyFlexDirection::Row
  } else {
    TaffyFlexDirection::Column
  }
}

/// Pin an explicit box for the leaves the text measure cannot size:
/// images take their declared (or fallback) dimensions, text inputs a
/// sensible default width.
fn leaf_size_override(
  tag: &ElementTag,
  attrs: &[Attr],
) -> Option<TaffySize<Dimension>> {
  match tag {
    ElementTag::Img => {
      let width = attr_num(attrs, "width").unwrap_or(IMAGE_FALLBACK as u32);
      let height = attr_num(attrs, "height").unwrap_or(IMAGE_FALLBACK as u32);

      Some(TaffySize {
        width: Dimension::length(width as f32),
        height: Dimension::length(height as f32),
      })
    }
    // Checkbox / radio draw a fixed-size control, not text — give
    // the leaf that box so the solver reserves real space and the
    // widget doesn't overlap its siblings.
    ElementTag::Input
      if matches!(
        attrs
          .iter()
          .find(|a| a.name() == "type")
          .and_then(|a| a.as_str()),
        Some("checkbox") | Some("radio")
      ) =>
    {
      Some(TaffySize {
        width: Dimension::length(TOGGLE_WIDTH),
        height: Dimension::length(TOGGLE_HEIGHT),
      })
    }
    ElementTag::Input | ElementTag::Textarea => Some(TaffySize {
      width: Dimension::length(INPUT_WIDTH),
      height: Dimension::auto(),
    }),
    ElementTag::Select => Some(TaffySize {
      width: Dimension::length(SELECT_WIDTH),
      height: Dimension::length(SELECT_HEIGHT),
    }),
    // A gauge draws a bar, not text — pin the box so the solver
    // reserves real space (mirrors the checkbox rationale).
    ElementTag::Progress => Some(TaffySize {
      width: Dimension::length(PROGRESS_WIDTH),
      height: Dimension::length(PROGRESS_HEIGHT),
    }),
    _ => None,
  }
}

/// Leaves a runtime paints directly: text tags (h1–h6, p, span), the
/// button, and the self-contained media/input widgets. Everything else
/// is a container whose children are placed on their own.
fn is_leaf_tag(tag: &ElementTag) -> bool {
  tag.is_text_tag()
    || matches!(
      tag,
      ElementTag::Button
        | ElementTag::Img
        | ElementTag::Input
        | ElementTag::Textarea
        | ElementTag::Select
        | ElementTag::Progress
    )
}

/// Whether a container declares a surface to paint behind its children
/// — a declared `background` colour (not the inherited default), a
/// `background-image`, or a glass material. A plain layout container
/// paints nothing, so it stays a geometry-only node with no view.
fn is_paintable(style: &ComputedStyle, author: Option<&StylePatch>) -> bool {
  author.is_some_and(|patch| patch.background.is_some())
    || style.background_image.is_some()
    || style.material != Material::Solid
}

/// Return `true` when every direct child between `start` and the
/// matching `EndElement` is inline-level (span, button, input,
/// textarea, img) or non-blank raw text. Empty containers return
/// `false`. The row-vs-column heuristic ported from the egui renderer.
fn children_are_inline_flow(cmds: &[UiCommand], start: usize) -> bool {
  let mut depth: usize = 0;
  let mut idx = start;
  let mut saw_any = false;

  while idx < cmds.len() {
    match &cmds[idx] {
      UiCommand::Element {
        tag, self_closing, ..
      } => {
        if depth == 0 {
          saw_any = true;

          if !is_inline_flow_tag(tag) {
            return false;
          }
        }

        if !self_closing {
          depth += 1;
        }
      }
      UiCommand::EndElement => {
        if depth == 0 {
          return saw_any;
        }

        depth -= 1;
      }
      UiCommand::Text(text) if depth == 0 && !text.trim().is_empty() => {
        saw_any = true;
      }
      _ => {}
    }

    idx += 1;
  }

  saw_any
}

/// Tags treated as inline flow at the parent-layout level — CSS
/// `display: inline | inline-block` for the subset zo models.
fn is_inline_flow_tag(tag: &ElementTag) -> bool {
  zo_ui_protocol::style::ua::is_inline_level(tag.as_str())
}

/// Concatenate the direct `Text` children starting at `start`, up to
/// (but not including) the matching `EndElement`. Nested elements are
/// skipped — only direct text contributes to a collapsed leaf.
///
/// Public so the runtimes can recover a placed leaf's label from its
/// command index without re-deriving the walk (one collapse rule).
pub fn collapse_text(cmds: &[UiCommand], start: usize) -> String {
  let mut out = String::new();
  let mut depth: usize = 0;
  let mut idx = start;

  while idx < cmds.len() {
    match &cmds[idx] {
      UiCommand::Element { self_closing, .. } if !self_closing => {
        depth += 1;
      }
      UiCommand::EndElement => {
        if depth == 0 {
          break;
        }

        depth -= 1;
      }
      UiCommand::Text(text) => out.push_str(text),
      _ => {}
    }

    idx += 1;
  }

  out
}

/// Advance `cursor` past the matching `EndElement` for the element
/// whose children begin at `*cursor`.
fn skip_to_end(cmds: &[UiCommand], cursor: &mut usize) {
  let mut depth: usize = 0;

  while *cursor < cmds.len() {
    match &cmds[*cursor] {
      UiCommand::Element { self_closing, .. } if !self_closing => {
        depth += 1;
      }
      UiCommand::EndElement => {
        if depth == 0 {
          *cursor += 1;
          return;
        }

        depth -= 1;
      }
      _ => {}
    }

    *cursor += 1;
  }
}

/// Look up the numeric value of a named attribute.
fn attr_num(attrs: &[Attr], name: &str) -> Option<u32> {
  attrs.iter().find(|a| a.name() == name).and_then(|a| {
    a.as_num()
      .or_else(|| a.as_str().and_then(|s| s.parse().ok()))
  })
}

/// `zo::Size` width/height → `taffy::Size<Dimension>`.
fn to_size(width: Size, height: Size) -> TaffySize<Dimension> {
  TaffySize {
    width: to_dimension(width),
    height: to_dimension(height),
  }
}

fn to_dimension(size: Size) -> Dimension {
  match size {
    Size::Auto => Dimension::auto(),
    Size::Px(value) => Dimension::length(value),
    // zo stores percent as 0–100; taffy wants a 0–1 fraction.
    Size::Percent(value) => Dimension::percent(value / 100.0),
  }
}

/// `zo::Size` width/height → `taffy::Size<LengthPercentageAuto>`,
/// the type taffy uses for the `min_size` / `max_size` bounds.
fn to_bound_size(width: Size, height: Size) -> TaffySize<LengthPercentageAuto> {
  TaffySize {
    width: to_length_percentage_auto(width),
    height: to_length_percentage_auto(height),
  }
}

fn to_length_percentage_auto(size: Size) -> LengthPercentageAuto {
  match size {
    Size::Auto => LengthPercentageAuto::auto(),
    Size::Px(value) => LengthPercentageAuto::length(value),
    // zo stores percent as 0–100; taffy wants a 0–1 fraction.
    Size::Percent(value) => LengthPercentageAuto::percent(value / 100.0),
  }
}

/// `auto` defers to the container's `align-items`, which taffy
/// models as `None`.
fn to_align_self(align_self: AlignSelf) -> Option<AlignItems> {
  match align_self {
    AlignSelf::Auto => None,
    AlignSelf::Stretch => Some(AlignItems::STRETCH),
    AlignSelf::Start => Some(AlignItems::START),
    AlignSelf::Center => Some(AlignItems::CENTER),
    AlignSelf::End => Some(AlignItems::END),
  }
}

fn edges_to_padding(style: &ComputedStyle) -> TaffyRect<LengthPercentage> {
  let edges = style.padding;

  TaffyRect {
    left: LengthPercentage::length(edges.left),
    right: LengthPercentage::length(edges.right),
    top: LengthPercentage::length(edges.top),
    bottom: LengthPercentage::length(edges.bottom),
  }
}

fn edges_to_margin(style: &ComputedStyle) -> TaffyRect<LengthPercentageAuto> {
  let edges = style.margin;

  TaffyRect {
    left: LengthPercentageAuto::length(edges.left),
    right: LengthPercentageAuto::length(edges.right),
    top: LengthPercentageAuto::length(edges.top),
    bottom: LengthPercentageAuto::length(edges.bottom),
  }
}

fn to_overflow(overflow: Overflow) -> TaffyOverflow {
  match overflow {
    Overflow::Visible => TaffyOverflow::Visible,
    Overflow::Hidden => TaffyOverflow::Hidden,
    Overflow::Scroll | Overflow::Auto => TaffyOverflow::Scroll,
  }
}

fn to_justify(justify: Justify) -> JustifyContent {
  match justify {
    Justify::Start => JustifyContent::START,
    Justify::Center => JustifyContent::CENTER,
    Justify::End => JustifyContent::END,
    Justify::SpaceBetween => JustifyContent::SPACE_BETWEEN,
    Justify::SpaceAround => JustifyContent::SPACE_AROUND,
    Justify::SpaceEvenly => JustifyContent::SPACE_EVENLY,
  }
}

fn to_align(align: Align) -> AlignItems {
  match align {
    Align::Stretch => AlignItems::STRETCH,
    Align::Start => AlignItems::START,
    Align::Center => AlignItems::CENTER,
    Align::End => AlignItems::END,
  }
}

/// Deterministic, font-free leaf measure: width ≈ glyphs × 0.6em,
/// height ≈ line, with the leaf's padding folded in. Identical on
/// every platform, so the solved boxes match exactly. Swap for a
/// `cosmic-text` shaper when tight text metrics are needed.
fn measure_leaf(
  known: TaffySize<Option<f32>>,
  _available: TaffySize<AvailableSpace>,
  _node: NodeId,
  leaf: Option<&mut Leaf>,
  _style: &TaffyStyle,
) -> TaffySize<f32> {
  if let (Some(width), Some(height)) = (known.width, known.height) {
    return TaffySize { width, height };
  }

  let Some(leaf) = leaf else {
    return TaffySize::ZERO;
  };

  let font_size = leaf.style.font_size;
  let padding = leaf.style.padding;
  let glyph_width = font_size * 0.6;
  let width = leaf.text.chars().count() as f32 * glyph_width
    + padding.left
    + padding.right;
  let height =
    font_size * leaf.style.line_height + padding.top + padding.bottom;

  TaffySize {
    width: known.width.unwrap_or(width),
    height: known.height.unwrap_or(height),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn button(id: &str) -> UiCommand {
    UiCommand::Element {
      tag: ElementTag::Button,
      attrs: vec![Attr::parse_prop("data-id", id)],
      self_closing: false,
    }
  }

  fn text(content: &str) -> UiCommand {
    UiCommand::Text(content.to_string())
  }

  fn element(tag: ElementTag) -> UiCommand {
    UiCommand::Element {
      tag,
      attrs: Vec::new(),
      self_closing: false,
    }
  }

  fn element_with(tag: ElementTag, attrs: Vec<Attr>) -> UiCommand {
    UiCommand::Element {
      tag,
      attrs,
      self_closing: false,
    }
  }

  /// `<><button>-</button>{count}<button>+</button></>` — the counter
  /// fragment. The milestone invariant: `- count +` on one row.
  fn counter_with(count: &str) -> Vec<UiCommand> {
    vec![
      button("0"),
      text("-"),
      UiCommand::EndElement,
      text(count),
      button("1"),
      text("+"),
      UiCommand::EndElement,
    ]
  }

  fn counter() -> Vec<UiCommand> {
    counter_with("0")
  }

  #[test]
  fn counter_lays_out_on_one_row() {
    let cmds = counter();
    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 3, "minus, count, plus are placed");

    // Returned in source order: button(-), text(0), button(+).
    let xs: Vec<f32> = rects.iter().map(|(_, r)| r.x).collect();

    assert!(
      xs[0] < xs[1] && xs[1] < xs[2],
      "ascending x across the row: {xs:?}"
    );

    // Same row: every pair's vertical interval overlaps.
    for pair in rects.windows(2) {
      let a = pair[0].1;
      let b = pair[1].1;
      let overlaps = a.y < b.y + b.height && b.y < a.y + a.height;

      assert!(overlaps, "on one row: {a:?} vs {b:?}");
    }

    // The buttons carry UA padding, so each is wider than the bare
    // single-glyph count between them.
    let count_width = rects[1].1.width;

    assert!(
      rects[0].1.width > count_width && rects[2].1.width > count_width,
      "padded buttons are wider than the bare count"
    );
  }

  #[test]
  fn counter_cluster_flows_from_top_left() {
    let cmds = counter();
    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    // The defaults contract: nothing centers unless an author
    // writes it. The root is a body-styled container — Start
    // main-axis, body's UA margin (8px) folded into root padding —
    // so the cluster hugs the top-left like a browser would
    // render it.
    let first = rects[0].1;

    assert!(
      (first.x - 8.0).abs() < 1.0,
      "row starts at body inset: x={}",
      first.x
    );
    assert!(
      (first.y - 8.0).abs() < 1.0,
      "row starts at body inset: y={}",
      first.y
    );

    // Still one row: the buttons and the count share a baseline.
    assert!(
      (rects[0].1.y - rects[2].1.y).abs() < 1.0,
      "inline children flow on one row",
    );

    // Inline-row emulation sizes children to content — a button
    // must not stretch to the viewport's cross axis.
    assert!(
      rects[0].1.height < 100.0,
      "button keeps content height: {}",
      rects[0].1.height
    );
  }

  #[test]
  fn block_children_stack_vertically() {
    let cmds = vec![
      element(ElementTag::Div),
      element(ElementTag::P),
      text("a"),
      UiCommand::EndElement,
      element(ElementTag::P),
      text("b"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 2, "two paragraphs are placed");

    let top = rects[0].1;
    let bottom = rects[1].1;

    assert!(
      bottom.y >= top.y + top.height,
      "paragraphs stack: {top:?} {bottom:?}"
    );
  }

  #[test]
  fn class_rule_resolves_on_native() {
    // Native must match the web: a `.card` rule applies to an element
    // carrying that class, folded over any tag rule.
    let rules = css::parse(".card { material: glass; }").rules;
    let attrs = vec![Attr::parse_prop("class", "card")];
    let author = resolve_author(&rules, "div", &attrs).unwrap();

    assert!(matches!(author.material, Some(Material::Glass(_))));
  }

  #[test]
  fn space_evenly_and_gaps_distribute_the_row() {
    // `space-evenly` on an explicit flex body spreads the three
    // children with equal gaps including the edges; `column-gap`
    // adds main-axis spacing on top.
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "body { display: flex; justify-content: space-evenly; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Button),
      text("-"),
      UiCommand::EndElement,
      element(ElementTag::Button),
      text("+"),
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 2, "two buttons placed");

    // Body's UA margin (8px) is root padding; evenly spacing
    // distributes within the content box.
    let left_edge = rects[0].1.x - 8.0;
    let between = rects[1].1.x - (rects[0].1.x + rects[0].1.width);
    let right_edge = (320.0 - 8.0) - (rects[1].1.x + rects[1].1.width);

    // 1.5px tolerance: the solver rounds the thirds to whole
    // pixels (e.g. 87/86/87 across a 304px content box).
    assert!(
      (left_edge - between).abs() <= 1.5 && (between - right_edge).abs() <= 1.5,
      "evenly spaced: {left_edge} {between} {right_edge}"
    );
  }

  #[test]
  fn column_gap_spaces_a_row() {
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "body { column-gap: 24px; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Button),
      text("-"),
      UiCommand::EndElement,
      element(ElementTag::Button),
      text("+"),
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));
    let between = rects[1].1.x - (rects[0].1.x + rects[0].1.width);

    assert!(
      (between - 24.0).abs() < 1.0,
      "column-gap spaces the row: {between}"
    );
  }

  #[test]
  fn align_self_overrides_the_parent_cross_axis() {
    // The parent stretches its block children; one child opts out
    // with `align-self: start` and keeps its content width.
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "p.free { align-self: start; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      element(ElementTag::P),
      text("stretched"),
      UiCommand::EndElement,
      element_with(ElementTag::P, vec![Attr::parse_prop("class", "free")]),
      text("free"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 2, "both paragraphs placed");
    assert!(
      rects[1].1.width < rects[0].1.width,
      "align-self:start child keeps content width: {} vs {}",
      rects[1].1.width,
      rects[0].1.width
    );
  }

  #[test]
  fn scroll_container_is_placed_with_content_size_and_ancestors() {
    // An unpainted `overflow: scroll` container still earns a
    // placement — the renderer hit-tests its rect and clips its
    // descendants — and the solve exposes the content overhang.
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "div { overflow: scroll; height: 100px; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      element(ElementTag::P),
      text("one"),
      UiCommand::EndElement,
      element(ElementTag::P),
      text("two"),
      UiCommand::EndElement,
      element(ElementTag::P),
      text("three"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((200.0, 400.0));

    // Placements: the scroll div + its three paragraphs.
    assert_eq!(rects.len(), 4, "scroll container + three paragraphs");
    assert_eq!(rects[0].0, 1, "the div (cmd 1) is placed first");

    let container = rects[0].1;

    assert!(
      (container.height - 100.0).abs() < 1.0,
      "bounded height holds: {}",
      container.height
    );

    // Every paragraph chains to the container.
    let ancestors = tree.scroll_ancestors();

    assert_eq!(ancestors[0], None, "the container itself chains higher");
    assert!(
      ancestors[1..4].iter().all(|a| *a == Some(0)),
      "children chain to the scroll container: {ancestors:?}"
    );

    // The paragraphs (with their UA 16px vertical margins) overflow
    // the 100px box — the solve reports the real content height.
    let (_, content_h) = tree.content_sizes()[0];

    assert!(
      content_h > 100.0,
      "content overhangs the bounded box: {content_h}"
    );
  }

  #[test]
  fn paintable_container_is_placed_before_its_children() {
    // `div { material: glass }` makes the container paintable, so it
    // earns a placement — recorded before its children for back-to-
    // front z-order (the surface sits behind the content).
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "div { material: glass; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      element(ElementTag::P),
      text("a"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 2, "the div surface and its paragraph");
    assert_eq!(rects[0].0, 1, "the div (cmd 1) is placed first (behind)");
    assert_eq!(rects[1].0, 2, "its paragraph (cmd 2) after (in front)");
  }

  #[test]
  fn paintable_container_sizes_to_its_children() {
    // A placed paintable container must still lay out its children —
    // `new_leaf` + `set_children` has to behave like `new_with_children`,
    // else the card (and the content inside it) collapse to nothing.
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "div { material: glass; padding: 24px; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      button("0"),
      text("-"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    let card = rects[0].1;
    let inner = rects[1].1;

    assert!(
      card.width > 0.0 && card.height > 0.0,
      "card sized: {card:?}"
    );
    assert!(
      inner.width > 0.0 && inner.height > 0.0,
      "button inside the card is sized: {inner:?}"
    );
  }

  #[test]
  fn glass_container_nests_its_children() {
    // A glass `.card` must report its children's parent as the card's
    // own placement, so a nesting runtime reparents them into the
    // glass effect view's `contentView` (where UIKit composites them).
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "div { material: glass; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      button("0"),
      text("-"),
      UiCommand::EndElement,
      button("1"),
      text("+"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let tree = LayoutTree::build(&cmds);
    let parents = tree.parents();

    // Placement 0 is the glass div (under the root); 1 and 2 are its
    // two buttons, each parented to placement 0.
    assert_eq!(parents[0], None, "the glass div sits on the root");
    assert_eq!(parents[1], Some(0), "first button nests in the glass");
    assert_eq!(parents[2], Some(0), "second button nests in the glass");
  }

  #[test]
  fn colour_container_does_not_nest_its_children() {
    // A solid-colour surface stays a flat sibling: UIKit layers its
    // children on top with no compositing requirement, so they keep
    // the root as their parent (no reparent into the colour view).
    let cmds = vec![
      UiCommand::StyleSheet {
        css: "div { background: #f00; }".into(),
        scope: zo_ui_protocol::StyleScope::Global,
        scope_hash: None,
      },
      element(ElementTag::Div),
      button("0"),
      text("-"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let tree = LayoutTree::build(&cmds);
    let parents = tree.parents();

    assert_eq!(parents[0], None, "the colour div sits on the root");
    assert_eq!(parents[1], None, "its button stays a flat sibling");
  }

  #[test]
  fn plain_container_is_not_placed() {
    // A `<div>` with no declared surface stays geometry-only.
    let cmds = vec![
      element(ElementTag::Div),
      element(ElementTag::P),
      text("a"),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ];

    let mut tree = LayoutTree::build(&cmds);
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 1, "only the paragraph is placed, not the div");
  }

  #[test]
  fn reconcile_text_change_is_fast_path() {
    let mut tree = LayoutTree::build(&counter());
    let before = tree.solve((320.0, 480.0));
    let count_before = before[1].1.width;

    // Count grows `0` → `10`: same structure, one changed leaf.
    let changed = tree
      .reconcile(&counter_with("10"))
      .expect("text-only change keeps structure");

    assert_eq!(changed.len(), 1, "only the count leaf changed");
    assert_eq!(changed[0].0, 1, "the middle placement");
    assert_eq!(changed[0].1, "10");

    // Re-solve widens the count box and keeps three on a row.
    let after = tree.solve((320.0, 480.0));

    assert_eq!(after.len(), 3);
    assert!(
      after[1].1.width > count_before,
      "the count box grows for the wider text: {} -> {}",
      count_before,
      after[1].1.width
    );

    let xs: Vec<f32> = after.iter().map(|(_, r)| r.x).collect();
    assert!(xs[0] < xs[1] && xs[1] < xs[2], "still a row: {xs:?}");
  }

  #[test]
  fn reconcile_structural_change_bails() {
    let mut tree = LayoutTree::build(&counter());

    // An extra button is a structural change — no fast path.
    let mut grown = counter();
    grown.push(button("2"));
    grown.push(text("="));
    grown.push(UiCommand::EndElement);

    assert!(
      tree.reconcile(&grown).is_none(),
      "adding a widget forces a rebuild"
    );
  }

  #[test]
  fn reconcile_no_change_reports_nothing() {
    let mut tree = LayoutTree::build(&counter());

    let changed = tree.reconcile(&counter()).expect("same structure");

    assert!(changed.is_empty(), "identical stream changes nothing");
  }
}

#[cfg(test)]
mod apply_dirty_tests {
  use super::*;

  use crate::reactive::DirtyCommands;

  use zo_ui_protocol::{Attr, ElementTag, PropValue};

  /// `<div> <button>a</button> <span>b</span> </div>` — two
  /// placements, text at command indices 2 and 5.
  fn two_leaf_stream() -> Vec<UiCommand> {
    vec![
      UiCommand::Element {
        tag: ElementTag::Div,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Element {
        tag: ElementTag::Button,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text("a".into()),
      UiCommand::EndElement,
      UiCommand::Element {
        tag: ElementTag::Span,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text("b".into()),
      UiCommand::EndElement,
      UiCommand::EndElement,
    ]
  }

  #[test]
  fn dirty_text_touches_exactly_its_placement() {
    let commands = two_leaf_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 240.0));

    let mut patched = commands.clone();

    patched[5] = UiCommand::Text("B!".into());

    let mut dirty = DirtyCommands::with_capacity(patched.len());

    dirty.mark(5);

    let changed = tree.apply_dirty(&dirty, &patched);

    assert_eq!(changed.len(), 1, "exactly one placement repaints");
    assert_eq!(changed[0].1, "B!");

    // The other placement's cached text is untouched.
    assert!(tree.texts.iter().any(|t| t == "a"));
  }

  #[test]
  fn unchanged_dirty_command_repaints_nothing() {
    let commands = two_leaf_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 240.0));

    let mut dirty = DirtyCommands::with_capacity(commands.len());

    dirty.mark(5);

    // Marked dirty but the text is identical — no repaint.
    let changed = tree.apply_dirty(&dirty, &commands);

    assert!(changed.is_empty(), "no-op write must not repaint");
  }

  #[test]
  fn attr_only_patch_surfaces_its_placement() {
    let commands = two_leaf_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 240.0));

    let mut patched = commands.clone();

    patched[4] = UiCommand::Element {
      tag: ElementTag::Span,
      attrs: vec![Attr::Prop {
        name: "class".into(),
        value: PropValue::Str("lit".into()),
      }],
      self_closing: false,
    };

    let mut dirty = DirtyCommands::with_capacity(patched.len());

    dirty.mark(4);

    let changed = tree.apply_dirty(&dirty, &patched);

    assert_eq!(changed.len(), 1, "attr patch repaints its widget");
  }
}

#[cfg(test)]
mod append_list_items_tests {
  use super::*;

  use zo_ui_protocol::ElementTag;

  fn li(text: &str) -> Vec<UiCommand> {
    vec![
      UiCommand::Element {
        tag: ElementTag::Li,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::Text(text.into()),
      UiCommand::EndElement,
    ]
  }

  /// `<ul><li>a</li><li>b</li></ul><button>go</button>`.
  fn list_stream() -> Vec<UiCommand> {
    let mut cmds = vec![UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    }];

    cmds.extend(li("a"));
    cmds.extend(li("b"));
    cmds.push(UiCommand::EndElement);
    cmds.push(UiCommand::Element {
      tag: ElementTag::Button,
      attrs: vec![],
      self_closing: false,
    });
    cmds.push(UiCommand::Text("go".into()));
    cmds.push(UiCommand::EndElement);

    cmds
  }

  #[test]
  fn tail_append_adds_one_placement_and_shifts_downstream() {
    let commands = list_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    let placements_before = tree.cmd_index.len();
    let button_before = *tree.cmd_index.last().unwrap();

    // Push "c": splice one recipe stride before the `</ul>` at
    // index 7.
    let mut patched = commands.clone();

    patched.splice(7..7, li("c"));

    let range = tree
      .append_list_items(7, 3, &patched)
      .expect("tail append rides the fast path");

    assert_eq!(range.len(), 1, "one new leaf placement");
    assert_eq!(tree.cmd_index.len(), placements_before + 1);
    assert_eq!(
      *tree.cmd_index.last().unwrap(),
      8,
      "the placement records the item's text leaf (element + 1), \
       matching the build convention"
    );

    // The button placement shifted by the spliced length.
    let button_after = tree.cmd_index[placements_before - 1];

    assert_eq!(button_after, button_before + 3);

    // The new leaf measures into geometry on the next solve.
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), placements_before + 1);
    assert!(tree.texts.iter().any(|t| t == "c"));
  }

  #[test]
  fn append_without_existing_items_falls_back() {
    // `<ul></ul>` — nothing to anchor on; the caller rebuilds.
    let commands = vec![
      UiCommand::Element {
        tag: ElementTag::Ul,
        attrs: vec![],
        self_closing: false,
      },
      UiCommand::EndElement,
    ];
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    let mut patched = commands.clone();

    patched.splice(1..1, li("a"));

    assert!(tree.append_list_items(1, 3, &patched).is_none());
  }

  #[test]
  fn remove_drops_one_placement_and_shifts_downstream() {
    // <ul><li>a</li><li>b</li></ul><button>go</button> — drop "a".
    let commands = list_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    let placements_before = tree.cmd_index.len();
    let button_before = *tree.cmd_index.last().unwrap();

    // `<li>a</li>` occupies commands [1, 4).
    let range = tree
      .remove_list_item(1, 3)
      .expect("remove rides the fast path");

    assert_eq!(range.len(), 1, "one placement removed");
    assert_eq!(tree.cmd_index.len(), placements_before - 1);
    assert!(!tree.texts.iter().any(|t| t == "a"), "\"a\" is gone");
    assert!(tree.texts.iter().any(|t| t == "b"));

    // The button placement shifted back by the removed stride.
    let button_after = *tree.cmd_index.last().unwrap();

    assert_eq!(button_after, button_before - 3);

    // The remaining leaves still measure into geometry.
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), placements_before - 1);
  }

  #[test]
  fn remove_outside_any_placement_falls_back() {
    // A command range with no placed leaf in it — the caller rebuilds.
    let commands = list_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    // The `</ul>` at index 7 holds no placement.
    assert!(tree.remove_list_item(7, 1).is_none());
  }

  #[test]
  fn insert_adds_one_placement_between_items() {
    // <ul><li>a</li><li>b</li></ul><button>go</button> — insert "c"
    // before "b" (item b's `<li>` is at command 4).
    let commands = list_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    let placements_before = tree.cmd_index.len();
    let button = tree.texts.iter().position(|t| t == "go").unwrap();
    let button_cmd_before = tree.cmd_index[button];

    let mut patched = commands.clone();

    patched.splice(4..4, li("c"));

    let range = tree
      .insert_list_item(4, 3, &patched)
      .expect("mid insert rides the fast path");

    assert_eq!(range.len(), 1, "one new leaf placement");
    assert_eq!(tree.cmd_index.len(), placements_before + 1);
    assert!(tree.texts.iter().any(|t| t == "c"), "\"c\" was inserted");
    assert!(tree.texts.iter().any(|t| t == "a"));
    assert!(tree.texts.iter().any(|t| t == "b"));

    // Downstream command indices shifted up by the spliced stride.
    assert_eq!(tree.cmd_index[button], button_cmd_before + 3);

    // The inserted container lands between a's and b's in the list —
    // the mid-insert distinction from a tail append.
    let item_of = |t: &str| {
      let leaf = tree.nodes[tree.texts.iter().position(|x| x == t).unwrap()];

      tree.tree.parent(leaf).unwrap()
    };
    let item_a = item_of("a");
    let list = tree.tree.parent(item_a).unwrap();
    let kids = tree.tree.children(list).unwrap();
    let pos = |item| kids.iter().position(|&k| k == item).unwrap();

    assert_eq!(pos(item_of("c")), pos(item_a) + 1, "c sits right after a");
    assert_eq!(pos(item_of("b")), pos(item_a) + 2, "b shifted after c");

    // The new leaf measures into geometry on the next solve.
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), placements_before + 1);
  }

  #[test]
  fn move_reorders_item_and_remaps_indices() {
    // <ul><li>a</li><li>b</li></ul><button>go</button> — move b (block
    // at command 4) to the front: from_at=4 > to_at=1.
    let commands = list_stream();
    let mut tree = LayoutTree::build(&commands);

    tree.solve((320.0, 480.0));

    let placements_before = tree.cmd_index.len();

    // The post-move stream: b then a.
    let mut moved_stream = vec![UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    }];

    moved_stream.extend(li("b"));
    moved_stream.extend(li("a"));
    moved_stream.push(UiCommand::EndElement);
    moved_stream.push(UiCommand::Element {
      tag: ElementTag::Button,
      attrs: vec![],
      self_closing: false,
    });
    moved_stream.push(UiCommand::Text("go".into()));
    moved_stream.push(UiCommand::EndElement);

    tree
      .move_list_item(
        MovedItems {
          from_at: 4,
          to_at: 1,
          count: 3,
        },
        &moved_stream,
      )
      .expect("reorder rides the fast path");

    // No placement created or dropped — the same views, relocated.
    assert_eq!(tree.cmd_index.len(), placements_before);

    // b's container now precedes a's in the list children.
    let item_of = |t: &str| {
      let leaf = tree.nodes[tree.texts.iter().position(|x| x == t).unwrap()];

      tree.tree.parent(leaf).unwrap()
    };
    let item_a = item_of("a");
    let list = tree.tree.parent(item_a).unwrap();
    let kids = tree.tree.children(list).unwrap();
    let pos = |item| kids.iter().position(|&k| k == item).unwrap();

    assert_eq!(pos(item_of("b")), 0, "b moved to the front");
    assert_eq!(pos(item_a), 1, "a shifted after b");

    // b's leaf command remapped to the first item's text slot, a's
    // shifted back to the second.
    let cmd_of =
      |t: &str| tree.cmd_index[tree.texts.iter().position(|x| x == t).unwrap()];

    assert_eq!(cmd_of("b"), 2, "b's text now at the first item");
    assert_eq!(cmd_of("a"), 5, "a's text shifted to the second item");

    // Geometry still solves for every placement.
    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), placements_before);
  }

  #[test]
  fn general_multi_edit_replay_matches_rebuild() {
    use crate::aot::{ListViewOp, compute_list_ops};
    use crate::reactive::ListEdit;

    let ul = || UiCommand::Element {
      tag: ElementTag::Ul,
      attrs: vec![],
      self_closing: false,
    };

    // <ul>a b</ul> → remove b, insert c and d → <ul>a c d</ul>
    // (a mixed length-changing script: one remove, two inserts).
    let mut old = vec![ul()];
    old.extend(li("a"));
    old.extend(li("b"));
    old.push(UiCommand::EndElement);

    let mut new = vec![ul()];
    new.extend(li("a"));
    new.extend(li("c"));
    new.extend(li("d"));
    new.push(UiCommand::EndElement);

    let mut tree = LayoutTree::build(&old);

    tree.solve((320.0, 480.0));

    let ops = compute_list_ops(
      1,
      3,
      &[
        ListEdit::Remove { from: 1 },
        ListEdit::Insert { to: 1 },
        ListEdit::Insert { to: 2 },
      ],
    );

    for op in &ops {
      match *op {
        ListViewOp::Remove { at, count } => {
          tree.remove_list_item(at, count).expect("remove applies");
        }
        ListViewOp::Insert { at, count, index } => {
          tree
            .insert_list_item_general(at, count, index, &new)
            .expect("insert applies");
        }
      }
    }

    // The whole chain — script → ops → replayed splices (remove +
    // general insert) — lands the stream where a rebuild would.
    assert_eq!(tree.source, new, "source matches the rebuilt stream");
    assert!(tree.texts.iter().any(|t| t == "c"), "c inserted");
    assert!(tree.texts.iter().any(|t| t == "d"), "d inserted");
    assert!(!tree.texts.iter().any(|t| t == "b"), "b removed");

    let rects = tree.solve((320.0, 480.0));

    assert_eq!(rects.len(), 3, "three items after the edit");
  }

  /// §6 headline: mutating one of N items is O(dirty), not O(N). The
  /// view work — `apply_dirty`'s returned repaint set — is exactly one
  /// placement whether the list holds 10 items or 1000.
  #[test]
  fn apply_dirty_view_work_is_one_placement_regardless_of_n() {
    for n in [10usize, 100, 1000] {
      // N `<p>i</p>` labels: element, text leaf, end — per item.
      let mut commands = Vec::with_capacity(n * 3);

      for i in 0..n {
        commands.push(UiCommand::Element {
          tag: ElementTag::P,
          attrs: vec![],
          self_closing: false,
        });
        commands.push(UiCommand::Text(i.to_string()));
        commands.push(UiCommand::EndElement);
      }

      let mut tree = LayoutTree::build(&commands);

      tree.solve((400.0, 800.0));

      // Change the middle label's text only.
      let mid_text = (n / 2) * 3 + 1;
      let mut changed = commands.clone();

      changed[mid_text] = UiCommand::Text("changed".into());

      let mut dirty = DirtyCommands::with_capacity(commands.len());

      dirty.mark(mid_text as u32);

      let touched = tree.apply_dirty(&dirty, &changed);

      assert_eq!(
        touched.len(),
        1,
        "one repaint for N={n}, got {}",
        touched.len()
      );
      assert_eq!(touched[0].1, "changed");
    }
  }
}
