use crate::aggregator::ErrorAggregator;
use crate::collector::Detail;

use zo_error::{Error, ErrorKind, Severity};
use zo_span::Span;

use ariadne::{Color, Fmt, Label, Report, ReportKind, Source};

use std::borrow::Cow;
use std::io;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Green (256-color palette) for a secondary span — the
/// value a mismatch conflicts with. Contrasts the red primary
/// so the two conflicting values stay visually distinct.
const SECONDARY_COLOR: Color = Color::Fixed(155);

/// The SGR reset sequence yansi (via ariadne) emits to close
/// a colored run. Used to locate ariadne's `Note:` / `Help:`
/// colons — which always follow a reset — for the bullet
/// rewrite.
const ANSI_RESET: &str = "\u{1b}[0m";

/// Configuration for error rendering.
#[derive(Debug, Clone)]
pub struct RenderConfig {
  /// Maximum number of errors to display per phase.
  pub max_errors_per_phase: usize,
  /// Whether to use colored output.
  pub use_colors: bool,
  /// Whether to show error codes.
  pub show_codes: bool,
  /// Whether to show help messages.
  pub show_help: bool,
}

impl Default for RenderConfig {
  fn default() -> Self {
    Self {
      max_errors_per_phase: 10,
      use_colors: true,
      show_codes: true,
      show_help: true,
    }
  }
}

/// Renders errors using ariadne for beautiful output.
pub struct ErrorRenderer {
  config: RenderConfig,
}

impl ErrorRenderer {
  /// Creates a new error renderer with default config.
  pub fn new() -> Self {
    Self {
      config: RenderConfig::default(),
    }
  }

  /// Creates a new error renderer with custom config.
  pub const fn with_config(config: RenderConfig) -> Self {
    Self { config }
  }

  /// Renders all errors from the aggregator to stderr.
  ///
  /// Each error's `file_id()` indexes into `files` to
  /// select the source text and filename. Errors with no
  /// file_id (or an out-of-range id) fall back to index 0
  /// (the entry file).
  pub fn render(
    &self,
    aggregator: &ErrorAggregator,
    files: &[(PathBuf, String)],
  ) -> io::Result<()> {
    for phase_errors in aggregator.errors() {
      let errors_to_show = phase_errors
        .errors
        .iter()
        .take(self.config.max_errors_per_phase);

      for error in errors_to_show {
        let (source, filename) = file_for_error(error, files);

        let span = error.span();

        if span.start as usize >= source.len() {
          continue;
        }

        self.render_error(
          error,
          source,
          &filename,
          aggregator.detail_for(error),
        )?;
      }

      if phase_errors.errors.len() > self.config.max_errors_per_phase {
        eprintln!(
          "... and {} more {} errors not shown",
          phase_errors.errors.len() - self.config.max_errors_per_phase,
          phase_errors.phase.name()
        );
      }
    }

    Ok(())
  }

  /// Renders an error.
  fn render_error(
    &self,
    error: &Error,
    source: &str,
    filename: &str,
    detail: Option<&Detail>,
  ) -> io::Result<()> {
    let span = error.span();
    let kind = error.kind();
    let range = span_to_range(span, source);

    // Severity drives the kind word and its color: red
    // `Error` for hard errors, yellow `Warning` for soft
    // diagnostics, blue `Note` for compiler-decision
    // rationale. The headline message and the primary caret
    // share the color so the claim and its pointer read as
    // one unit.
    let (kind_word, primary_color) = match error.severity() {
      Severity::Error => ("Error", Color::Red),
      Severity::Warning => ("Warning", Color::Yellow),
      Severity::Note => ("Note", Color::Blue),
    };

    let mut report = Report::build(
      ReportKind::Custom(kind_word, primary_color),
      (filename, range.clone()),
    );

    // Add error code if configured. Code derived from
    // `zo-error`'s frozen `id_registry` — phase-position
    // independent, stable across `ErrorKind` reorderings.
    if self.config.show_codes {
      report = report.with_code(format!("E{:04}", kind.code()));
    }

    // Headline message in the primary color.
    report = report.with_message(error_message(kind).fg(primary_color));

    // Primary label — the offending value. Caret AND message
    // share the primary color (ariadne paints the caret;
    // `.fg` paints the message to match). The detail names the
    // value's type when present; otherwise fall back to the
    // per-kind label.
    let label_msg =
      detail.and_then(Detail::primary_label).unwrap_or_else(|| {
        if kind == ErrorKind::TypeMismatch {
          "incompatible type here".to_owned()
        } else {
          error_label(kind).to_owned()
        }
      });
    report = report.with_label(
      Label::new((filename, range.clone()))
        .with_message(label_msg.fg(primary_color))
        .with_color(primary_color),
    );

    // Secondary label — the value the primary conflicts with.
    // Fixed green to contrast the red primary; message colored
    // to match its own caret, naming the type when known.
    if let Some(secondary) = error.secondary_span() {
      let sec_range = span_to_range(secondary, source);

      let sec_msg = detail
        .and_then(Detail::secondary_label)
        .unwrap_or_else(|| secondary_label(kind).to_owned());

      report = report.with_label(
        Label::new((filename, sec_range))
          .with_message(sec_msg.fg(SECONDARY_COLOR))
          .with_color(SECONDARY_COLOR),
      );
    }

    // Add help. The detail carries its own resolution (a typo's
    // closest match, a signature reminder, …) when present;
    // otherwise fall back to the per-kind prose.
    if self.config.show_help {
      let help = detail
        .and_then(Detail::help)
        .or_else(|| error_help(kind).map(str::to_owned));

      if let Some(help) = help {
        // The help is the resolution, not the claim — leave the
        // prose uncolored so it doesn't wear the error's red.
        report = report.with_help(help);
      }
    }

    // Notes use the static per-kind text — except where the
    // detail's own labels already explain the mismatch (an
    // argument mismatch, a missing return, a discarded value).
    if !detail.is_some_and(Detail::suppresses_note)
      && let Some(note) = error_note(kind)
    {
      report = report.with_note(note);
    }

    // Finish the report.
    let report = report.finish();

    // ariadne hardcodes `:` after the kind, the `Note` label,
    // and the `Help` label. Render to a buffer and swap those
    // colons for ` • ` so the whole diagnostic reads
    // `Kind • …`, `Note • …`, `Help • …`.
    //
    // Two distinct rewrites because ariadne colors them
    // differently:
    //  - Header: the colon is *inside* the colored kind chunk
    //    (`…Error:` then reset), so match `{kind_word}:`. It's
    //    the first line, so the first match is the header.
    //  - Note / Help: the colon is *outside* the colored label
    //    (`Note` then reset then `: `), so the colon always
    //    follows a reset. Source colons sit inside their own
    //    color span, so `<reset>: ` is unique to these labels.
    let mut buf = Vec::new();

    // The snippet is the program's own bytes. A hostile source can
    // carry escape sequences that move the cursor, rewrite earlier
    // output or set the clipboard, so none reach the terminal.
    let shown_source = neutralize_control_chars(source);

    report.write((filename, Source::from(shown_source.as_ref())), &mut buf)?;

    let rendered = String::from_utf8_lossy(&buf)
      .replacen(&format!("{kind_word}:"), &format!("{kind_word} •"), 1)
      .replace(&format!("{ANSI_RESET}: "), &format!("{ANSI_RESET} • "));

    // ariadne always colors; `ReportKind::Custom` even bypasses its
    // own `Config::color` filter. So when color is disabled we render
    // colored (the bullet rewrite above keys off the reset sequences),
    // then drop every escape — one suppression point covers the whole
    // diagnostic.
    let rendered = if self.config.use_colors {
      rendered
    } else {
      strip_ansi(&rendered)
    };

    io::stderr().write_all(rendered.as_bytes())?;

    Ok(())
  }
}

/// Converts a byte-offset Span to a char-offset range
/// for ariadne. Multi-byte characters (like `—`) shift
/// byte positions relative to char positions.
///
/// Upstream spans occasionally land inside a multi-byte
/// char (e.g. a `len` that was measured in code points
/// instead of UTF-8 bytes). Slicing `source[..N]` at such
/// a position would panic — so we count by walking
/// `char_indices`, which tolerates any byte offset and
/// clamps to the next char boundary.
fn span_to_range(span: Span, source: &str) -> Range<usize> {
  let byte_start = (span.start as usize).min(source.len());
  let byte_end = ((span.start + span.len as u32) as usize).min(source.len());
  let start = char_offset_for_byte(source, byte_start);
  let end = char_offset_for_byte(source, byte_end).max(start);

  start..end
}

/// Returns the count of complete chars that end at or
/// before `byte_pos`. Partial chars (byte_pos strictly
/// inside a multi-byte sequence) don't count — matches the
/// intuition "how many chars did we step through to get
/// here" without panicking on non-boundary offsets.
///
/// Matches `source[..byte_pos].chars().count()` for
/// byte positions that ARE valid char boundaries, but
/// tolerates positions that aren't.
fn char_offset_for_byte(source: &str, byte_pos: usize) -> usize {
  let mut n = 0usize;

  for (i, ch) in source.char_indices() {
    if i + ch.len_utf8() > byte_pos {
      break;
    }

    n += 1;
  }

  n
}

/// Returns the main error message for a given error kind.
/// Shared between the human renderer and `render_json` so
/// the JSON `message` field and the human Error line stay
/// in lockstep — single source of truth per variant.
pub(crate) fn error_message(kind: ErrorKind) -> &'static str {
  match kind {
    // Tokenizer errors
    ErrorKind::UnexpectedCharacter => "Unexpected character",
    ErrorKind::UnterminatedString => "Unterminated string literal",
    ErrorKind::UnterminatedBlockComment => "Unterminated block comment",
    ErrorKind::InvalidNumericLiteral => "Invalid numeric literal",
    ErrorKind::InvalidEscapeSequence => "Invalid escape sequence",
    ErrorKind::UnterminatedChar => "Unterminated character literal",
    ErrorKind::UnterminatedBytes => "Unterminated bytes literal",
    ErrorKind::EmptyCharLiteral => "Empty character literal",
    ErrorKind::EmptyCharLit => "Empty character literal",
    ErrorKind::EmptyBytesLit => "Empty bytes literal",
    ErrorKind::InvalidCharLiteral => "Invalid character literal",
    ErrorKind::InvalidBinaryLiteral => "Invalid binary literal",
    ErrorKind::InvalidOctalLiteral => "Invalid octal literal",
    ErrorKind::InvalidHexLiteral => "Invalid hexadecimal literal",
    ErrorKind::NumberTooLarge => "Number literal too large",
    ErrorKind::InvalidByteSequence => "Invalid byte sequence",
    ErrorKind::UnterminatedRawString => "Unterminated raw string literal",
    ErrorKind::InvalidTemplateToken => "Invalid template token",
    ErrorKind::UnexpectedEof => "Unexpected end of file",

    // Delimiter errors
    ErrorKind::UnmatchedOpeningDelimiter => "Unmatched opening delimiter",
    ErrorKind::UnmatchedClosingDelimiter => "Unmatched closing delimiter",
    ErrorKind::MismatchedDelimiter => "Mismatched delimiter",

    // Parser errors
    ErrorKind::UnexpectedToken => "Unexpected token",
    ErrorKind::ReservedKeyword => "Reserved keyword used as an identifier",
    ErrorKind::ExpectedIdentifier => "Expected identifier",
    ErrorKind::ExpectedType => "Expected type annotation",
    ErrorKind::ExpectedExpression => "Expected expression",
    ErrorKind::ExpectedStatement => "Expected statement",
    ErrorKind::ExpectedPattern => "Expected pattern",
    ErrorKind::InvalidTopLevelItem => "Invalid top-level item",
    ErrorKind::InvalidFunctionSignature => "Invalid function signature",
    ErrorKind::InvalidTemplate => "Invalid template",
    ErrorKind::ExpectedTemplate => "Expected template",
    ErrorKind::MismatchedTags => "Mismatched tags",
    ErrorKind::ExpectedAttributeValue => "Expected attribute value",
    ErrorKind::ExpectedClosureBody => "Expected closure body",
    ErrorKind::ExpectedToken => "Expected token",
    ErrorKind::ParserInfiniteLoop => "Parser infinite loop detected",
    ErrorKind::UnclosedElement => "Unclosed element",
    ErrorKind::UnclosedFragment => "Unclosed fragment",
    ErrorKind::InvalidAttributeValue => "Invalid attribute value",

    // Specific token errors
    ErrorKind::ExpectedInteger => "Expected integer literal",
    ErrorKind::ExpectedFloat => "Expected float literal",
    ErrorKind::ExpectedBoolean => "Expected boolean literal",
    ErrorKind::ExpectedString => "Expected string literal",
    ErrorKind::ExpectedChar => "Expected character literal",
    ErrorKind::ExpectedBytes => "Expected bytes literal",
    ErrorKind::ExpectedAssignment => "Expected assignment operator (=)",
    ErrorKind::ExpectedLParen => "Expected opening parenthesis '('",
    ErrorKind::ExpectedRParen => "Expected closing parenthesis ')'",
    ErrorKind::ExpectedLBrace => "Expected opening brace '{'",
    ErrorKind::ExpectedRBrace => "Expected closing brace '}'",
    ErrorKind::ExpectedLBracket => "Expected opening bracket '['",
    ErrorKind::ExpectedRBracket => "Expected closing bracket ']'",
    ErrorKind::ExpectedSemicolon => "Expected semicolon ';'",
    ErrorKind::ExpectedComma => "Expected comma ','",
    ErrorKind::ExpectedColon => "Expected colon ':'",
    ErrorKind::ExpectedArrow => "Expected arrow '->'",
    ErrorKind::ExpectedPrefix => "Expected prefix operator",
    ErrorKind::ExpectedPostfix => "Expected postfix operator",

    // Semantic errors
    ErrorKind::DuplicateDefinition => "Duplicate definition",
    ErrorKind::UndefinedVariable => "Undefined variable",
    ErrorKind::UndefinedType => "Undefined type",
    ErrorKind::UndefinedFunction => "Undefined function",
    ErrorKind::TypeMismatch => "Type mismatch",
    ErrorKind::InfiniteType => "Infinite type (occurs check failed)",
    ErrorKind::ArraySizeMismatch => "Array size mismatch",
    ErrorKind::ArgumentCountMismatch => "Argument count mismatch",
    ErrorKind::MissingStructField => "Missing struct field",
    ErrorKind::UnsupportedFieldDefault => "Unsupported field default",
    ErrorKind::InvalidAssignment => "Invalid assignment",
    ErrorKind::ImmutableVariable => "Cannot mutate immutable variable",
    ErrorKind::UseAfterMove => "Use of moved value",
    ErrorKind::DoubleFree => "Double free",
    ErrorKind::ConditionalMove => "Conditional free",
    ErrorKind::ValRequiresTypeAnnotation => {
      "`val` requires explicit type annotation"
    }
    ErrorKind::ValRequiresConstantInit => {
      "`val` requires a compile-time constant initializer"
    }
    ErrorKind::UndefinedTypeParam => "Undefined type parameter",
    ErrorKind::MissingDollarPrefix => "Type parameter requires `$` prefix",
    ErrorKind::InvalidReturn => "Invalid return statement",
    ErrorKind::InvalidReturnType => "Invalid return type",
    ErrorKind::InvalidBreak => "Invalid break statement",
    ErrorKind::InvalidContinue => "Invalid continue statement",
    ErrorKind::CyclicDependency => "Cyclic dependency detected",
    ErrorKind::InvalidFieldAccess => "Invalid field access",
    ErrorKind::InvalidMethodCall => "Invalid method call",
    ErrorKind::ArityMismatch => "Arity mismatch",
    ErrorKind::InvalidCast => "Invalid cast",
    ErrorKind::InvalidPattern => "Invalid pattern",
    ErrorKind::NonExhaustiveMatch => "Non-exhaustive `match`",
    ErrorKind::UnreachableCode => "Unreachable code",
    ErrorKind::UnusedVariable => "Unused variable",
    ErrorKind::UnusedFunction => "Unused function",
    ErrorKind::NonPascalCaseName => "Type name is not PascalCase",
    ErrorKind::NonScreamingCaseName => {
      "Constant name is not SCREAMING_SNAKE_CASE"
    }
    ErrorKind::NonSnakeCaseName => "Name is not snake_case",
    ErrorKind::CircularComponent => "Circular component instantiation",
    ErrorKind::EventOnComponent => "Event on a component tag",
    ErrorKind::StatementInTemplate => {
      "Statement inside a template interpolation"
    }
    ErrorKind::UnsupportedListItem => "Unsupported list item",
    ErrorKind::PackDotAccess => "Pack item reached with `.` instead of `::`",
    ErrorKind::TypeNestingTooDeep => "Type nested too deep",
    ErrorKind::UninitializedVariable => "Uninitialized variable",
    ErrorKind::InvalidSelfReference => "Invalid `self` reference",
    ErrorKind::InvalidTypeAnnotation => "Invalid type annotation",
    ErrorKind::UndefinedLabel => "Undefined label",
    ErrorKind::ExpectedTypeAnnotation => {
      "Expected type annotation: use `: Type =` or `:=`"
    }

    // Constant folding errors
    ErrorKind::DivisionByZero => "Division by zero",
    ErrorKind::RemainderByZero => "Remainder by zero",
    ErrorKind::IntegerOverflow => "Integer overflow",
    ErrorKind::ShiftAmountTooLarge => "Shift amount too large",
    ErrorKind::NegativeShiftAmount => "Negative shift amount",
    ErrorKind::FloatNaN => "Floating-point NaN result",
    ErrorKind::FloatInfinity => "Floating-point infinity result",
    ErrorKind::InvalidConstantOperation => "Invalid constant operation",

    // Code generation errors
    ErrorKind::StackUnderflow => "Stack underflow",
    ErrorKind::UnknownLocal => "Unknown local variable",
    ErrorKind::UnresolvedJump => "Unresolved jump target",
    ErrorKind::CraneliftError => "Code generation error",
    ErrorKind::ParenthesizedCondition => {
      "Parentheses are not allowed around conditions"
    }
    ErrorKind::MixedLoopBodyForms => {
      "loop body mixes the `=>` and `{ ... }` forms"
    }

    // Module system errors.
    ErrorKind::PackFileNotFound => "Pack file not found",
    ErrorKind::ModuleNotDeclared => "Module not declared in lib.zo",
    ErrorKind::UnresolvedModule => "Unresolved module",
    ErrorKind::CircularImport => "Circular import detected",
    ErrorKind::PrivatePackInLoad => {
      "Pack is private — declare it `pub pack` to load it"
    }
    ErrorKind::PrivateItemInLoad => {
      "Item is private — declare it `pub` to import it"
    }
    ErrorKind::ModuleNotReachable => {
      "Module not reachable through public re-export chain"
    }

    // FFI / `#link` errors.
    ErrorKind::LinkResolutionFailed => {
      "Cannot resolve `#link` — neither system nor vendor library found"
    }
    ErrorKind::LinkPathNotFileName => {
      "A staged `#link` library must be a file name"
    }

    // Entry-point errors.
    ErrorKind::MissingMainFunction => "`main` function not found",

    // String slice errors (compile-time only in v1).
    ErrorKind::StrSliceRequiresConstBounds => {
      "String slice bounds must be compile-time constants"
    }
    ErrorKind::StrSliceRequiresStr => {
      "String slice requires a compile-time string receiver"
    }
    ErrorKind::StrSliceOutOfBounds => "String slice range is out of bounds",
    ErrorKind::StrSliceInvalidRange => "String slice `lo` must be <= `hi`",

    // Structured-concurrency errors.
    ErrorKind::SpawnOutsideNursery => {
      "`spawn` requires an enclosing `nursery { }` scope"
    }
    ErrorKind::SpawnTooManyArguments => {
      "`spawn` passes more arguments than a task can receive"
    }
    ErrorKind::AwaitOnNonTask => "`await` expects a `Task<T>` value",
    ErrorKind::ChannelCapacityNotLiteral => {
      "`channel(N)` capacity must be an integer literal"
    }
    ErrorKind::CapturingClosureAsFnPointer => {
      "a capturing closure cannot be used as a function pointer"
    }

    // Repeat-array literal errors.
    ErrorKind::RepeatRequiresKnownLength => {
      "`[v...]` requires a `[N]T` type annotation to provide the length"
    }
    ErrorKind::RepeatLengthMismatch => {
      "repeat count does not match the array's declared length"
    }
    ErrorKind::RepeatCountNotConst => {
      "`[v...n]` count must be an integer literal"
    }

    // `%% serialize.` / `%% deserialize.` derive errors.
    ErrorKind::DeriveUnsupportedField => "field type cannot be derived to JSON",

    ErrorKind::UnsupportedGenericLiteral => {
      "interpolated string / regex literals not yet supported in cross-module \
       generic bodies"
    }
    ErrorKind::CrossModuleGenericTooLarge => {
      "cross-module generic body would push the importing tree past the \
       `u16::MAX` node cap"
    }
    ErrorKind::DuplicateAbstractImpl => {
      "conflicting `apply Abstract for Type` — two modules declared an \
       implementation of the same abstract for the same target type"
    }
    ErrorKind::DuplicatePublicName => {
      "two transitively-loaded modules expose a public item under the \
       same name — rename one of the items or use a selective \
       `load M::(specific_name);` so the consumer picks an explicit \
       winner"
    }
    ErrorKind::BoundNotSatisfied => {
      "a generic call site's concrete type does not satisfy the \
       abstract bound declared on the generic parameter"
    }
    ErrorKind::AbstractInheritanceUnsupported => {
      "abstract inheritance (`abstract X : Y`) is not supported — \
       abstracts are flat single-level declarations"
    }
    ErrorKind::AbstractNotDynSafe => {
      "this abstract is not safe for dynamic dispatch — a method \
       uses `Self` outside the receiver position"
    }
    // Rationale notes (severity = Note, emitted only with
    // `--explain-decisions`).
    ErrorKind::DeadCodeEliminated => "dead code eliminated",
    ErrorKind::UnreachableMatchArm => "unreachable `match` arm",

    _ => "Unknown error",
  }
}

/// Returns a label message for the error location.
fn error_label(kind: ErrorKind) -> &'static str {
  match kind {
    ErrorKind::UnexpectedCharacter => "this character is not valid here",
    ErrorKind::UnterminatedString => "string literal started here",
    ErrorKind::UnmatchedOpeningDelimiter => {
      "this delimiter has no matching closing delimiter"
    }
    ErrorKind::UnmatchedClosingDelimiter => {
      "no matching opening delimiter for this"
    }
    ErrorKind::MismatchedDelimiter => "delimiter type doesn't match opening",
    ErrorKind::ReservedKeyword => "this reserved word can't name a value",
    ErrorKind::ExpectedIdentifier => "expected an identifier here",
    ErrorKind::ExpectedLParen => "expected '(' here",
    ErrorKind::ExpectedRParen => "expected ')' here",
    ErrorKind::ExpectedLBrace => "expected '{' here",
    ErrorKind::ExpectedRBrace => "expected '}' here",
    ErrorKind::ExpectedLBracket => "expected '[' here",
    ErrorKind::ExpectedRBracket => "expected ']' here",
    ErrorKind::ExpectedSemicolon => "expected ';' here",
    ErrorKind::ExpectedComma => "expected ',' here",
    ErrorKind::ExpectedColon => "expected ':' here",
    ErrorKind::ExpectedArrow => "expected '->' here",
    ErrorKind::ExpectedAssignment => "expected '=' here",
    ErrorKind::UndefinedVariable => "variable not found in scope",
    ErrorKind::UndefinedType => "type not found in scope",
    ErrorKind::UndefinedFunction => "function not found in scope",
    ErrorKind::TypeMismatch => "types don't match here",
    ErrorKind::InfiniteType => "type references itself infinitely",
    ErrorKind::ArraySizeMismatch => "array sizes don't match",
    ErrorKind::ArgumentCountMismatch => "wrong number of arguments",
    ErrorKind::MissingStructField => {
      "this literal leaves a field without a value"
    }
    ErrorKind::UnsupportedFieldDefault => "this default is not a literal",
    ErrorKind::DuplicateDefinition => "already defined",
    ErrorKind::ImmutableVariable => "cannot assign to immutable variable",
    ErrorKind::UseAfterMove => "value used here after it was moved",
    ErrorKind::DoubleFree => "consumed again here",
    ErrorKind::ConditionalMove => "freed on some paths but not all",
    ErrorKind::ValRequiresTypeAnnotation => {
      "`val` requires `val x: Type = value`, not `:=`"
    }
    ErrorKind::UndefinedTypeParam => {
      "not declared in the type parameter list `<$T, ...>`"
    }
    ErrorKind::MissingDollarPrefix => {
      "type parameters must start with `$`, e.g. `<$T>`"
    }
    ErrorKind::ValRequiresConstantInit => {
      "initializer is not a compile-time constant"
    }
    ErrorKind::InvalidFieldAccess => "field not found on this type",
    ErrorKind::InvalidMethodCall => "method not found on this type",
    ErrorKind::ArityMismatch => "wrong number of arguments",
    ErrorKind::InvalidCast => "invalid cast between these types",
    ErrorKind::InvalidPattern => "invalid pattern here",
    ErrorKind::NonExhaustiveMatch => {
      "this `match` does not cover every possible value — \
       add the missing arms or a `_` wildcard"
    }
    ErrorKind::UnreachableCode => "this code will never execute",
    ErrorKind::UnusedVariable => "variable is never used",
    ErrorKind::UnusedFunction => "function is never called",
    ErrorKind::NonPascalCaseName => "expected a PascalCase name",
    ErrorKind::NonScreamingCaseName => "expected a SCREAMING_SNAKE_CASE name",
    ErrorKind::NonSnakeCaseName => "expected a snake_case name",
    ErrorKind::CircularComponent => "this instantiation includes itself",
    ErrorKind::EventOnComponent => {
      "components receive events as function props"
    }
    ErrorKind::StatementInTemplate => {
      "this is a statement, not a template expression"
    }
    ErrorKind::UnsupportedListItem => "this list item can't be rendered yet",
    ErrorKind::PackDotAccess => "a pack is not a value — use `::` here",
    ErrorKind::TypeNestingTooDeep => "this type nests more than 64 levels deep",
    ErrorKind::UninitializedVariable => "used before initialization",
    ErrorKind::InvalidSelfReference => "`self` used outside of `apply` block",
    ErrorKind::InvalidTypeAnnotation => "invalid type here",
    ErrorKind::UndefinedLabel => "label not found",
    ErrorKind::CyclicDependency => "cycle detected here",
    ErrorKind::DivisionByZero => "division by zero here",
    ErrorKind::RemainderByZero => "remainder by zero here",
    ErrorKind::IntegerOverflow => "value overflows this type",
    ErrorKind::ShiftAmountTooLarge => "shift exceeds bit width",
    ErrorKind::NegativeShiftAmount => "negative shift amount",
    ErrorKind::FloatNaN => "operation produces NaN",
    ErrorKind::FloatInfinity => "operation produces infinity",
    ErrorKind::InvalidConstantOperation => "cannot evaluate at compile time",
    ErrorKind::StackUnderflow => "stack underflow occurred here",
    ErrorKind::ExpectedTypeAnnotation => {
      "`=` requires a type annotation; use `:=` to infer"
    }
    ErrorKind::ParenthesizedCondition => "remove these parentheses",
    ErrorKind::MixedLoopBodyForms => {
      "drop the `=>` (block form) or replace `{ ... }` with a single expression (line form)"
    }
    ErrorKind::UnterminatedChar => "unterminated character",
    ErrorKind::InvalidEscapeSequence => "unknown escape code",
    ErrorKind::EmptyCharLiteral | ErrorKind::EmptyCharLit => "empty here",
    ErrorKind::InvalidReturnType => "invalid return type",
    ErrorKind::UnterminatedBytes => "unterminated byte literal",

    // Structured-concurrency errors.
    ErrorKind::SpawnOutsideNursery => "no enclosing `nursery` for this spawn",
    ErrorKind::SpawnTooManyArguments => "this spawn",
    ErrorKind::AwaitOnNonTask => "this is not a `Task<T>`",
    ErrorKind::ChannelCapacityNotLiteral => "expected an integer literal here",
    ErrorKind::CapturingClosureAsFnPointer => {
      "this closure captures a variable"
    }

    // FFI / `#link` errors.
    ErrorKind::LinkResolutionFailed => "library not found at this path",
    ErrorKind::LinkPathNotFileName => "this path has a directory part",

    // Entry-point errors.
    ErrorKind::MissingMainFunction => {
      "expected `fun main() { ... }` somewhere in this file"
    }

    // Abstract bound errors.
    ErrorKind::BoundNotSatisfied => {
      "this value's type has no `apply <Abstract> for <Type>` impl"
    }
    ErrorKind::AbstractInheritanceUnsupported => {
      "drop the `: ParentAbstract` — abstracts cannot inherit"
    }
    ErrorKind::AbstractNotDynSafe => {
      "swap `any <Abstract>` for the implicit-mono form, or drop the \
       `Self`-using method"
    }

    // Rationale notes.
    ErrorKind::DeadCodeEliminated => {
      "this function is never reached from `main` and was removed"
    }
    ErrorKind::UnreachableMatchArm => "earlier arms already cover this case",

    _ => "here",
  }
}

/// Returns a help message for the error.
/// Label for the secondary span (e.g., the opening delimiter).
fn secondary_label(kind: ErrorKind) -> &'static str {
  match kind {
    ErrorKind::MismatchedDelimiter => "opened here",
    ErrorKind::UnmatchedOpeningDelimiter => {
      "this closing delimiter skipped over it"
    }
    ErrorKind::LinkResolutionFailed => {
      "vendor fallback also missing — expected under `<exe-dir>/../lib/vendor/`"
    }
    ErrorKind::BoundNotSatisfied => "bound declared here on this parameter",
    ErrorKind::TypeMismatch => "conflicts with this type",
    _ => "related location",
  }
}

fn error_help(kind: ErrorKind) -> Option<&'static str> {
  match kind {
    ErrorKind::UnterminatedString => {
      Some("Add a closing quote to terminate the string")
    }
    ErrorKind::ExpectedSemicolon => {
      Some("Add a semicolon ';' to end the statement")
    }
    ErrorKind::UnmatchedOpeningDelimiter => {
      Some("Add the corresponding closing delimiter")
    }
    ErrorKind::UnmatchedClosingDelimiter => {
      Some("Remove this delimiter or add its opening pair")
    }
    ErrorKind::ReservedKeyword => Some(
      "Reserved words name language constructs, so they can't name a value — rename the binding",
    ),
    ErrorKind::ExpectedIdentifier => {
      Some("Provide a valid identifier (e.g., variable or function name)")
    }
    ErrorKind::StatementInTemplate => Some(
      "Render lists with the map form: \
       `{items.map(fn(item) => <li>{item}</li>)}`",
    ),
    ErrorKind::UnsupportedListItem => Some(
      "A list item renders one wrapping tag with the whole item — \
       `{item}`. Per-field access (`{item.field}`) and component \
       items are not supported yet; map a `[]str` of the text you \
       need instead",
    ),
    ErrorKind::PackDotAccess => {
      Some("Reach a pack's items with the `::` path, e.g. `pack::item()`")
    }
    ErrorKind::TypeNestingTooDeep => Some(
      "Name the inner levels with a struct or a `type` alias, or \
       flatten the data",
    ),
    ErrorKind::EventOnComponent => Some(
      "Declare a function parameter on the component (e.g. `on_click: \
       Fn() -> unit`), wire it inside the body with \
       `@click={on_click}`, and pass the handler as `on_click={...}` \
       at the use site",
    ),
    ErrorKind::ImmutableVariable => {
      Some("Use 'mut' to declare a mutable variable")
    }
    ErrorKind::UseAfterMove => Some(
      "The value was consumed by an `own self` method; bind a fresh value before using it again",
    ),
    ErrorKind::DoubleFree => Some(
      "This value was already consumed by an `own self` method; remove the duplicate consume",
    ),
    ErrorKind::ConditionalMove => Some(
      "Free this owned value on every path or none; a path-dependent free can double-free or leak",
    ),
    ErrorKind::UndefinedTypeParam => {
      Some("Add `$U` to the type parameter list: `<$T, $U>`")
    }
    ErrorKind::MissingDollarPrefix => {
      Some("Use `$T` instead of `T` in the parameter list")
    }
    ErrorKind::ValRequiresTypeAnnotation => Some(
      "Use `val X: int = 42;` — `:=` inference is not allowed for constants",
    ),
    ErrorKind::ValRequiresConstantInit => Some(
      "Only literals and constant expressions are allowed: `42`, `3.14`, `\"hello\"`, `true`",
    ),
    ErrorKind::InvalidBreak => Some("'break' can only be used inside a loop"),
    ErrorKind::InvalidContinue => {
      Some("'continue' can only be used inside a loop")
    }
    ErrorKind::InvalidReturn => {
      Some("'return' can only be used inside a function")
    }
    ErrorKind::ExpectedTypeAnnotation => Some(
      "Either add a type: `imu x: int = 42` or use `:=` to infer: `imu x := 42`",
    ),
    ErrorKind::ParenthesizedCondition => {
      Some("Write `if cond {` instead of `if (cond) {`")
    }
    ErrorKind::MixedLoopBodyForms => Some(
      "Block form: `while cond { ... }`. Line form: `while cond => expr`. Pick one — don't mix them as `while cond => { ... }`.",
    ),
    ErrorKind::InvalidEscapeSequence => Some(
      "Check if you have a typo. If you want a literal backslash,\nuse the double escape `\\\\` instead",
    ),
    ErrorKind::EmptyCharLiteral | ErrorKind::EmptyCharLit => Some(
      "If you meant to use a space, try `' '`.\nIf you need an empty sequence of text, use a string `\"\"` instead",
    ),
    ErrorKind::UnterminatedBytes => {
      Some("Close the literal by adding a backtick at the end")
    }
    ErrorKind::MismatchedDelimiter => {
      Some("Change the closing delimiter to match the opening one")
    }
    ErrorKind::InvalidReturnType => {
      Some("Remove the return type or use `fun main() {}`")
    }

    // Structured-concurrency errors.
    ErrorKind::SpawnOutsideNursery => Some(
      "Wrap the call in `nursery { spawn ... }` so the task's lifetime is bound to a parent scope",
    ),
    ErrorKind::SpawnTooManyArguments => Some(
      "Group the values in a struct and pass the struct: it counts as one argument",
    ),
    ErrorKind::AwaitOnNonTask => Some(
      "`await` only unwraps values produced by `spawn`. Check that the awaited expression returns a task handle",
    ),
    ErrorKind::ChannelCapacityNotLiteral => Some(
      "Write the buffer size as a literal, e.g. `channel(4)`. Variable references are post-MVP",
    ),
    ErrorKind::CapturingClosureAsFnPointer => Some(
      "Pass a top-level function or a closure that captures nothing — a bare function pointer carries no captured environment",
    ),

    ErrorKind::LinkPathNotFileName => Some(
      "Write only the file name, like `@executable_path/libfoo.dylib` or `vendor: \"libfoo.dylib\"`",
    ),

    ErrorKind::MissingMainFunction => Some(
      "Every zo program needs a `fun main() { ... }` to be runnable. Add one as the entry point",
    ),

    ErrorKind::UnsupportedFieldDefault => Some(
      "A field default is a number, `true`, `false` or a string. Give any other value in the struct literal",
    ),
    ErrorKind::MissingStructField => Some(
      "Give every field a value, or declare a default in the struct: `name: Type = value`",
    ),

    ErrorKind::PrivatePackInLoad => {
      Some("Mark the pack as `pub pack` in `lib.zo` to expose it outside")
    }
    ErrorKind::PrivateItemInLoad => {
      Some("Mark the item as `pub` to expose it outside its module")
    }
    ErrorKind::ModuleNotReachable => Some(
      "Every link in a `pub load` chain must itself be `pub pack` and `pub load`",
    ),

    _ => None,
  }
}

/// Returns a note for the error.
///
/// Notes are Elm/rustc-style attached secondary context —
/// "here's *why* this is happening" prose that complements
/// the primary message and the action-oriented `help`. The
/// human renderer surfaces them via ariadne's `with_note()`;
/// the JSON renderer emits the same string in the
/// `notes: [...]` array so agents see the same context.
pub(crate) fn error_note(kind: ErrorKind) -> Option<&'static str> {
  match kind {
    ErrorKind::NumberTooLarge => {
      Some("The maximum value for integers is 2^64 - 1")
    }
    ErrorKind::LinkPathNotFileName => Some(
      "zo copies a staged library next to your binary under this name.\nA directory part would copy a file from, or to, a place outside the build output",
    ),
    ErrorKind::EmptyCharLiteral | ErrorKind::EmptyCharLit => Some(
      "A `char` represents exactly one Unicode scalar.\nIt cannot be empty because it must have a value in memory",
    ),
    ErrorKind::InvalidEscapeSequence => Some(
      "A backslash `\\` starts a special sequence like `\\n` (newline).\nzo only supports: `\\n`, `\\r`, `\\t`, `\\\\`, `\\'`, `\\\"`, `\\0`",
    ),
    ErrorKind::UnterminatedBytes => Some(
      "A byte literal represents a single 8-bit value.\nIt must start and end with a backtick",
    ),
    ErrorKind::MismatchedDelimiter | ErrorKind::UnmatchedOpeningDelimiter => {
      Some(
        "Every opening delimiter must be closed by its matching partner.\n`(` with `)`, `[` with `]`, `{` with `}`",
      )
    }
    ErrorKind::InvalidReturnType => Some(
      "The `main` function is the program entry point.\nIt must return unit (no value)",
    ),
    ErrorKind::TypeMismatch => {
      Some("The types of both operands must be compatible")
    }
    ErrorKind::BoundNotSatisfied => Some(
      "Add an `apply <Abstract> for <ConcreteType> { ... }` block,\nor pass a value of a type that already implements the abstract.",
    ),
    ErrorKind::AbstractInheritanceUnsupported => Some(
      "Express the relationship as `apply <Parent> for <Type>` blocks alongside\n\
       the child impl. Each abstract stays a flat single-level declaration.",
    ),
    ErrorKind::AbstractNotDynSafe => Some(
      "Use the implicit-mono form: `fun render(item: Drawable)` for\n\
       monomorphisation, or `<$T: Drawable>(item: $T)` for explicit. Both\n\
       sidestep the vtable's uniform-call constraint that `any` requires.",
    ),

    // Structured-concurrency notes.
    ErrorKind::SpawnOutsideNursery => Some(
      "Per zo's structured-concurrency model, every spawned task\nmust have a lexical parent nursery. Orphan spawns are rejected\nat compile time.",
    ),
    ErrorKind::SpawnTooManyArguments => Some(
      "A spawned function starts with its arguments in the 8 argument\nregisters. A plain call passes the rest on the caller's stack,\nand a new task has no caller",
    ),

    _ => None,
  }
}

impl Default for ErrorRenderer {
  fn default() -> Self {
    Self::new()
  }
}

/// Convenience function to render errors directly to stderr.
pub fn render_errors_to_stderr(
  aggregator: &ErrorAggregator,
  files: &[(PathBuf, String)],
) -> io::Result<()> {
  let renderer = ErrorRenderer::new();

  renderer.render(aggregator, files)
}

/// Resolves an error's source text and display filename
/// from the file table. Falls back to index 0 when the
/// error carries no file_id or the id is out of range.
fn file_for_error<'a>(
  error: &Error,
  files: &'a [(PathBuf, String)],
) -> (&'a str, String) {
  let idx = error
    .file_id()
    .map(|id| id as usize)
    .unwrap_or(0)
    .min(files.len().saturating_sub(1));

  let (path, source) = &files[idx];

  let filename = display_filename(path);

  (source.as_str(), filename)
}

/// Removes ANSI CSI escape sequences (`ESC [ … final`) from
/// `input`, leaving the text untouched. Operates on `char`s so
/// multi-byte UTF-8 passes through intact — escape sequences are
/// always ASCII.
fn strip_ansi(input: &str) -> String {
  let mut out = String::with_capacity(input.len());
  let mut chars = input.chars();

  while let Some(c) = chars.next() {
    if c != '\u{1b}' {
      out.push(c);

      continue;
    }

    // ESC — skip the CSI: the `[`, then params, up to the final
    // byte (the first char in `@`..=`~`, e.g. the `m` of an SGR).
    if chars.next() != Some('[') {
      continue;
    }

    for next in chars.by_ref() {
      if ('@'..='~').contains(&next) {
        break;
      }
    }
  }

  out
}

/// Extracts a display filename from a path. A file name is as
/// untrusted as the source it holds, so it gets the same control
/// character treatment.
fn display_filename(path: &Path) -> String {
  let name = path
    .file_name()
    .map(|n| n.to_string_lossy())
    .unwrap_or_else(|| path.to_string_lossy());

  neutralize_control_chars(&name).into_owned()
}

/// Replace every control character except tab and the line endings
/// with U+FFFD. The replacement is one character for one character,
/// so char offsets computed on the original text stay valid.
fn neutralize_control_chars(text: &str) -> Cow<'_, str> {
  let is_unsafe = |c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r');

  if !text.contains(is_unsafe) {
    return Cow::Borrowed(text);
  }

  Cow::Owned(
    text
      .chars()
      .map(|c| {
        if is_unsafe(c) {
          char::REPLACEMENT_CHARACTER
        } else {
          c
        }
      })
      .collect(),
  )
}

#[cfg(test)]
mod neutralize_control_chars_tests {
  use super::neutralize_control_chars;

  use std::borrow::Cow;

  #[test]
  fn clean_text_is_borrowed() {
    let text = "imu x := 1;\n\tshowln(x);\r\n";

    assert!(matches!(neutralize_control_chars(text), Cow::Borrowed(_)));
  }

  #[test]
  fn escape_sequences_lose_their_escape() {
    let hostile = "x \u{1b}]52;c;AAAA\u{7} \u{1b}[2J \u{9b}31m";
    let shown = neutralize_control_chars(hostile);

    assert!(!shown.contains('\u{1b}'));
    assert!(!shown.contains('\u{7}'));
    assert!(!shown.contains('\u{9b}'));
    assert_eq!(shown.chars().count(), hostile.chars().count());
  }
}

#[cfg(test)]
mod span_to_range_tests {
  use super::{char_offset_for_byte, span_to_range};

  use zo_span::Span;

  /// Well-formed span over a multi-byte char — `¥` starts at
  /// byte 0, spans 2 bytes. Expected char range is 0..1.
  #[test]
  fn well_formed_multibyte_span() {
    let src = "¥";
    let range = span_to_range(Span { start: 0, len: 2 }, src);

    assert_eq!(range, 0..1);
  }

  /// Pathological span — `len` ends in the middle of a
  /// multi-byte char. Must NOT panic; must clamp. Before the
  /// fix, this produced the exact failure mode reported by
  /// `lit-char-utf8.zo`: "byte index 1 is not a char boundary".
  #[test]
  fn mid_codepoint_end_does_not_panic() {
    let src = "¥";
    let range = span_to_range(Span { start: 0, len: 1 }, src);

    // End clamps to a valid char boundary (>= start). Either 0
    // or 1 is acceptable — the invariant is: no panic, range
    // is well-ordered.
    assert!(range.start <= range.end);
  }

  /// Start ALSO in the middle of a codepoint (rarer but
  /// still possible if an upstream span is wrong on both
  /// sides).
  #[test]
  fn mid_codepoint_start_does_not_panic() {
    let src = "¥z";
    let range = span_to_range(Span { start: 1, len: 1 }, src);

    assert!(range.start <= range.end);
  }

  /// Span that overruns `source.len()` must clamp, not panic.
  #[test]
  fn out_of_bounds_span_does_not_panic() {
    let src = "abc";
    let range = span_to_range(
      Span {
        start: 10,
        len: 100,
      },
      src,
    );

    assert_eq!(range, 3..3);
  }

  /// Empty source — any span must degrade gracefully to
  /// `0..0`.
  #[test]
  fn empty_source() {
    let src = "";
    let range = span_to_range(Span { start: 5, len: 3 }, src);

    assert_eq!(range, 0..0);
  }

  /// `char_offset_for_byte` counts complete chars ending at
  /// or before `byte_pos`. Partial chars (`byte_pos` inside
  /// a multi-byte sequence) don't count — matches the
  /// "how many whole chars have we stepped past" semantic
  /// without panicking on non-boundary offsets.
  /// Anchored to `¥€` (bytes: 0xC2 0xA5 0xE2 0x82 0xAC,
  /// 2 chars).
  #[test]
  fn char_offset_counts_preceding_chars() {
    let src = "¥€";

    assert_eq!(char_offset_for_byte(src, 0), 0);
    assert_eq!(char_offset_for_byte(src, 2), 1);
    assert_eq!(char_offset_for_byte(src, 5), 2);
    // Mid-codepoint — partial char doesn't count.
    assert_eq!(char_offset_for_byte(src, 1), 0);
    assert_eq!(char_offset_for_byte(src, 3), 1);
    assert_eq!(char_offset_for_byte(src, 4), 1);
  }

  /// Behavior on ASCII matches `chars().count()` exactly for
  /// valid byte boundaries — the new walker can't regress
  /// the single-byte path.
  #[test]
  fn ascii_matches_chars_count() {
    let src = "hello";

    for i in 0..=src.len() {
      assert_eq!(char_offset_for_byte(src, i), i);
    }
  }
}

#[cfg(test)]
mod strip_ansi_tests {
  use super::strip_ansi;

  /// A colored run (SGR set + reset) collapses to its text.
  #[test]
  fn drops_sgr_sequences() {
    let colored = "\u{1b}[31mError\u{1b}[0m: oops";

    assert_eq!(strip_ansi(colored), "Error: oops");
  }

  /// 256-color and multi-parameter sequences are removed whole.
  #[test]
  fn drops_extended_sequences() {
    let colored = "\u{1b}[38;5;155mhi\u{1b}[0m";

    assert_eq!(strip_ansi(colored), "hi");
  }

  /// Plain UTF-8 text is preserved byte-for-byte — the `—` and
  /// `•` the diagnostics use must survive the strip.
  #[test]
  fn preserves_multibyte_text() {
    let plain = "Note • types don't match — here";

    assert_eq!(strip_ansi(plain), plain);
  }
}
