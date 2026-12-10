//! Template data compilation for reactive UI.
//!
//! Translates `Insn::Template` into a postcard-encoded byte
//! blob and a per-template list of event-handler symbols.
//! `emit_render_call` later builds a `ZoRuntimeContext` on
//! the stack and calls `_zo_run_native`. After every user
//! function is emitted, `generate_template_dispatchers`
//! synthesises one `_zo_dispatch_<id>(handler_idx, kind)`
//! per template that routes `widget_handler_index` →
//! handler closure via a `cmp / b.ne / adr / br` chain.

use super::{
  ARM64Gen, TEMPLATE_DISPATCHER_SYMBOL_OFFSET, TEMPLATE_SYMBOL_OFFSET,
  UI_ENTRY_SYMBOL,
};

use zo_emitter_arm::{X0, X2, X9};
use zo_interner::Symbol;
use zo_ui_protocol::UiCommand;
use zo_ui_protocol::codec;
use zo_value::ValueId;

impl<'a> ARM64Gen<'a> {
  /// Encode the template's command stream via postcard and
  /// stash it under `Symbol(id + TEMPLATE_SYMBOL_OFFSET)`.
  /// The bytes land in the output's rodata region alongside
  /// string literals; the symbol resolves to its file/load
  /// address via the `string_fixups` machinery, which
  /// already considers `template_offsets` when patching
  /// ADRs.
  ///
  /// Also records the template's event-handler symbol list
  /// in declaration order so `generate_template_dispatchers`
  /// can emit the matching `_zo_dispatch_<id>` switch.
  pub(super) fn handle_template(
    &mut self,
    id: ValueId,
    _name: Option<Symbol>,
    commands: &[UiCommand],
    recipe_handlers: &[&str],
  ) {
    // postcard::Error here means the workspace-derived
    // Serialize impl panicked or hit an internal limit —
    // both unrecoverable. Embed an empty payload so the
    // symbol still exists; the runtime surfaces the decode
    // failure cleanly via `_zo_run_native`'s eprintln.
    let bytes = codec::encode(commands).unwrap_or_default();
    let template_symbol = Symbol(id.0 + TEMPLATE_SYMBOL_OFFSET);

    // Collect UNIQUE event-handler names in first-seen
    // order. Two `@click={f}` attributes on different
    // widgets share the same handler function and must
    // map to the same dispatcher index. The runtime
    // mirror walks the same decoded command stream so its
    // dedupe produces an identical list.
    //
    // The position of a handler in this list IS the
    // `widget_handler_index` the runtime passes back into
    // `_zo_dispatch_<id>(idx, kind)`. Empty list → no
    // dispatcher emitted, `ctx.handle_event` stays null.
    //
    // The interner is held immutably here so we can't
    // intern fresh symbols — store the strings and let
    // `generate_template_dispatchers` resolve them
    // against `self.functions` later, whose keys were
    // interned by the executor at FunDef emission.
    let mut seen: std::collections::HashSet<String> =
      std::collections::HashSet::new();
    let mut handlers: Vec<String> = commands
      .iter()
      .filter_map(|cmd| match cmd {
        UiCommand::Event { handler, .. } => {
          if seen.insert(handler.clone()) {
            Some(handler.clone())
          } else {
            None
          }
        }
        _ => None,
      })
      .collect();

    // Per-row controls live in the list recipe, not `commands`, so
    // their dispatcher indices come AFTER the base handlers —
    // `build_registry` chains `lists[].recipe` onto `base` the same
    // way. The orders must match or clicks misroute.
    for &handler in recipe_handlers {
      if seen.insert(handler.to_string()) {
        handlers.push(handler.to_string());
      }
    }

    self.template_data.push((template_symbol, bytes));
    self.template_handlers.insert(id, handlers);
    self.has_templates = true;
  }

  /// Emit one `_zo_dispatch_<id>` function per template that has at
  /// least one event handler. Body shape:
  ///
  /// ```text
  /// cmp  x0, #0
  /// b.ne .next0
  /// mov  x0, x2          ; &Event → handler arg 0
  /// adr  x9, handler_0   ; function_addr_fixup
  /// br   x9              ; tail-call → handler returns to runtime
  /// .next0: cmp x0, #1
  /// b.ne .next1
  /// mov  x0, x2
  /// adr  x9, handler_1
  /// br   x9
  /// ...
  /// .nextN: ret          ; unknown idx, no-op
  /// ```
  ///
  /// The runtime invokes us as
  /// `_zo_dispatch_<id>(widget_idx, kind, event_ptr)`, so `event_ptr`
  /// lands in x2 per AAPCS. A handler is a non-capturing closure, so
  /// its `e: Event` parameter is arg 0 (x0); the per-block `mov x0,
  /// x2` forwards the payload once the `cmp` matched, leaving x0 free
  /// to hold the widget index for every preceding compare. The
  /// runtime owns the 8-byte Event struct, so its pointer stays valid
  /// for the handler body.
  ///
  /// `br x9` is a tail call — the handler returns straight to the
  /// runtime. `function_addr_fixups` resolves each `adr` once all
  /// callees are laid out. Must run AFTER every user function is
  /// emitted, or the fixups won't find the callee offsets.
  pub(super) fn generate_template_dispatchers(&mut self) {
    // Take to satisfy the borrow checker — we mutate
    // `self.emitter` etc. while walking the table.
    let handlers = std::mem::take(&mut self.template_handlers);

    // O(F) name → Symbol index built once instead of per
    // handler. Without this the inner `find` over
    // `self.functions.keys()` re-walked every function
    // for every event handler — quadratic for templates
    // with many handlers in a program with many fns.
    //
    // The value is the whole `(name, owning_pack)` key: a named
    // top-level `fun` is filed under its pack, and a fixup that
    // dropped the pack never found it.
    let key_by_name: std::collections::HashMap<
      String,
      (zo_interner::Symbol, Option<zo_interner::Symbol>),
    > = self
      .functions
      .keys()
      .copied()
      .map(|key| (self.interner.get(key.0).to_string(), key))
      .collect();

    // Per-block layout:
    //   cmp x0, #i      (compare the widget index)
    //   b.ne <next>     (mismatch → skip to the next block)
    //   mov x0, x2      (payload pointer → handler arg 0)
    //   x9 = <handler>  (address load, fixed up later)
    //   br  x9          (tail-call the handler)
    //   next block
    //
    // The `b.ne` is bound to the next block once the block is
    // emitted. A short offset would land mid-block on an
    // uninitialised x9 and segfault.

    for (id, names) in &handlers {
      if names.is_empty() {
        continue;
      }

      let dispatcher_symbol = Symbol(id.0 + TEMPLATE_DISPATCHER_SYMBOL_OFFSET);

      self
        .functions
        .insert((dispatcher_symbol, None), self.emitter.current_offset());

      for (i, handler_name) in names.iter().enumerate() {
        let Some(&handler_key) = key_by_name.get(handler_name) else {
          // Missing handler — unreachable for a well-formed program.
          // Skip the block so the dispatcher stays valid; the widget
          // just won't fire.
          continue;
        };

        // `cmp x0, #i` — the runtime passes the widget index in x0.
        // It's a u32, so the 64-bit compare is equivalent.
        self.emitter.emit_cmp_imm(X0, i as u16);

        let to_next_block = self.emitter.forward_bne();

        // `mov x0, x2` — payload → handler arg 0 (`e: Event`). Must
        // follow the `cmp`, which still needs the widget index in x0.
        self.emitter.emit_mov_reg(X0, X2);

        // `adr x9, handler_i` — resolved post-emission
        // by `function_addr_fixups`.
        let adr_pos = self.emitter.current_offset();

        self.emitter.emit_address_placeholder(X9);
        self.function_addr_fixups.push((adr_pos, handler_key));

        // `br x9` — tail call into the handler.
        self.emitter.emit_br(X9);
        self.emitter.bind_here(to_next_block);
      }

      // Trailing `ret` — unknown widget index falls
      // through to here and returns to the runtime
      // without invoking any handler.
      self.emitter.emit_ret();
    }

    // Restore the table so any downstream observer
    // (debug dumps, future passes) still sees it.
    self.template_handlers = handlers;
  }

  /// Generate the `_zo_ui_entry_point` function — returns
  /// a pointer to the first template's encoded bytes. Kept
  /// for the dlopen-style host loader path
  /// (`zo_ui_protocol::loader::LibraryLoader`); the
  /// `_zo_run_native` direct-call path bypasses it.
  pub(super) fn generate_ui_entry_point(&mut self) {
    let entry_symbol = Symbol(UI_ENTRY_SYMBOL);

    self
      .functions
      .insert((entry_symbol, None), self.emitter.current_offset());

    if let Some((symbol, _)) = self.template_data.first() {
      let fixup_pos = self.emitter.current_offset();

      self.string_fixups.push((fixup_pos, *symbol));
      self.emitter.emit_address_placeholder(X0);
    } else {
      self.emitter.emit_mov_imm(X0, 0);
    }

    self.emitter.emit_ret();
  }
}
