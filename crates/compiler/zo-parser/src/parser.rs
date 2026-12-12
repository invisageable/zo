use zo_error::{Error, ErrorKind};
use zo_reporter::report_error;
use zo_span::Span;
use zo_token::{LiteralStore, Token, TokenBuffer};
use zo_tokenizer::TokenizationResult;
use zo_tree::{NodeValue, Tree};

use serde::Serialize;

/// The result of parsing
#[derive(Serialize)]
pub struct ParsingResult {
  pub tree: Tree,
}

/// Parser state for tracking context
#[derive(Debug, Clone, Copy, PartialEq)]
enum ParserState {
  TopLevel,          // At module/file level
  FunctionSignature, // Inside function signature
  ParameterList,     // Inside parameter list
  Block,             // Inside a block {}
  Expression,        // Inside an expression
  TypeAnnotation,    // After : expecting type
  TemplateMode,      // Inside template content
  ModulePath,        // Inside load/pack path (direct emit)
  StyleBlock,        // Inside $: { ... } style block
}

/// Introducer info for tracking nested structures
#[derive(Debug)]
struct Introducer {
  /// The state we were in when this introducer was encountered
  state: ParserState,
  /// Token kind of the introducer (Fun, LParen, LBrace, etc.)
  token: Token,
  /// Index in the parse tree where this introducer was emitted
  node_index: u32,
  /// Start position for children of this introducer
  children_start: u32,
}

/// What the parser tracks for one open `match` or `when`.
#[derive(Clone, Copy, Debug)]
struct OperandScope {
  /// Whether it is an operand of the expression around it, which
  /// was parked when it opened.
  is_operand: bool,
  /// Whether a `when` has reached the `:` that starts its false
  /// arm. The next `:` then belongs to the `when` around it.
  has_colon: bool,
}

/// State machine-based parser
pub struct Parser<'a> {
  /// The source code as text.
  source: &'a str,
  /// The [`TokenBuffer`].
  tokens: &'a TokenBuffer,
  /// The [`LiteralStore`].
  literals: &'a LiteralStore,
  /// The linear postorder parse [`Tree`].
  tree: Tree,
  /// The position.
  pos: usize,
  /// The parser states.
  state: ParserState,
  /// The [`Introducer`] stack.
  introducer_stack: Vec<Introducer>,
  /// The expression buffer for reordering — (token, span, value).
  expr_buffer: Vec<(Token, Span, Option<NodeValue>)>,
  /// The operators stack — (token, precedence, associativity).
  operator_stack: Vec<(Token, u8, u8)>,
  /// Saved operator stacks for array indexing — the outer
  /// operators are parked here while the index expression
  /// is parsed, then restored on `]`.
  saved_op_stacks: Vec<Vec<(Token, u8, u8)>>,
  /// Saved expr buffers for array indexing.
  saved_expr_bufs: Vec<Vec<(Token, Span, Option<NodeValue>)>>,
  /// Spans for unary prefix operators (not in expr_buffer).
  unary_spans: Vec<(Token, Span)>,
  /// Saved unary spans for nested calls/indices.
  saved_unary_spans: Vec<Vec<(Token, Span)>>,
  /// True when a call, an index or a parenthesized group closed
  /// after the last buffered token. Such an operand is in the
  /// tree, not in `expr_buffer`, so the buffer alone cannot tell
  /// that the `-`, `*` or `&` that follows is a binary operator.
  last_was_value: bool,
  /// One entry for each open `match` and `when`.
  operand_scopes: Vec<OperandScope>,
  /// Nesting depth inside type annotation parens: Fn(...) or (ty, ty).
  type_paren_depth: u32,
}
impl<'a> Parser<'a> {
  const INTRODUCER_STACK_CAP: usize = 32;
  const EXPR_BUFFER_CAP: usize = 64;
  const OPERATOR_STACK_CAP: usize = 16;

  /// Creates a new [`Parser`] instance.
  pub fn new(tokenization: &'a TokenizationResult, source: &'a str) -> Self {
    Self {
      source,
      tokens: &tokenization.tokens,
      literals: &tokenization.literals,
      tree: Tree::new(),
      pos: 0,
      state: ParserState::TopLevel,
      introducer_stack: Vec::with_capacity(Self::INTRODUCER_STACK_CAP),
      expr_buffer: Vec::with_capacity(Self::EXPR_BUFFER_CAP),
      operator_stack: Vec::with_capacity(Self::OPERATOR_STACK_CAP),
      saved_op_stacks: Vec::new(),
      saved_expr_bufs: Vec::new(),
      unary_spans: Vec::new(),
      saved_unary_spans: Vec::new(),
      last_was_value: false,
      operand_scopes: Vec::new(),
      type_paren_depth: 0,
    }
  }

  #[inline(always)]
  fn current_span(&self) -> Span {
    if self.pos < self.tokens.kinds.len() {
      Span {
        start: self.tokens.starts[self.pos],
        len: self.tokens.lengths[self.pos],
      }
    } else if let Some(&start) = self.tokens.starts.last() {
      // Past the `Eof` token: anchor a zero-length caret at
      // end of source instead of byte 0, so a diagnostic
      // reported here still points where the input runs out.
      Span { start, len: 0 }
    } else {
      Span::ZERO
    }
  }

  #[inline(always)]
  fn peek(&self) -> Option<Token> {
    if self.pos + 1 < self.tokens.kinds.len() {
      Some(self.tokens.kinds[self.pos + 1])
    } else {
      None
    }
  }

  /// Reports a parse error at the current token.
  fn error(&self, kind: ErrorKind) {
    report_error(Error::new(kind, self.current_span()));
  }

  /// Reports a parse error at a specific position.
  fn error_at(&self, kind: ErrorKind, pos: usize) {
    let span = if pos < self.tokens.kinds.len() {
      Span {
        start: self.tokens.starts[pos],
        len: self.tokens.lengths[pos],
      }
    } else {
      self.current_span()
    };

    report_error(Error::new(kind, span));
  }

  /// Parses an array of tokens.
  pub fn parse(mut self) -> ParsingResult {
    while self.pos < self.tokens.kinds.len() {
      let kind = self.tokens.kinds[self.pos];

      if kind == Token::Eof {
        break;
      }

      self.process_token(kind);

      self.pos += 1;
    }

    self.flush_expr();

    while !self.introducer_stack.is_empty() {
      self.close_introducer();
    }

    // Debug output
    // self.debug_print_tree();

    ParsingResult { tree: self.tree }
  }

  fn process_token(&mut self, kind: Token) {
    // In style blocks, tokens emit directly — no expression
    // reordering, no type annotation, no keyword dispatch.
    if self.state == ParserState::StyleBlock {
      match kind {
        Token::LBrace => {
          let node_index = self.emit_node(Token::LBrace);

          self.introducer_stack.push(Introducer {
            state: ParserState::StyleBlock,
            token: Token::LBrace,
            node_index,
            children_start: self.tree.nodes.len() as u32,
          });
        }
        Token::RBrace => self.handle_rbrace_closer(),
        Token::StyleValue => {
          let span = self.current_span();
          let value = self.extract_value(Token::StyleValue);

          self.emit_node_internal(Token::StyleValue, span, value);
        }
        Token::Ident => {
          self.emit_node(Token::Ident);
        }
        _ => {
          self.emit_node(kind);
        }
      }

      return;
    }

    // ModulePath state: the path tail can carry a glob `*`
    // or a selective list `(a, b)`. These tokens normally
    // route through unary / operator / introducer paths,
    // which would scramble them. Emit them flat so the
    // executor sees the Load children as a simple stream:
    // `Load Ident ColonColon Ident ColonColon Star Semicolon`
    // or `Load Ident ColonColon LParen Ident Comma Ident RParen
    // Semicolon`.
    if self.state == ParserState::ModulePath {
      match kind {
        Token::Star | Token::LParen | Token::RParen | Token::Comma => {
          self.emit_node(kind);
          return;
        }
        _ => {}
      }
    }

    match kind {
      // Module statements
      Token::Load => self.handle_load_statement(),
      Token::Pack => self.handle_pack_statement(),

      // Introducers - these start new contexts
      Token::Fun | Token::Ffi | Token::Fn => {
        self.handle_fun_introducer(kind);
      }
      Token::Enum => self.handle_enum_keyword(),
      Token::Struct => self.handle_struct_keyword(),
      Token::Apply => self.handle_apply_keyword(),
      Token::Abstract => self.handle_abstract_keyword(),
      Token::Type => self.handle_type_alias_keyword(),
      Token::Group => self.handle_group_keyword(),
      Token::And => self.handle_and_keyword(),

      Token::LParen => self.handle_lparen_introducer(),
      Token::LBrace => self.handle_lbrace_introducer(),
      Token::LBracket => self.handle_lbracket(),

      // Closers - these end contexts
      Token::RParen => self.handle_rparen_closer(),
      Token::RBrace => self.handle_rbrace_closer(),
      Token::RBracket => self.handle_rbracket_closer(),

      // Special tokens that affect state
      Token::Colon => self.handle_colon(),
      Token::ColonEq => self.handle_colon_eq(),
      Token::TemplateAssign => self.handle_template_assign(),
      Token::Arrow => self.handle_arrow(),
      Token::FatArrow => self.handle_fat_arrow(),
      Token::Comma => self.handle_comma(),
      Token::Ellipsis => self.handle_ellipsis(),
      Token::Semicolon => self.handle_semicolon(),
      Token::Eq => self.handle_assignment(),

      // Compound assignment operators
      Token::PlusEq
      | Token::MinusEq
      | Token::StarEq
      | Token::SlashEq
      | Token::PercentEq
      | Token::AmpEq
      | Token::PipeEq
      | Token::CaretEq
      | Token::LShiftEq
      | Token::RShiftEq => self.handle_compound_assignment(kind),

      // Types
      _ if kind.is_ty() => self.handle_type(kind),

      // Unary operators (check context to distinguish from binary)
      Token::Bang => self.handle_unary_operator(kind),
      Token::Minus if self.is_unary_context() => {
        self.handle_unary_operator(Token::UnaryMinus)
      }
      Token::Star | Token::Amp if self.is_unary_context() => {
        self.handle_unary_operator(kind)
      }

      // Generic type parameters: <$T, $A> after fun/struct/
      // enum/apply/type. Must be checked before the operator
      // path, otherwise `<` would be parsed as less-than.
      Token::Lt
        if self.peek() == Some(Token::Dollar)
          || (self.peek() == Some(Token::Ident)
            && (self.state == ParserState::FunctionSignature
              || self.introducer_stack.last().is_some_and(|i| {
                matches!(
                  i.token,
                  Token::Struct
                    | Token::Enum
                    | Token::Apply
                    | Token::Type
                    | Token::Group
                )
              }))) =>
      {
        let in_generic_ctx = self.state == ParserState::FunctionSignature
          || self.introducer_stack.last().is_some_and(|i| {
            matches!(
              i.token,
              Token::Struct
                | Token::Enum
                | Token::Apply
                | Token::Type
                | Token::Group
            )
          });

        if in_generic_ctx {
          self.flush_expr();
          self.parse_type_params();
        } else {
          self.handle_operator(kind);
        }
      }

      // Fn type annotation in type context: buffer as part
      // of the type expression so the executor can see it.
      Token::FnType if self.state == ParserState::TypeAnnotation => {
        self
          .expr_buffer
          .push((Token::FnType, self.current_span(), None));
      }

      // Binary operators
      _ if self.is_operator(kind) => self.handle_operator(kind),

      // Style block: $: { ... }
      Token::Dollar if self.peek() == Some(Token::Colon) => {
        self.handle_style_block();
      }

      // Operands (identifiers, literals)
      _ if kind.is_operand() => self.handle_operand(kind),

      // Keywords that introduce statements.
      // In parameter lists, `mut` / `imu` / `own` are receiver
      // modifiers (e.g. `mut self`, `own self`) — emit them
      // directly so the executor can read the receiver mode.
      Token::Mut | Token::Imu | Token::Own
        if self.state == ParserState::ParameterList =>
      {
        let span = self.current_span();

        self.emit_node_internal(kind, span, None);
      }
      Token::Imu | Token::Mut | Token::Val => self.handle_binding_keyword(kind),

      // Control flow keywords
      Token::If => self.handle_if_keyword(),
      Token::Else => self.handle_else_keyword(),
      Token::When => self.handle_when_keyword(),
      Token::While => self.handle_while_keyword(),
      Token::For => {
        // Inside `apply X for Y { ... }`, `for` is part of
        // the apply syntax, not a for-loop.
        if self
          .introducer_stack
          .last()
          .is_some_and(|i| i.token == Token::Apply)
        {
          self.flush_expr();
          self.emit_node(Token::For);
        } else {
          self.handle_for_keyword();
        }
      }
      Token::Match => self.handle_match_keyword(),
      Token::Return => self.handle_return_keyword(),

      // Structured-concurrency keywords.
      // `nursery { body }` — introducer for a task scope;
      // auto-closes when its `{}` block closes.
      // `spawn fn(args)` — introducer; the call subtree
      // becomes its body, closes on `;`.
      // `await expr` — prefix-unary; stashed via the same
      // mechanism as `!` and drained postfix after the
      // operand so it works in mid-expression contexts
      // (e.g. `showln(await task)`).
      Token::Nursery => self.handle_nursery_keyword(),
      Token::Select => self.handle_select_keyword(),
      Token::Spawn => self.handle_spawn_keyword(),
      Token::Supervise => self.handle_supervise_keyword(),
      Token::Await => self.handle_unary_operator(kind),

      // Directives
      Token::Hash => self.handle_directive(),

      // Attributes (`%% name.`, `%% name(arg).`, `%% name = value.`)
      Token::Attribute => self.handle_attribute(),

      // Modifier syntax: ident@ident (e.g., check@lt)
      Token::At => self.handle_at(),

      // Style value tokens
      Token::StyleValue => {
        let span = self.current_span();
        let value = self.extract_value(Token::StyleValue);

        self.emit_node_internal(Token::StyleValue, span, value);
      }

      // Template tokens
      Token::TemplateFragmentStart => self.handle_template_fragment_start(),
      Token::TemplateFragmentEnd => self.handle_template_fragment_end(),
      Token::LAngle => self.handle_langle(),
      Token::RAngle => self.handle_rangle(),
      Token::Gt if self.state == ParserState::TemplateMode => {
        self.handle_rangle()
      }
      Token::Slash | Token::Slash2 => self.handle_slash(),
      Token::TemplateText => self.handle_template_text(),

      // Ternary delimiters: flush the expression so
      // operators in the condition/arms are correctly
      // placed before ? and : in the tree.
      Token::Question
        if self
          .introducer_stack
          .last()
          .is_some_and(|i| i.token == Token::When) =>
      {
        self.flush_expr();
        self.emit_node(kind);
      }

      // Type cast: expr as Type.
      // Flush the expression (LHS), emit As, then emit the
      // target type directly so it appears right after As in
      // the tree (the executor reads tree[index+1] for the type).
      Token::As => {
        self.flush_expr();
        self.emit_node(Token::As);

        // Peek at the next token — if it's a type, consume
        // and emit it now so it's adjacent to As in the tree.
        if self.pos + 1 < self.tokens.kinds.len()
          && self.tokens.kinds[self.pos + 1].is_ty()
        {
          self.pos += 1;
          self.emit_node(self.tokens.kinds[self.pos]);
          // The cast is a complete operand in the tree: a `-`
          // after it subtracts, `x as float - 1.0`.
          self.last_was_value = true;
        }
      }

      // Enum variant access: Foo::Ok
      Token::ColonColon => {
        self.flush_expr();
        self.emit_node(kind);
      }

      // `any` has two roles. At TypeAnnotation it's the
      // dyn-dispatch modifier — consume `any Ident` into
      // a single `Token::Any` node carrying the
      // abstract's symbol. Everywhere else it's a member
      // name (keywords-as-members), routed through the
      // normal `handle_operand(Ident)` path; the
      // tokenizer pre-interned "any" in the literals
      // table so `extract_value(Ident)` finds it.
      Token::Any => {
        if self.state == ParserState::TypeAnnotation
          && self.pos + 1 < self.tokens.kinds.len()
          && self.tokens.kinds[self.pos + 1] == Token::Ident
        {
          let next_lit_idx = self.tokens.literal_indices[self.pos + 1] as usize;
          let abs_sym = self.literals.identifiers[next_lit_idx];
          let span = self.current_span();

          self.expr_buffer.push((
            Token::Any,
            span,
            Some(NodeValue::Symbol(abs_sym)),
          ));
          self.pos += 1;
        } else {
          self.handle_operand(Token::Ident);
        }
      }

      // Everything else gets emitted as-is
      _ => {
        self.emit_node(kind);
      }
    }
  }

  fn handle_load_statement(&mut self) {
    self.flush_expr();

    let node_index = self.emit_node(Token::Load);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Load,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::ModulePath;
  }

  fn handle_pack_statement(&mut self) {
    self.flush_expr();

    let node_index = self.emit_node(Token::Pack);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Pack,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::ModulePath;
  }

  /// Parses `<$T, $A, $B>` type parameter lists.
  /// Emits each `$T` as `Dollar` + `Ident` nodes.
  /// Called when `Lt` is seen in `FunctionSignature` state
  /// with `Dollar` as the next token.
  fn parse_type_params(&mut self) {
    // Emit `<` as LAngle (generic open, not less-than).
    let span = self.current_span();

    self.emit_node_internal(Token::LAngle, span, None);

    // Parse $T, $A, ... until >
    loop {
      self.pos += 1;

      if self.pos >= self.tokens.kinds.len() {
        break;
      }

      let kind = self.tokens.kinds[self.pos];

      match kind {
        Token::Gt => {
          let span = self.current_span();

          self.emit_node_internal(Token::RAngle, span, None);

          break;
        }
        Token::Dollar => {
          let span = self.current_span();

          self.emit_node_internal(Token::Dollar, span, None);

          // Next should be the type param name ident.
          if self.peek() == Some(Token::Ident) {
            self.pos += 1;

            let span = self.current_span();
            let value = self.extract_value(Token::Ident);

            self.emit_node_internal(Token::Ident, span, value);

            // Optional constraint: `$T: Abstract` or
            // `$T: Abstract + Abstract2 + …`. Multi-bound
            // syntax emits each `Plus` and `Ident` as
            // siblings in the tree so the executor's
            // bound-scanner walks the chain linearly.
            if self.peek() == Some(Token::Colon) {
              self.pos += 1;
              let span = self.current_span();

              self.emit_node_internal(Token::Colon, span, None);

              if self.peek() == Some(Token::Ident) {
                self.pos += 1;
                let span = self.current_span();
                let value = self.extract_value(Token::Ident);

                self.emit_node_internal(Token::Ident, span, value);

                // Loop `+ <Abstract>` continuations.
                while self.peek() == Some(Token::Plus)
                  && self.tokens.kinds.get(self.pos + 2) == Some(&Token::Ident)
                {
                  self.pos += 1; // step to `+`.
                  let span = self.current_span();
                  self.emit_node_internal(Token::Plus, span, None);

                  self.pos += 1; // step to ident.
                  let span = self.current_span();
                  let value = self.extract_value(Token::Ident);
                  self.emit_node_internal(Token::Ident, span, value);
                }
              }
            }
          }
        }
        Token::Comma => {
          let span = self.current_span();

          self.emit_node_internal(Token::Comma, span, None);
        }
        // Bare ident without $ — report helpful error.
        Token::Ident => {
          self.error_at(ErrorKind::MissingDollarPrefix, self.pos);

          break;
        }
        _ => break,
      }
    }
  }

  fn handle_fun_introducer(&mut self, token: Token) {
    self.flush_expr();

    // `fun` must be followed by an identifier (name)
    // or `(` for closures (fn). `Token::Any` is accepted
    // here too — keywords-as-members: reserved keywords
    // remain usable as name slots so the standard
    // library can ship methods like `arr.any(pred)`
    // without colliding with the `any Abstract` type
    // modifier.
    if token == Token::Fun
      && self
        .peek()
        .is_some_and(|n| !matches!(n, Token::Ident | Token::Pub | Token::Any))
    {
      self.report_expected_name(self.pos + 1);
    }

    let node_index = self.emit_node(token);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::FunctionSignature;
  }

  fn handle_lparen_introducer(&mut self) {
    // Inside Fn(...) type annotation, buffer ( as part of type
    if self.state == ParserState::TypeAnnotation {
      self
        .expr_buffer
        .push((Token::LParen, self.current_span(), None));

      self.type_paren_depth += 1;

      return;
    }

    // In function signature, this starts parameter list
    if self.state == ParserState::FunctionSignature {
      self.flush_expr();

      let node_index = self.emit_node(Token::LParen);

      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LParen,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      self.state = ParserState::ParameterList;
    } else {
      // Expression-context `(` — handles BOTH calls
      // `foo(...)` and grouping `(expr)`. Do NOT flush the
      // outer operator stack (the old bug drained pending
      // ops like `+` in `3 + foo()`, turning it into
      // `(3 + foo) call`).
      //
      // Strategy:
      //   1. Drain `.` from op_stack so the callee chain
      //      `a.b` is in postorder before the call.
      //   2. Emit all "settled" entries from the buffer:
      //      values + already-flushed operators. An
      //      operator is "active" (still in op_stack) if
      //      its RIGHTMOST occurrence in the buffer is the
      //      one currently parked — earlier copies of the
      //      same token have already been moved to their
      //      final postorder position.
      //   3. Save the remaining active operators +
      //      untouched unary spans onto the save-stacks.
      //   4. Emit `(`, push an LParen introducer so the
      //      matching `)` can restore outer state.
      //   5. Reset inner state; the inner expression runs
      //      in a fresh shunting-yard scope.
      //
      // The two cases collapse onto the same code path:
      // for a group the buffer tail is an operator, so
      // nothing "callee-shaped" is emitted before `(`; for
      // a call the buffer tail is a value (the callee),
      // which gets emitted before `(` along with any
      // dot-chain that precedes it.
      //
      // `&&`/`||` pending: the short-circuit branch must be
      // emitted before the RHS, so flush through the logical
      // op now — but keep the trailing callee chain for the
      // call below. A full flush would bind the callee as the
      // op's right operand and then call the resulting bool.
      self.park_outer_expression();

      let node_index = self.emit_node(Token::LParen);
      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LParen,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });
      self.state = ParserState::Expression;
      // The scope inside starts with no operand, even when the
      // callee is itself a call that just closed: `pick()(-5)`.
      self.last_was_value = false;
    }
  }

  /// Parks the expression around an operand that goes straight
  /// to the tree: a call, a group, or a `match` used as a value.
  /// The operands already settled are emitted, and the operators
  /// still waiting for their right side are saved, so the operand
  /// is parsed in a scope of its own. `restore_outer_expression`
  /// undoes it when the operand closes.
  fn park_outer_expression(&mut self) {
    if let Some(split) = self
      .expr_buffer
      .iter()
      .rposition(|(t, _, _)| matches!(t, Token::AmpAmp | Token::PipePipe))
    {
      self
        .operator_stack
        .retain(|(t, _, _)| !matches!(t, Token::AmpAmp | Token::PipePipe));

      let tail = self.expr_buffer.split_off(split + 1);
      let head = std::mem::replace(&mut self.expr_buffer, tail);

      for (token, span, value) in head {
        self.emit_node_internal(token, span, value);
      }
    }

    while let Some(&(op_tok, op_prec, _)) = self.operator_stack.last() {
      if op_prec >= 12 {
        self.operator_stack.pop();
        if let Some(pos) =
          self.expr_buffer.iter().rposition(|(t, _, _)| *t == op_tok)
        {
          let op = self.expr_buffer.remove(pos);
          self.expr_buffer.push(op);
        }
      } else {
        break;
      }
    }
    let active: Vec<(Token, usize)> = self
      .operator_stack
      .iter()
      .filter_map(|(tok, _, _)| {
        self
          .expr_buffer
          .iter()
          .rposition(|(t, _, _)| *t == *tok)
          .map(|p| (*tok, p))
      })
      .collect();
    let old_buffer = std::mem::take(&mut self.expr_buffer);
    let mut remaining = Vec::with_capacity(old_buffer.len());
    for (i, entry) in old_buffer.into_iter().enumerate() {
      let is_active = active.iter().any(|(t, p)| *t == entry.0 && *p == i);
      if is_active {
        remaining.push(entry);
      } else {
        self.emit_node_internal(entry.0, entry.1, entry.2);
      }
    }
    self
      .saved_op_stacks
      .push(std::mem::take(&mut self.operator_stack));
    self.saved_expr_bufs.push(remaining);
    self
      .saved_unary_spans
      .push(std::mem::take(&mut self.unary_spans));
  }

  /// Starts a `match` or a `when`. One that follows `{`, `}` or
  /// `;` starts a statement. Anywhere else it is an operand, and
  /// the expression around it waits for its value:
  /// `a + match k { … } - n`.
  fn open_operand_scope(&mut self) {
    let is_operand = self.pos > 0
      && !matches!(
        self.tokens.kinds[self.pos - 1],
        Token::LBrace | Token::RBrace | Token::Semicolon
      );

    if is_operand {
      self.park_outer_expression();
    } else {
      self.flush_expr();
    }

    self.operand_scopes.push(OperandScope {
      is_operand,
      has_colon: false,
    });
  }

  /// Ends a `match` or a `when` that was an operand: the
  /// operators before it come back.
  fn close_operand_scope(&mut self, token: Token) {
    if !self
      .operand_scopes
      .pop()
      .is_some_and(|scope| scope.is_operand)
    {
      return;
    }

    self.restore_outer_expression();

    if token == Token::Match {
      // The match is an operand in the tree: a `-` after it
      // subtracts, and a prefix operator before it applies to
      // its value.
      self.last_was_value = true;
      self.drain_unary_after_postfix_close();
    } else {
      // A prefix operator before the `when` applies to its
      // value, before any operator it interrupted:
      // `a + -when c ? 1 : 2`.
      while let Some((token, span)) = self.unary_spans.pop() {
        self.emit_node_internal(token, span, None);
      }

      // A `when` runs to the end of its expression, so nothing
      // can follow it there: the operators it interrupted are
      // complete.
      self.flush_expr();
    }
  }

  /// Brings back the operators `park_outer_expression` saved.
  fn restore_outer_expression(&mut self) {
    if let Some(ops) = self.saved_op_stacks.pop() {
      self.operator_stack = ops;
    }

    if let Some(buf) = self.saved_expr_bufs.pop() {
      self.expr_buffer = buf;
    }

    if let Some(outer) = self.saved_unary_spans.pop() {
      self.unary_spans = outer;
    }
  }

  fn handle_lbrace_introducer(&mut self) {
    if self.state == ParserState::TemplateMode {
      // In template mode, { starts interpolation
      self.flush_expr();

      let node_index = self.emit_node(Token::LBrace);

      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LBrace,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      // Switch to expression mode for interpolation content
      self.state = ParserState::Expression;
    } else {
      // Normal block handling
      self.flush_expr();

      let node_index = self.emit_node(Token::LBrace);

      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LBrace,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      self.state = ParserState::Block;
    }
  }

  fn handle_lbracket(&mut self) {
    // [ can be:
    // 1. Array type: []int (in type annotation context)
    // 2. Array literal: [1, 2, 3] or [true * n]
    // 3. Array indexing: arr[i]

    // Check context
    if self.state == ParserState::TypeAnnotation {
      // This is array type syntax: []int
      // Buffer it for reordering with the identifier
      self
        .expr_buffer
        .push((Token::LBracket, self.current_span(), None));
      // Keep TypeAnnotation state for the type that follows
    } else if matches!(self.state, ParserState::Expression | ParserState::Block)
      && (!self.expr_buffer.is_empty() || self.last_was_value)
    {
      // Array indexing: emit the array name (if in buffer).
      // For chained indexing (a[i][j]), the buffer is empty
      // but last_was_value is true from the prior `]`.
      //
      // Before popping the receiver, emit every VALUE that
      // precedes it in the buffer — those are operands of
      // the OUTER expression (`key` in `key < data[mid]`)
      // that must appear in the tree BEFORE the receiver
      // so the binop's pop order (rhs then lhs) produces
      // the right operands. Operator placeholders stay in
      // the buffer: they'll be moved to the end by the
      // normal `flush_expr` shunting-yard step later. The
      // bug this fixes: for `key < data[mid]`, `data` was
      // emitted first and `key` later, inverting the
      // comparison to `data[mid] < key`.
      // Flush pending Dot (member-access) operators before
      // parking the operator stack. Without this, `m.verts[i]`
      // produces tree `m, verts, [, i, ], Dot` — the Dot is
      // deferred past the bracket group, so the executor sees
      // `verts` as a standalone ident (not a field name) and
      // reports "Undefined variable." Committing the Dot now
      // yields `m, verts, Dot, [, i, ]` — the correct order.
      while self
        .operator_stack
        .last()
        .is_some_and(|(t, _, _)| *t == Token::Dot)
      {
        self.operator_stack.pop();

        if let Some(pos) = self
          .expr_buffer
          .iter()
          .rposition(|(t, _, _)| *t == Token::Dot)
        {
          let op = self.expr_buffer.remove(pos);

          self.expr_buffer.push(op);
        }
      }

      // Emit everything except the receiver. Operators
      // still pending in `operator_stack` (their RIGHTMOST
      // buffer occurrence hasn't been committed) must stay
      // in the buffer so `flush_expr` can place them in
      // their final postfix position after the subscript
      // returns. Operators whose last buffer position is
      // NOT the current op_stack entry are already at their
      // final postfix slot — emit them inline, otherwise
      // the subscript result becomes a stray operand for
      // the outer binop (e.g. `lo < 3 && a[lo]` used to emit
      // `lo, 3, a, [, lo, ], <` — `<` landed after the
      // subscript and popped `a[lo]`/`3` instead of `lo`/`3`).
      let mut i = 0;

      while i < self.expr_buffer.len().saturating_sub(1) {
        let tok = self.expr_buffer[i].0;

        if self.op_precedence(tok).is_some() {
          let is_last_occurrence =
            !self.expr_buffer[i + 1..].iter().any(|(t, _, _)| *t == tok);
          let in_op_stack =
            self.operator_stack.iter().any(|(t, _, _)| *t == tok);

          if is_last_occurrence && in_op_stack {
            // Pending operator — leave in buffer.
            i += 1;
          } else {
            let (t, s, v) = self.expr_buffer.remove(i);

            self.emit_node_internal(t, s, v);
          }
        } else {
          let (t, s, v) = self.expr_buffer.remove(i);

          self.emit_node_internal(t, s, v);
        }
      }

      if let Some((tok, span, val)) = self.expr_buffer.pop() {
        self.emit_node_internal(tok, span, val);
      }
      self.last_was_value = false;

      // Park outer context while we parse the index.
      let saved_ops = std::mem::take(&mut self.operator_stack);
      let saved_buf = std::mem::take(&mut self.expr_buffer);
      let saved_unary = std::mem::take(&mut self.unary_spans);

      self.saved_op_stacks.push(saved_ops);
      self.saved_expr_bufs.push(saved_buf);
      self.saved_unary_spans.push(saved_unary);

      let node_index = self.emit_node(Token::LBracket);

      // Push as introducer for the index expression
      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LBracket,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      // Expect index expression
      self.state = ParserState::Expression;
    } else {
      // This is array literal: [1, 2, 3]
      self.flush_expr();

      // The `]` restores what its `[` parked, for a literal as
      // for an index. Parking the empty scope here keeps the
      // pair balanced: without it the `]` took the operators the
      // enclosing call had parked, `a + f([b, c]) - n`.
      self
        .saved_op_stacks
        .push(std::mem::take(&mut self.operator_stack));
      self
        .saved_expr_bufs
        .push(std::mem::take(&mut self.expr_buffer));
      self
        .saved_unary_spans
        .push(std::mem::take(&mut self.unary_spans));

      let node_index = self.emit_node(Token::LBracket);

      // Push as introducer
      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::LBracket,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      // Expect array elements
      self.state = ParserState::Expression;
    }
  }

  fn handle_rparen_closer(&mut self) {
    // Inside Fn(...) type annotation, buffer ) as part of type
    if self.type_paren_depth > 0 {
      self
        .expr_buffer
        .push((Token::RParen, self.current_span(), None));

      self.type_paren_depth -= 1;

      return;
    }

    self.flush_expr();

    // Cascade-close any inline closures whose body
    // terminates at this `)`. Without this, `arr.map(fn(x)
    // => x)` leaves the Fn introducer open — it would only
    // close at the next `;`, swallowing the outer call's
    // RParen and Semicolon as Fn children.
    //
    // The cascade also closes a synthetic
    // `TemplateFragmentStart` opened by
    // the closure-body template door when
    // that fragment sits directly above an `Fn` — i.e. it's
    // the closure body's wrapper, not a top-level
    // `imu view ::= <body>` whose synthetic fragment must
    // survive until `;`.
    self.close_inline_values();

    // Distinguish expression-context `)` (call or group)
    // from ParameterList `)` — the former restores the
    // outer op/buffer stacks saved by LParen; the latter
    // just closes the param list without stack restore.
    let is_expr_paren = matches!(
      self.introducer_stack.last(),
      Some(intro)
        if intro.token == Token::LParen
          && intro.state != ParserState::FunctionSignature
    );

    if matches!(
      self.introducer_stack.last(),
      Some(intro) if intro.token == Token::LParen
    ) {
      self.close_introducer();
      self.emit_node(Token::RParen);
    } else {
      self.emit_node(Token::RParen);
    }

    if is_expr_paren {
      if let Some(ops) = self.saved_op_stacks.pop() {
        self.operator_stack = ops;
      }
      if let Some(buf) = self.saved_expr_bufs.pop() {
        self.expr_buffer = buf;
      }

      // The LParen handler only saved `unary_spans` for
      // expression-context parens; the FunctionSignature /
      // ParameterList branch never pushes onto
      // `saved_unary_spans`. Restoring here must be paired
      // with the save — otherwise `fn(x)`'s closing `)`
      // would pop the outer call's saved unary entry
      // (e.g. the `!` from `!nums.any(fn(x) => ...)`) and
      // drain it inside the closure body at the next
      // `flush_expr`, putting `Bang` between the param
      // list and `=>`.
      if let Some(outer) = self.saved_unary_spans.pop() {
        self.unary_spans = outer;
      }
    }

    // Drain any pending unary ops that apply to the complete
    // call/group result (e.g. `!f(x)`) — held back when a postfix
    // continuation follows so `!f(x).done` binds the `!` to the
    // whole chain (`!(f(x).done)`, not `(!f(x)).done`).
    self.drain_unary_after_postfix_close();

    // A closed paren is a value-producing context.
    self.last_was_value = true;
  }

  fn handle_rbrace_closer(&mut self) {
    self.flush_expr();

    // Last match arm with no trailing comma: `_ => return 2 }`.
    // The `}` is the boundary of the `return`, as the comma is
    // for the arms before it.
    self.close_return_at_boundary();

    // Inline closure boundary: `@click={fn() => expr}`.
    // The `}` belongs to the enclosing LBrace, not the Fn.
    // Close the Fn introducer first so the LBrace handler
    // below can find its matching LBrace.
    if let Some(top) = self.introducer_stack.last()
      && top.token == Token::Fn
    {
      self.close_introducer();
    }

    // Tail-position template: `fun f() -> </> { <h1>x</h1> }`.
    // The root tag already closed (the tokenizer is back in
    // code mode), but the synthetic fragment has no `;` to
    // close it — this `}` is its boundary, and it belongs to
    // the enclosing block, not the fragment.
    if let Some(top) = self.introducer_stack.last()
      && top.token == Token::TemplateFragmentStart
    {
      self.close_introducer();
    }

    // Template interpolation directive: `{#html expr}`.
    // The `Hash` introducer is normally closed on `;`, but
    // inside a template interpolation there is no `;` — the
    // directive spans until the matching `}`. Close the Hash
    // introducer here so the enclosing LBrace is on top.
    if let Some(top) = self.introducer_stack.last()
      && top.token == Token::Hash
    {
      self.close_introducer();
    }

    // Ternary inside template interpolation: `{when c ? a : b}`.
    // `When` is normally closed on `;`, but inside a `{…}`
    // interp there is no `;` — the ternary ends at the
    // matching `}`. Without this close, the When introducer
    // stays open and adopts every following sibling
    // (TemplateText, TemplateFragmentEnd, even `#render`) as a
    // child of the ternary, which then propagates into the
    // fragment's `children_end` and silently skips
    // `#render view;` in the executor.
    self.close_inline_values();

    // Check if we have a matching LBrace introducer
    if let Some(introducer) = self.introducer_stack.last() {
      if introducer.token == Token::LBrace {
        // Check if this was a template interpolation
        let was_template_interpolation =
          introducer.state == ParserState::TemplateMode;

        // Close the block introducer BEFORE emitting RBrace
        // This ensures RBrace is a sibling, not a child
        self.close_introducer();
        self.emit_node(Token::RBrace);

        // Return to template mode for interpolation.
        if was_template_interpolation {
          self.state = ParserState::TemplateMode;
          return;
        }

        // After closing block, check if we need to close a control flow
        // introducer
        if let Some(parent) = self.introducer_stack.last() {
          if parent.token == Token::If {
            // Only close the if introducer when there's no else clause
            // following This correctly handles if-else and
            // if-else-if chains
            if self.peek() != Some(Token::Else) {
              self.close_introducer();
            }
          } else if parent.token == Token::While || parent.token == Token::For {
            // While/For is complete after its block
            self.close_introducer();
          } else if parent.token == Token::Nursery {
            // Nursery is complete after its body block.
            self.close_introducer();
          } else if parent.token == Token::Select {
            // Select is complete after its arm block.
            self.close_introducer();
          } else if parent.token == Token::Supervise {
            // Supervise is complete after its body
            // block — same cascade hook as nursery.
            self.close_introducer();
          } else if parent.token == Token::When {
            // Ternary ends at block boundary
            self.close_introducer();
          } else if parent.token == Token::Match {
            // `match` is complete once its arm block `}` is
            // closed. Arm content is already flattened inside
            // the LBrace child.
            self.close_introducer();
          } else if matches!(parent.token, Token::Fun | Token::Fn | Token::Ffi)
          {
            // Function/closure is complete after body.
            self.close_introducer();
          } else if matches!(
            parent.token,
            Token::Enum | Token::Struct | Token::Apply | Token::Abstract
          ) {
            self.close_introducer();
          } else if parent.token == Token::Dollar {
            // Style block is complete after its outer brace.
            self.close_introducer();
          }
        }
      } else {
        // Mismatched delimiter
        self.emit_node(Token::RBrace);
      }
    } else {
      // No matching introducer
      self.emit_node(Token::RBrace);
    }
  }

  /// Drain pending prefix-unary ops (`!`, unary `-`/`&`/`*`,
  /// `await`) as nodes after a postfix group (`[i]` / `(args)`)
  /// closes — but hold them back when another postfix continuation
  /// (`.field`, `[i]`, `(args)`) follows, so the unary binds to the
  /// whole chain: `!v[0].done` is `!(v[0].done)`, not
  /// `(!v[0]).done`. The held ops drain at the chain's end via
  /// `flush_expr`, mirroring the value-emission guard.
  fn drain_unary_after_postfix_close(&mut self) {
    if matches!(
      self.peek(),
      Some(Token::Dot | Token::LBracket | Token::LParen)
    ) {
      return;
    }

    while let Some((tok, sp)) = self.unary_spans.pop() {
      self.emit_node_internal(tok, sp, None);
    }
  }

  fn handle_rbracket_closer(&mut self) {
    // Special case: in type annotation, ] is part of array type
    if self.state == ParserState::TypeAnnotation {
      // Buffer it for reordering
      self
        .expr_buffer
        .push((Token::RBracket, self.current_span(), None));
      // Stay in TypeAnnotation state for the element type
      return;
    }

    self.flush_expr();
    self.close_inline_values();

    // Check if we have a matching LBracket introducer
    if let Some(introducer) = self.introducer_stack.last() {
      if introducer.token == Token::LBracket {
        // Emit RBracket
        self.emit_node(Token::RBracket);
        self.close_introducer();

        // Restore outer operator/expr context saved when
        // entering array indexing `[`.
        if let Some(ops) = self.saved_op_stacks.pop() {
          self.operator_stack = ops;
        }

        if let Some(buf) = self.saved_expr_bufs.pop() {
          self.expr_buffer = buf;
        }

        // Restore outer unary ops saved by LBracket.
        if let Some(outer) = self.saved_unary_spans.pop() {
          self.unary_spans = outer;
        }

        // Drain pending unary ops that apply to the complete
        // index result (e.g. `!v[0]`) — held back when a postfix
        // continuation follows so `!v[0].done` binds the `!` to
        // the whole chain (`!(v[0].done)`, not `(!v[0]).done`).
        self.drain_unary_after_postfix_close();
      } else {
        // Mismatched delimiter - emit anyway
        self.emit_node(Token::RBracket);
      }
    } else {
      // No matching introducer - just emit
      self.emit_node(Token::RBracket);
    }

    self.last_was_value = true;
  }

  fn handle_colon(&mut self) {
    // Ternary false-arm delimiter — flush the true
    // arm expression so operators land correctly.
    if self
      .introducer_stack
      .last()
      .is_some_and(|i| i.token == Token::When)
    {
      self.flush_expr();

      // A `when` that already has its `:` is the whole true arm
      // of the one around it, and this `:` ends it:
      // `when c ? when d ? 1 : 2 : 3`.
      while self
        .operand_scopes
        .last()
        .is_some_and(|scope| scope.has_colon)
        && self
          .introducer_stack
          .last()
          .is_some_and(|i| i.token == Token::When)
      {
        self.close_introducer();
      }

      if let Some(scope) = self.operand_scopes.last_mut() {
        scope.has_colon = true;
      }

      self.emit_node(Token::Colon);

      return;
    }

    if self.state == ParserState::ParameterList {
      // In parameter list, : starts type annotation
      // We need to reorder: `a : int` becomes `a int :`
      // The identifier should already be in expr_buffer
      // Don't flush yet - we'll collect the type first
      self.state = ParserState::TypeAnnotation;
    } else if self.state == ParserState::Expression {
      // Check if we're in a variable declaration context
      if let Some(introducer) = self.introducer_stack.last()
        && matches!(introducer.token, Token::Imu | Token::Mut | Token::Val)
      {
        // In variable declaration, start type annotation
        self.state = ParserState::TypeAnnotation;
        return;
      }

      // `abstract Name : Parent { ... }` — colon under
      // an `Abstract` introducer with no `LBrace` yet is
      // the unique signature for inheritance syntax.
      // Inheritance would force chained vtable lookups;
      // flat single-level abstracts are the design.
      if let Some(introducer) = self.introducer_stack.last()
        && introducer.token == Token::Abstract
      {
        self.error(ErrorKind::AbstractInheritanceUnsupported);
      }

      // Otherwise treat as regular token
      self.handle_operand(Token::Colon);
    } else {
      // Otherwise treat as regular token
      self.handle_operand(Token::Colon);
    }
  }

  fn handle_colon_eq(&mut self) {
    // := operator for type inference in variable declarations
    self.flush_expr();
    self.emit_node(Token::ColonEq);

    self.state = ParserState::Expression; // Next expect initializer expression
  }

  fn handle_arrow(&mut self) {
    // Inside Fn(...) -> R type annotation, buffer ->
    if self.state == ParserState::TypeAnnotation {
      self
        .expr_buffer
        .push((Token::Arrow, self.current_span(), None));

      return;
    }

    // Arrow marks return type in function signature
    self.flush_expr();
    self.emit_node(Token::Arrow);

    self.state = ParserState::TypeAnnotation;
  }

  fn handle_fat_arrow(&mut self) {
    // Fat arrow marks inline closure body: fn(x) => expr
    self.flush_expr();

    // Grammar: `while`/`for`/`loop` either take the
    // block form (`while cond { ... }`) OR the line
    // form (`while cond => expr`) — disjoint. Mixing
    // them as `while cond => { ... }` reads as a
    // single-expression body whose expression happens
    // to be a block, which collapses the two shapes
    // into one and erases the visual cue. Reject at
    // parse time so the user picks one form. Closures
    // (`fn(x) => { ... }`) are unaffected — their
    // grammar legitimately allows a block as the
    // expression body.
    if self.peek() == Some(Token::LBrace)
      && let Some(introducer) = self.introducer_stack.last()
      && matches!(introducer.token, Token::While | Token::For | Token::Loop)
    {
      self.error_at(ErrorKind::MixedLoopBodyForms, self.pos);
    }

    self.emit_node(Token::FatArrow);

    self.state = ParserState::Expression;
  }

  fn handle_comma(&mut self) {
    // Inside Fn(T1, T2) type annotation, buffer comma
    if self.type_paren_depth > 0 {
      self
        .expr_buffer
        .push((Token::Comma, self.current_span(), None));

      return;
    }

    // Match-arm template: `Kind::Title => <h1>…</h1>,`. The
    // root tag already closed; this comma is the arm boundary,
    // not fragment content — close the synthetic fragment so
    // the comma lands in the enclosing arm list.
    if let Some(top) = self.introducer_stack.last()
      && top.token == Token::TemplateFragmentStart
      && self.state == ParserState::TemplateMode
    {
      self.close_introducer();
    }

    // Comma separates parameters, array elements, or expressions
    self.flush_expr();
    self.close_inline_values();

    // Match-arm return: `0 => return 1,`. A `return` ends at
    // `;` everywhere else; here the comma is its boundary.
    self.close_return_at_boundary();

    self.emit_node(Token::Comma);

    // Stay in current list-like state
    if self.state == ParserState::TypeAnnotation
      && self
        .introducer_stack
        .last()
        .map(|i| i.token == Token::LParen)
        .unwrap_or(false)
    {
      // After type annotation in parameter list, back to parameter list
      self.state = ParserState::ParameterList;
    } else if let Some(introducer) = self.introducer_stack.last()
      && introducer.token == Token::LBracket
    {
      // In array literal, continue with next element
      self.state = ParserState::Expression;
    }
  }

  /// How many of the `when`s on top of the introducers to close
  /// so that the deepest one that parked something is closed.
  fn parked_whens_on_top(&self) -> usize {
    let whens = self
      .introducer_stack
      .iter()
      .rev()
      .take_while(|introducer| introducer.token == Token::When)
      .count();
    // One entry of each stack for each operand scope: a prefix
    // operator waiting for the `when`, `-when c ? 1 : 2`, counts
    // as the operators do.
    let mut parked = self
      .saved_op_stacks
      .iter()
      .rev()
      .zip(self.saved_unary_spans.iter().rev());
    let mut deepest = 0;

    for (position, scope) in
      self.operand_scopes.iter().rev().take(whens).enumerate()
    {
      if scope.is_operand
        && parked.next().is_some_and(|(operators, prefixes)| {
          !operators.is_empty() || !prefixes.is_empty()
        })
      {
        deepest = position + 1;
      }
    }

    deepest
  }

  /// Closes each `when` and each inline closure on top of the
  /// introducers. A `,`, a `)`, a `]` or a `}` that reaches one
  /// belongs to a list it is an item of, so it ends there:
  /// `f(when c ? a : b, x)`, `f(fn(x) => x + 1, n)`. Left open, it
  /// adopts the items after it.
  ///
  /// A synthetic template fragment is closed too when it sits
  /// right above a closure: it wraps that closure's body. One
  /// that wraps a top-level `imu view ::= <body>` stays until
  /// its `;`.
  fn close_inline_values(&mut self) {
    loop {
      let len = self.introducer_stack.len();
      let Some(top) = self.introducer_stack.last() else {
        break;
      };

      match top.token {
        Token::Fn | Token::When => self.close_introducer(),
        Token::TemplateFragmentStart
          if len >= 2 && self.introducer_stack[len - 2].token == Token::Fn =>
        {
          self.close_introducer();
        }
        _ => break,
      }
    }
  }

  /// Closes a `return` that a `,` or a `}` ends in place of a
  /// `;`, with the ternary or the expression closure that is its
  /// value: `0 => return when c ? a : b,`. Left open, the
  /// `return` adopts every later node, and each enclosing block
  /// then runs to the end of the file.
  ///
  /// A value that opened a `(`, `[` or `{` has that introducer
  /// on top, so a comma inside it closes nothing.
  fn close_return_at_boundary(&mut self) {
    let value_introducers = self
      .introducer_stack
      .iter()
      .rev()
      .take_while(|i| matches!(i.token, Token::When | Token::Fn))
      .count();
    let return_position = self
      .introducer_stack
      .len()
      .checked_sub(value_introducers + 1);

    if return_position
      .is_some_and(|at| self.introducer_stack[at].token == Token::Return)
    {
      for _ in 0..=value_introducers {
        self.close_introducer();
      }
    }
  }

  fn handle_ellipsis(&mut self) {
    // `...` is the repeat-array marker, valid only inside an
    // array literal (`[v...]` fills from `[N]T`; `[v...n]`
    // takes an explicit count). Flush the value that precedes
    // it so the postorder is `value, ellipsis, [count,] ]`.
    let in_array_literal = self
      .introducer_stack
      .last()
      .is_some_and(|i| i.token == Token::LBracket)
      && self.state == ParserState::Expression;

    if !in_array_literal {
      self.error(ErrorKind::UnexpectedToken);

      return;
    }

    self.flush_expr();
    self.emit_node(Token::Ellipsis);
  }

  fn handle_semicolon(&mut self) {
    self.flush_expr();

    // A `when` that interrupted a sum ends before the `;`: the
    // operators it parked come back first, so they stand after
    // the `when` and before the end of the statement. Every
    // `when` nested in its false arm ends with it. A `when`
    // that parked nothing keeps the `;` as its last child, the
    // shape it always had.
    for _ in 0..self.parked_whens_on_top() {
      self.close_introducer();
    }

    self.emit_node(Token::Semicolon);

    // Close introducers that terminate on semicolon.
    // Loop handles nested closures: fn(x) => fn(y) => x + y;
    // closes inner Fn, outer Fn, then the binding (Imu/Mut/Val).
    while let Some(introducer) = self.introducer_stack.last() {
      match introducer.token {
        // Auto-close synthetic template fragments at
        // semicolon (for named tags like <h1>...</h1>;).
        Token::TemplateFragmentStart => {
          self.close_introducer();
        }
        Token::Fn | Token::When => {
          self.close_introducer();
        }
        // Abstract method: `fun show(self) -> str;`
        // The Fun introducer closes on `;` when inside
        // an Abstract block (no body expected).
        Token::Fun
          if self
            .introducer_stack
            .iter()
            .any(|i| i.token == Token::Abstract) =>
        {
          self.close_introducer();
        }
        Token::Return
        | Token::Imu
        | Token::Mut
        | Token::Val
        | Token::Hash
        | Token::Load
        | Token::Pack
        | Token::Ffi
        | Token::Type
        | Token::Group
        | Token::Spawn => {
          self.close_introducer();
          break;
        }
        _ => break,
      }
    }
  }

  fn handle_assignment(&mut self) {
    // If we're in template mode, this is an attribute assignment
    if self.state == ParserState::TemplateMode {
      // Just emit the Eq token, stay in template mode
      self.emit_node(Token::Eq);
      // Stay in template mode to handle attribute value
      return;
    }

    // If we were in type annotation, complete it first
    if self.state == ParserState::TypeAnnotation {
      // We have buffered: [identifier, ...type tokens]
      // Emit as: identifier, type tokens, :
      // Take ownership to avoid borrow conflicts
      let mut buffer = std::mem::take(&mut self.expr_buffer);
      for (token, span, value) in buffer.drain(..) {
        self.emit_node_internal(token, span, value);
      }
      self.expr_buffer = buffer; // Put it back (now empty but with same capacity)
      // Emit the colon AFTER the type
      self.emit_node(Token::Colon);
    } else {
      // Normal assignment - flush left side
      self.flush_expr();
    }

    self.emit_node(Token::Eq);

    self.state = ParserState::Expression;
  }

  fn handle_compound_assignment(&mut self, kind: Token) {
    // Compound assignment operators: +=, -=, *=, etc.
    // Flush the left-hand side expression first
    self.flush_expr();
    self.emit_node(kind);

    // Next expect the right-hand side expression
    self.state = ParserState::Expression;
  }

  fn handle_unary_operator(&mut self, kind: Token) {
    // Unary prefix operators: !, -, *, & .
    // Stash them — they are emitted right after the next
    // operand in handle_operand (postfix order). This keeps
    // them completely out of the shunting-yard operator stack.
    let span = self.current_span();

    if self.state == ParserState::Expression || self.state == ParserState::Block
    {
      self.unary_spans.push((kind, span));
    } else {
      self.emit_node(kind);
    }

    if self.state != ParserState::Expression {
      self.state = ParserState::Expression;
    }
  }

  fn is_unary_context(&self) -> bool {
    // Check if we're in a context where an operator should be unary
    // Unary if:
    // 1. Expression buffer is empty (start of expression)
    // 2. Last token in buffer is an operator (e.g., "x + -y")
    // 3. Last token is an opening delimiter (e.g., "(-x)")
    // 4. Last token is a comma (e.g., "f(x, -y)")
    // 5. Last token is an assignment (e.g., "x = -y")

    // A call, an index or a parenthesized group that closed
    // since the last buffered token is an operand, though it
    // went to the tree and the buffer still ends on the
    // operator before it: `a + f(x) - n`.
    if self.last_was_value {
      return false;
    }

    if self.expr_buffer.is_empty() {
      return true;
    }

    if let Some((last_token, _, _)) = self.expr_buffer.last() {
      matches!(
        last_token,
        Token::Eq
          | Token::PlusEq
          | Token::MinusEq
          | Token::StarEq
          | Token::SlashEq
          | Token::PercentEq
          | Token::AmpEq
          | Token::PipeEq
          | Token::CaretEq
          | Token::LShiftEq
          | Token::RShiftEq
          | Token::Plus
          | Token::PlusPlus
          | Token::Minus
          | Token::Star
          | Token::Slash
          | Token::Slash2
          | Token::Percent
          | Token::Lt
          | Token::LtEq
          | Token::Gt
          | Token::GtEq
          | Token::EqEq
          | Token::BangEq
          | Token::AmpAmp
          | Token::PipePipe
          | Token::Amp
          | Token::Pipe
          | Token::Caret
          | Token::LShift
          | Token::RShift
          | Token::DotDot
          | Token::DotDotEq
          | Token::LParen
          | Token::LBracket
          | Token::Comma
          | Token::ColonEq
          | Token::Return
      )
    } else {
      false
    }
  }

  fn handle_at(&mut self) {
    // Modifier syntax: ident@ident (e.g., check@lt).
    // Buffer the @ in expr_buffer so it stays ordered
    // with the preceding identifier and following modifier.
    if self.state == ParserState::Expression || self.state == ParserState::Block
    {
      let span = self.current_span();

      self.expr_buffer.push((Token::At, span, None));
    } else {
      self.emit_node(Token::At);
    }
  }

  /// At a name position (declaration name, binding, param,
  /// field), report the right diagnostic for an invalid
  /// follower at token index `at`: a reserved keyword yields
  /// `ReservedKeyword`, anything else (or EOF) yields the
  /// generic `ExpectedIdentifier`.
  fn report_expected_name(&mut self, at: usize) {
    let kind = match self.tokens.kinds.get(at) {
      Some(tok) if tok.is_reserved_word() => ErrorKind::ReservedKeyword,
      _ => ErrorKind::ExpectedIdentifier,
    };

    self.error_at(kind, at);
  }

  fn handle_binding_keyword(&mut self, kind: Token) {
    // Variable declaration: imu/mut/val are introducers
    self.flush_expr();

    // imu/mut/val must be followed by an identifier,
    // `(` for tuple-destructuring (`imu (a, b) := …;`),
    // `{` for struct-destructuring
    // (`imu { x, y, z } := …;`), or `[` for array
    // destructuring (`imu [a, b, c] := …;`).
    match self.peek() {
      Some(Token::Ident | Token::LParen | Token::LBrace | Token::LBracket) => {}
      _ => self.report_expected_name(self.pos + 1),
    }

    // Emit the binding keyword as introducer
    let node_index = self.emit_node(kind);

    // Push as introducer - children will be: pattern, type (optional),
    // initializer
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: kind,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next expect identifier/pattern
    self.state = ParserState::Expression;
  }

  fn handle_if_keyword(&mut self) {
    // Flush any pending expression
    self.flush_expr();

    // `if` condition must not use parentheses.
    if self.peek() == Some(Token::LParen) {
      self.error_at(ErrorKind::ParenthesizedCondition, self.pos + 1);
    }

    // Emit 'if' as introducer
    let node_index = self.emit_node(Token::If);

    // Push as introducer - children will be: condition, then-block, else-block
    // (optional)
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::If,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next expect condition expression
    self.state = ParserState::Expression;
  }

  fn handle_enum_keyword(&mut self) {
    self.flush_expr();

    // `enum` must be followed by an identifier (name).
    if self.peek().is_some_and(|n| n != Token::Ident) {
      self.report_expected_name(self.pos + 1);
    }

    let node_index = self.emit_node(Token::Enum);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Enum,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_struct_keyword(&mut self) {
    self.flush_expr();

    // `struct` must be followed by an identifier (name).
    if self.peek().is_some_and(|n| n != Token::Ident) {
      self.report_expected_name(self.pos + 1);
    }

    let node_index = self.emit_node(Token::Struct);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Struct,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_abstract_keyword(&mut self) {
    self.flush_expr();

    let node_index = self.emit_node(Token::Abstract);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Abstract,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_apply_keyword(&mut self) {
    self.flush_expr();

    // `apply` must be followed by an identifier (user type)
    // OR a primitive-type keyword (`apply char { ... }`)
    // OR `[` starting an array-type target (`apply []int
    // { ... }` — inherent methods on `[]int` etc.). The
    // executor widens its own scan symmetrically.
    if self.peek().is_some_and(|n| {
      n != Token::Ident && n != Token::LBracket && n.ty_keyword_str().is_none()
    }) {
      self.report_expected_name(self.pos + 1);
    }

    let node_index = self.emit_node(Token::Apply);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Apply,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_type_alias_keyword(&mut self) {
    self.flush_expr();

    // `type` must be followed by an identifier (alias name).
    if self.peek().is_some_and(|n| n != Token::Ident) {
      self.report_expected_name(self.pos + 1);
    }

    let node_index = self.emit_node(Token::Type);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Type,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_group_keyword(&mut self) {
    self.flush_expr();

    let node_index = self.emit_node(Token::Group);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Group,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_and_keyword(&mut self) {
    self.flush_expr();

    // Close the current Type introducer inside a Group.
    if self
      .introducer_stack
      .last()
      .is_some_and(|i| i.token == Token::Type)
    {
      self.close_introducer();
    }

    self.emit_node(Token::And);

    self.state = ParserState::Expression;
  }

  fn handle_when_keyword(&mut self) {
    self.open_operand_scope();

    let node_index = self.emit_node(Token::When);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::When,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  /// `match expr { pat => body, pat => body, ... }`. Mirrors
  /// the `if` / `while` / `when` shape: emit `Token::Match`
  /// as an introducer, parse the scrutinee expression next,
  /// then let `handle_lbrace_introducer` create the block for
  /// the arm list. Arms are flat children inside the LBrace
  /// separated by `FatArrow` + `Comma` markers — the executor
  /// groups them at lowering time.
  fn handle_match_keyword(&mut self) {
    self.open_operand_scope();

    let node_index = self.emit_node(Token::Match);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Match,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::Expression;
  }

  fn handle_else_keyword(&mut self) {
    self.flush_expr();
    self.emit_node(Token::Else);

    // Next could be another if or a block
    self.state = ParserState::Expression;
  }

  fn handle_while_keyword(&mut self) {
    // Flush any pending expression
    self.flush_expr();

    // `while` condition must not use parentheses.
    if self.peek() == Some(Token::LParen) {
      self.error_at(ErrorKind::ParenthesizedCondition, self.pos + 1);
    }

    // Emit 'while' as introducer
    let node_index = self.emit_node(Token::While);

    // Push as introducer - children will be: condition, body-block
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::While,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next expect condition expression
    self.state = ParserState::Expression;
  }

  fn handle_for_keyword(&mut self) {
    // Flush any pending expression
    self.flush_expr();

    // Emit 'for' as introducer
    let node_index = self.emit_node(Token::For);

    // Push as introducer - children will be: iterator variable, range,
    // body-block
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::For,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next expect iterator variable
    self.state = ParserState::Expression;
  }

  fn handle_return_keyword(&mut self) {
    // Flush any pending expression
    self.flush_expr();

    // Emit 'return' as introducer (might have expression child)
    let node_index = self.emit_node(Token::Return);

    // Push as introducer for optional return value
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Return,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next might be expression or semicolon
    self.state = ParserState::Expression;
  }

  /// `nursery { body }` — structured-concurrency scope.
  /// No condition, no header — the following `{` opens the
  /// body block via the normal LBrace introducer; the
  /// cascade in `handle_rbrace_closer` auto-closes Nursery
  /// once its block finishes.
  fn handle_nursery_keyword(&mut self) {
    self.flush_expr();

    // `nursery` must be followed by `{`. Any other token
    // is a hard error — we don't want `nursery expr;` to
    // silently parse as something else.
    if self.peek().is_some_and(|n| n != Token::LBrace) {
      self.error_at(ErrorKind::ExpectedLBrace, self.pos + 1);
    }

    let node_index = self.emit_node(Token::Nursery);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Nursery,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // The LBrace is handled by its own introducer; stay in
    // the current state so the block parses as normal.
  }

  /// `supervise { spawn ...; spawn ...; }` — opt-in
  /// supervisor cascade. Mirrors `nursery` in shape;
  /// the semantic difference — panic propagation
  /// through the enclosing task's cascade chain — is
  /// handled at the runtime.
  fn handle_supervise_keyword(&mut self) {
    self.flush_expr();

    if self.peek().is_some_and(|n| n != Token::LBrace) {
      self.error_at(ErrorKind::ExpectedLBrace, self.pos + 1);
    }

    let node_index = self.emit_node(Token::Supervise);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Supervise,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });
  }

  /// `select { rx_expr => closure, rx_expr2 => closure2 }`
  /// — selective receive. Introducer opens the scope;
  /// the following `{` starts the arm list. Arms are
  /// `expr => closure` (closure in any form —
  /// `fn(v) => expr` or `fn(v) { ... }`) separated by
  /// commas. The `handle_rbrace_closer` cascade
  /// auto-closes Select
  /// once its body block finishes.
  fn handle_select_keyword(&mut self) {
    self.flush_expr();

    if self.peek().is_some_and(|n| n != Token::LBrace) {
      self.error_at(ErrorKind::ExpectedLBrace, self.pos + 1);
    }

    let node_index = self.emit_node(Token::Select);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Select,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });
  }

  /// `spawn callee(args)` — fire-and-forget task spawn.
  /// Body is a single call expression; Spawn is closed on
  /// `;` by the cascade in `handle_semicolon`, matching
  /// `Return`'s lifetime semantics.
  fn handle_spawn_keyword(&mut self) {
    self.flush_expr();

    let node_index = self.emit_node(Token::Spawn);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Spawn,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Contextual `thread` modifier — `spawn thread
    // worker()`. The tokenizer treats "thread" as a
    // plain `Ident`, so it stays a valid identifier in
    // user code; the parser collapses the pattern
    // `Spawn Ident("thread") Ident(callee)` by
    // consuming the marker and emitting a synthetic
    // `Token::Thread` node. Mirrors the `As` handler's
    // pos-advance-and-emit precedent.
    if self.peek_is_contextual_thread() {
      self.pos += 1;

      self.emit_node(Token::Thread);
    }

    // Body expression (the call) follows.
    self.state = ParserState::Expression;
  }

  /// True when the upcoming tokens shape `spawn thread
  /// <callee>` — i.e. the next token is an `Ident`
  /// whose source text is exactly `"thread"` AND the
  /// token after it is ALSO an `Ident` (the callee
  /// name). The double-ident guard avoids a false
  /// positive on `spawn thread()` (spawning a user
  /// function named `thread`).
  fn peek_is_contextual_thread(&self) -> bool {
    if self.pos + 2 >= self.tokens.kinds.len() {
      return false;
    }

    if self.tokens.kinds[self.pos + 1] != Token::Ident {
      return false;
    }

    if self.tokens.kinds[self.pos + 2] != Token::Ident {
      return false;
    }

    let start = self.tokens.starts[self.pos + 1] as usize;
    let len = self.tokens.lengths[self.pos + 1] as usize;

    &self.source[start..start + len] == "thread"
  }

  /// Parse a `%%` attribute inline. Recognized shapes
  /// (period-terminated; multiple fields comma-separated,
  /// optional trailing comma):
  ///
  /// - `%% name.`              — single tag.
  /// - `%% name(arg).`         — call-style.
  /// - `%% name = literal.`    — key/value
  ///   (mirrors Rust's `#[link_name = "X"]`).
  /// - `%% n1 = v1, n2, n3(a), .` — multiple fields per
  ///   block.
  ///
  /// Emits one `Token::Attribute` node with each field's
  /// tokens as children: per field
  /// `Ident [+ Eq, literal | LParen, value, RParen]`,
  /// `Comma` separators between fields, terminating
  /// `Dot`. The executor walks children to extract every
  /// `(name, value)` pair into `pending_attributes`.
  fn handle_attribute(&mut self) {
    self.flush_expr();

    let attr_node = self.emit_node(Token::Attribute);
    let children_start = self.tree.nodes.len() as u32;

    // Loop comma-separated fields. Bail on the first
    // shape mismatch — partial attributes don't emit.
    loop {
      if !self.parse_attribute_field() {
        return;
      }

      match self.peek() {
        Some(Token::Comma) => {
          self.pos += 1;
          self.emit_node(Token::Comma);

          // Trailing comma before `.` is fine — break so
          // the Dot check below succeeds.
          if self.peek() == Some(Token::Dot) {
            break;
          }
        }
        Some(Token::Dot) => break,
        _ => {
          self.error_at(ErrorKind::ExpectedAttributeValue, self.pos + 1);
          return;
        }
      }
    }

    if self.peek() != Some(Token::Dot) {
      self.error_at(ErrorKind::ExpectedAttributeValue, self.pos + 1);
      return;
    }

    self.pos += 1;
    self.emit_node(Token::Dot);

    let children_end = self.tree.nodes.len() as u32;
    let count = children_end - children_start;

    if count > 0 {
      self.tree.set_children(attr_node, children_start, count);
    }
  }

  /// Parse one `name [= literal | (arg)]` field. Caller
  /// drives the comma/dot loop. Returns `false` on any
  /// shape mismatch (caller bails the whole attribute).
  fn parse_attribute_field(&mut self) -> bool {
    if self.peek() != Some(Token::Ident) {
      self.error_at(ErrorKind::ExpectedIdentifier, self.pos + 1);
      return false;
    }
    self.pos += 1;
    self.emit_node(Token::Ident);

    match self.peek() {
      Some(Token::Eq) => {
        self.pos += 1;
        self.emit_node(Token::Eq);

        let val_idx = self.pos + 1;

        if val_idx >= self.tokens.kinds.len() {
          self.error_at(ErrorKind::ExpectedAttributeValue, val_idx);
          return false;
        }

        let val_kind = self.tokens.kinds[val_idx];

        if !matches!(
          val_kind,
          Token::String | Token::RawString | Token::Ident | Token::Int
        ) {
          self.error_at(ErrorKind::ExpectedAttributeValue, val_idx);
          return false;
        }

        self.pos += 1;
        self.emit_node(val_kind);
      }
      Some(Token::LParen) => {
        self.pos += 1;
        self.emit_node(Token::LParen);

        let val_idx = self.pos + 1;

        if val_idx >= self.tokens.kinds.len() {
          self.error_at(ErrorKind::ExpectedAttributeValue, val_idx);
          return false;
        }

        let val_kind = self.tokens.kinds[val_idx];

        if !matches!(val_kind, Token::Ident | Token::String | Token::RawString)
        {
          self.error_at(ErrorKind::ExpectedAttributeValue, val_idx);
          return false;
        }

        self.pos += 1;
        self.emit_node(val_kind);

        if self.peek() != Some(Token::RParen) {
          self.error_at(ErrorKind::ExpectedRParen, self.pos + 1);
          return false;
        }

        self.pos += 1;
        self.emit_node(Token::RParen);
      }
      _ => {} // parameterless field
    }

    true
  }

  fn handle_directive(&mut self) {
    // Directives follow pattern: #identifier expression
    // Examples: #run foobar(), #render <>, #inline

    // Flush any pending expression
    self.flush_expr();

    // Emit the Hash token as introducer
    let node_index = self.emit_node(Token::Hash);

    // Push as introducer - the identifier and expression will be children
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Hash,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    // Next token should be the directive identifier (run, dom, inline, etc.)
    // Then optionally an expression
    self.state = ParserState::Expression;
  }

  fn handle_type(&mut self, kind: Token) {
    if self.state == ParserState::TypeAnnotation {
      // Collect type for reordering with ':'
      // Don't emit yet - we might have array types like []int
      self.expr_buffer.push((kind, self.current_span(), None));
      // Stay in TypeAnnotation state
    } else {
      // Regular type in expression
      self.handle_operand(kind);
    }
  }

  fn handle_template_assign(&mut self) {
    // ::= operator for template literal assignment
    self.flush_expr();
    self.emit_node(Token::TemplateAssign);

    self.state = ParserState::TemplateMode;

    // If the next token is a named tag (LAngle, not
    // TemplateFragmentStart), auto-wrap in a synthetic
    // fragment so execute_template_fragment handles all
    // template content uniformly.
    if self.peek() == Some(Token::LAngle) {
      let node_index = self.emit_node(Token::TemplateFragmentStart);

      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::TemplateFragmentStart,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });
    }
  }

  fn handle_template_fragment_start(&mut self) {
    // <> starts a template fragment
    let node_index = self.emit_node(Token::TemplateFragmentStart);

    // Push as introducer for fragment content
    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::TemplateFragmentStart,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::TemplateMode;
  }

  fn handle_template_fragment_end(&mut self) {
    // </> ends a template fragment (only appears in template mode)
    // In code mode, </> is tokenized as TemplateType instead

    self.flush_expr();
    self.emit_node(Token::TemplateFragmentEnd);

    // Close the fragment introducer
    if let Some(introducer) = self.introducer_stack.last()
      && introducer.token == Token::TemplateFragmentStart
    {
      self.close_introducer();
    }
  }

  fn handle_langle(&mut self) {
    if self.state == ParserState::TemplateMode {
      // In template mode, < starts a tag
      self.flush_expr();
      self.emit_node(Token::LAngle);
      // Next token should be tag name
    } else {
      // A value-position template root. The tokenizer emits
      // `LAngle` only from template mode (a comparison is `Lt`;
      // generics are re-labeled by `parse_type_params`), so an
      // `LAngle` reaching a code state is the named-tag root the
      // tokenizer switched on (`return <h1>…`, a block tail, a
      // match arm). Mirror `::=`: wrap in a synthetic
      // fragment so `execute_template_fragment` handles all
      // template content uniformly, and enter TemplateMode.
      self.flush_expr();

      let node_index = self.emit_node(Token::TemplateFragmentStart);

      self.introducer_stack.push(Introducer {
        state: self.state,
        token: Token::TemplateFragmentStart,
        node_index,
        children_start: self.tree.nodes.len() as u32,
      });

      self.state = ParserState::TemplateMode;
      self.emit_node(Token::LAngle);
    }
  }

  fn handle_rangle(&mut self) {
    if self.state == ParserState::TemplateMode {
      // In template mode, > ends tag opening
      self.flush_expr();
      self.emit_node(Token::RAngle);
    } else {
      // In normal code, > is greater-than operator
      self.handle_operator(Token::Gt);
    }
  }

  fn handle_slash(&mut self) {
    if self.state == ParserState::TemplateMode {
      // In template mode, emit whatever slash token we received
      let kind = self.tokens.kinds[self.pos];

      self.emit_node(kind);
    } else {
      // In normal code, / is division operator
      let kind = self.tokens.kinds[self.pos];

      self.handle_operator(kind);
    }
  }

  /// must handle emit_node instead.
  fn handle_template_text(&mut self) {
    // Raw text content in templates
    let span = self.current_span();
    let value = self.extract_value(Token::TemplateText);
    self.emit_node_internal(Token::TemplateText, span, value);
  }

  /// Handles `$: { ... }` style blocks.
  ///
  /// Checks if the previous node was `Pub` to determine global
  /// scope. Emits Dollar as an introducer whose children are
  /// the style rule tokens (selectors, properties, values).
  /// Handles `$: { ... }` style blocks.
  ///
  /// Checks if the previous node was `Pub` to determine global
  /// scope. Emits Dollar as an introducer whose children are
  /// the style rule tokens (selectors, properties, values).
  fn handle_style_block(&mut self) {
    self.flush_expr();

    // Emit Dollar as the style block introducer.
    let node_index = self.emit_node(Token::Dollar);

    self.introducer_stack.push(Introducer {
      state: self.state,
      token: Token::Dollar,
      node_index,
      children_start: self.tree.nodes.len() as u32,
    });

    self.state = ParserState::StyleBlock;

    // Skip the Colon (already peeked).
    self.pos += 1;
    self.emit_node(Token::Colon);
  }

  fn handle_operator(&mut self, kind: Token) {
    // Add to operator stack for Shunting Yard
    if let Some((precedence, assoc)) = self.op_precedence(kind) {
      // Pop higher precedence operators
      while let Some(&(op_token, op_prec, _op_assoc)) =
        self.operator_stack.last()
      {
        let should_pop = if assoc == 0 {
          // Left-associative: pop if stack has higher OR equal precedence
          op_prec >= precedence
        } else {
          // Right-associative: pop only if stack has strictly higher precedence
          op_prec > precedence
        };

        if should_pop {
          self.operator_stack.pop();
          // Find the operator and move it to the end of buffer.
          if let Some(pos) = self
            .expr_buffer
            .iter()
            .rposition(|(t, _, _)| *t == op_token)
          {
            let op = self.expr_buffer.remove(pos);
            self.expr_buffer.push(op);
          }
        } else {
          break;
        }
      }

      // Push current operator
      self.operator_stack.push((kind, precedence, assoc));
      // Buffer the operator (will be reordered later)
      self.expr_buffer.push((kind, self.current_span(), None));
      // The operator consumed the operand before it: a `-` that
      // follows is a negation, `f(x) + -n`.
      self.last_was_value = false;
    } else {
      // Not an operator we recognize
      self.handle_operand(kind);
    }
  }

  fn handle_operand(&mut self, kind: Token) {
    let span = self.current_span();
    let value = self.extract_value(kind);

    // In template mode, emit directly (for attribute values, etc.)
    if self.state == ParserState::TemplateMode {
      self.emit_node_internal(kind, span, value);
      return;
    }

    // In expression context, buffer for potential reordering
    if self.state == ParserState::Expression
      || self.state == ParserState::TypeAnnotation
      || (self.state == ParserState::Block && !kind.is_keyword())
    {
      self.last_was_value = false;
      self.expr_buffer.push((kind, span, value));

      // Emit pending unary operators right after the operand
      // (postfix order). But NOT if the next token starts a
      // call `(`, index `[`, or dot-access `.` — the unary
      // applies to the COMPLETE result of the chain, not the
      // bare operand (e.g. `!x.foo()` → `!(x.foo())`, not
      // `(!x).foo()`).
      //
      // Same logic for the *previous* operator: `!f.on`
      // tokenizes as `!`, `f`, `.`, `on`, so by the time we
      // see `on` the `Dot` has already been pushed onto
      // the operator stack. Draining the unary here would
      // emit `f on Bang Dot` and the executor's
      // `is_dot_member` check (which looks for `Dot`
      // immediately after the field ident) would fail —
      // reporting `on` as an undefined variable. Hold the
      // unary back so `flush_expr` emits it after the
      // pending high-precedence operator commits.
      let next = self.peek();

      let pending_member_op = self
        .operator_stack
        .last()
        .is_some_and(|(t, _, _)| *t == Token::Dot);

      if next != Some(Token::LParen)
        && next != Some(Token::LBracket)
        && next != Some(Token::Dot)
        && !pending_member_op
      {
        while let Some((tok, sp)) = self.unary_spans.pop() {
          self.expr_buffer.push((tok, sp, None));
        }
      }
    } else {
      // Direct emission
      self.emit_node_internal(kind, span, value);
    }
  }

  fn flush_expr(&mut self) {
    // Always reset `last_was_value` on flush — it marks
    // whether the next `+`/`-`/`*` should parse as
    // binary (true) or unary (false). An empty-buffer
    // flush happens between statements (e.g. the `;`
    // after `return (1);` flushes nothing because the
    // `)` already flushed the expression), but the
    // statement boundary still ends the "value" context
    // — otherwise the next statement's `-1` would see
    // `last_was_value: true` from the previous `)` and
    // parse `-` as the BINARY operator.
    self.last_was_value = false;

    if self.expr_buffer.is_empty() {
      return;
    }

    // Pop remaining binary operators from stack.
    while let Some((op_token, _, _)) = self.operator_stack.pop() {
      if let Some(pos) = self
        .expr_buffer
        .iter()
        .rposition(|(t, _, _)| *t == op_token)
      {
        let op = self.expr_buffer.remove(pos);
        self.expr_buffer.push(op);
      }
    }

    // Drain any unary prefixes that were held back because a
    // higher-precedence operator (e.g. `Dot` in `!f.on`) was
    // pending. They land at the very end of the buffer so they
    // fire after the binary op commits — postorder
    // `f on Dot Bang`, the shape the executor expects.
    while let Some((tok, sp)) = self.unary_spans.pop() {
      self.expr_buffer.push((tok, sp, None));
    }

    // Emit all buffered nodes
    // Take ownership to avoid borrow conflicts
    let mut buffer = std::mem::take(&mut self.expr_buffer);
    for (token, span, value) in buffer.drain(..) {
      self.emit_node_internal(token, span, value);
    }
    self.expr_buffer = buffer; // Put it back (now empty but with same capacity)

    self.operator_stack.clear();
  }

  fn close_introducer(&mut self) {
    if let Some(introducer) = self.introducer_stack.pop() {
      // Set children range for the introducer node
      let children_end = self.tree.nodes.len() as u32;
      let children_count = children_end - introducer.children_start;

      if children_count > 0 {
        self.tree.set_children(
          introducer.node_index,
          introducer.children_start,
          children_count,
        );
      }

      self.state = introducer.state;

      // After the children are counted: what comes back here
      // belongs to the expression around the operand.
      if matches!(introducer.token, Token::Match | Token::When) {
        self.close_operand_scope(introducer.token);
      }
    }
  }

  fn emit_node(&mut self, kind: Token) -> u32 {
    let span = self.current_span();
    let value = self.extract_value(kind);

    self.emit_node_internal(kind, span, value)
  }

  fn emit_node_internal(
    &mut self,
    kind: Token,
    span: Span,
    value: Option<NodeValue>,
  ) -> u32 {
    match value {
      Some(v) => self.tree.push_node_with_value(kind, span, v),
      None => self.tree.push_node(kind, span),
    }
  }

  fn extract_value(&mut self, kind: Token) -> Option<NodeValue> {
    match kind {
      Token::Ident => {
        let lit_index = self.tokens.literal_indices[self.pos];
        let symbol = self.literals.identifiers[lit_index as usize];

        Some(NodeValue::Symbol(symbol))
      }
      Token::TemplateText => {
        // Template text is now interned like identifiers
        let lit_index = self.tokens.literal_indices[self.pos];
        let symbol = self.literals.identifiers[lit_index as usize];

        Some(NodeValue::Symbol(symbol))
      }
      Token::InterpString => {
        // The index of the string's segment list.
        Some(NodeValue::Literal(self.tokens.literal_indices[self.pos]))
      }
      Token::String | Token::RawString | Token::StyleValue => {
        let lit_index = self.tokens.literal_indices[self.pos];
        let symbol = self.literals.string_literals[lit_index as usize];

        Some(NodeValue::Symbol(symbol))
      }
      Token::Int
      | Token::Float
      | Token::Char
      | Token::Bytes
      | Token::RegexLit => {
        Some(NodeValue::Literal(self.tokens.literal_indices[self.pos]))
      }
      _ => None,
    }
  }

  #[inline(always)]
  fn is_operator(&self, kind: Token) -> bool {
    self.op_precedence(kind).is_some()
  }

  #[inline(always)]
  const fn op_precedence(&self, token: Token) -> Option<(u8, u8)> {
    // Precedence table: (precedence, associativity)
    // Higher precedence = tighter binding
    // associativity: 0 = left-to-right, 1 = right-to-left
    const PREC_TABLE: [(u8, u8); 256] = {
      let mut table = [(0, 0); 256];
      table[Token::PipePipe as usize] = (1, 0);
      table[Token::AmpAmp as usize] = (2, 0);
      table[Token::EqEq as usize] = (3, 0);
      table[Token::BangEq as usize] = (3, 0);
      table[Token::Lt as usize] = (4, 0);
      table[Token::LtEq as usize] = (4, 0);
      table[Token::Gt as usize] = (4, 0);
      table[Token::GtEq as usize] = (4, 0);
      table[Token::Pipe as usize] = (5, 0);
      table[Token::Caret as usize] = (6, 0);
      table[Token::Amp as usize] = (7, 0);
      table[Token::LShift as usize] = (8, 0);
      table[Token::RShift as usize] = (8, 0);
      table[Token::DotDot as usize] = (2, 0); // Range has low precedence
      table[Token::DotDotEq as usize] = (2, 0); // so a+b..c+d works correctly
      table[Token::Plus as usize] = (9, 0);
      table[Token::PlusPlus as usize] = (9, 0);
      table[Token::Minus as usize] = (9, 0);
      table[Token::Star as usize] = (10, 0);
      table[Token::Slash as usize] = (10, 0);
      table[Token::Percent as usize] = (10, 0);
      table[Token::Dot as usize] = (12, 0); // Member access has highest precedence
      table
    };

    let (precedence, assoc) = PREC_TABLE[token as usize];

    if precedence > 0 {
      Some((precedence, assoc))
    } else {
      None
    }
  }

  pub fn debug_print_tree(&self) {
    println!("\n——— Parse Tree (State Machine with Introducers) ———");

    for (i, node) in self.tree.nodes.iter().enumerate() {
      let token = format!("{:?}", node.token);

      let value = match self.tree.value(i as u32) {
        None => "".into(),
        Some(NodeValue::Symbol(symbol)) => format!(" [symbol:{symbol}]"),
        Some(NodeValue::Literal(index)) => format!(" [lit:{index}]"),
        Some(NodeValue::TextRange(start, len)) => {
          let text =
            &self.source[start as usize..(start + len as u32) as usize];

          format!(" [text:'{text}']")
        }
      };

      let children = if node.child_count() > 0 {
        format!(
          " (children: {}..{})",
          node.child_start,
          node.child_start + node.child_count()
        )
      } else {
        "".into()
      };

      println!("{i:3}: {token:<20}{value}{children}");
    }
  }
}
