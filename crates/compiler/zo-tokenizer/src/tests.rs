pub(crate) mod common;
pub(crate) mod errors;
pub(crate) mod expression_templates;
pub(crate) mod interpolation;

use crate::tests::common::assert_tokens_stream;

use zo_token::Token;

#[test]
fn test_whitespaces() {
  assert_tokens_stream(
    "\n \t a \n b \t",
    &[(Token::Ident, "a"), (Token::Ident, "b"), (Token::Eof, "")],
  );
}

#[test]
fn test_comments() {
  assert_tokens_stream(
    r#"
      a -- line comments
      b
      a -* block comments *- b
    "#,
    &[
      (Token::Ident, "a"),
      (Token::Ident, "b"),
      (Token::Ident, "a"),
      (Token::Ident, "b"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_punctuation() {
  assert_tokens_stream(
    ", . : ; -> => -* ->> *- ::",
    &[
      (Token::Comma, ","),
      (Token::Dot, "."),
      (Token::Colon, ":"),
      (Token::Semicolon, ";"),
      (Token::Arrow, "->"),
      (Token::FatArrow, "=>"),
      (Token::ColonColon, "::"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_delimiters() {
  assert_tokens_stream(
    "() {} []",
    &[
      (Token::LParen, "("),
      (Token::RParen, ")"),
      (Token::LBrace, "{"),
      (Token::RBrace, "}"),
      (Token::LBracket, "["),
      (Token::RBracket, "]"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_arithmetic_operators() {
  assert_tokens_stream(
    "+ - * / %",
    &[
      (Token::Plus, "+"),
      (Token::Minus, "-"),
      (Token::Star, "*"),
      (Token::Slash, "/"),
      (Token::Percent, "%"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_assignment_operators() {
  assert_tokens_stream(
    "= := += -= *= /= %= &= |= ^= <<= >>=",
    &[
      (Token::Eq, "="),
      (Token::ColonEq, ":="),
      (Token::PlusEq, "+="),
      (Token::MinusEq, "-="),
      (Token::StarEq, "*="),
      (Token::SlashEq, "/="),
      (Token::PercentEq, "%="),
      (Token::AmpEq, "&="),
      (Token::PipeEq, "|="),
      (Token::CaretEq, "^="),
      (Token::LShiftEq, "<<="),
      (Token::RShiftEq, ">>="),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_comparison_operators() {
  assert_tokens_stream(
    "== != < > <= >=",
    &[
      (Token::EqEq, "=="),
      (Token::BangEq, "!="),
      (Token::Lt, "<"),
      (Token::Gt, ">"),
      (Token::LtEq, "<="),
      (Token::GtEq, ">="),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_logical_operators() {
  assert_tokens_stream(
    "&& || !",
    &[
      (Token::AmpAmp, "&&"),
      (Token::PipePipe, "||"),
      (Token::Bang, "!"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_bitwise_operators() {
  assert_tokens_stream(
    "& | ^ << >>",
    &[
      (Token::Amp, "&"),
      (Token::Pipe, "|"),
      (Token::Caret, "^"),
      (Token::LShift, "<<"),
      (Token::RShift, ">>"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_special_operators() {
  assert_tokens_stream(
    "? @ # $ %% .. ..= ...",
    &[
      (Token::Question, "?"),
      (Token::At, "@"),
      (Token::Hash, "#"),
      (Token::Dollar, "$"),
      (Token::Attribute, "%%"),
      (Token::DotDot, ".."),
      (Token::DotDotEq, "..="),
      (Token::Ellipsis, "..."),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_identifiers() {
  assert_tokens_stream(
    "_ foo _bar oof123 if_then FooBar",
    &[
      (Token::Ident, "_"),
      (Token::Ident, "foo"),
      (Token::Ident, "_bar"),
      (Token::Ident, "oof123"),
      (Token::Ident, "if_then"),
      (Token::Ident, "FooBar"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_declarations_keywords() {
  assert_tokens_stream(
    r#"
      abstract and apply enum ffi fn fun group
      imu load mut pack state struct type val
    "#,
    &[
      (Token::Abstract, "abstract"),
      (Token::And, "and"),
      (Token::Apply, "apply"),
      (Token::Enum, "enum"),
      (Token::Ffi, "ffi"),
      (Token::Fn, "fn"),
      (Token::Fun, "fun"),
      (Token::Group, "group"),
      (Token::Imu, "imu"),
      (Token::Load, "load"),
      (Token::Mut, "mut"),
      (Token::Pack, "pack"),
      (Token::State, "state"),
      (Token::Struct, "struct"),
      (Token::Type, "type"),
      (Token::Val, "val"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_control_flow_keywords() {
  assert_tokens_stream(
    r#"
      loop while for if else when
      break continue return match
    "#,
    &[
      (Token::Loop, "loop"),
      (Token::While, "while"),
      (Token::For, "for"),
      (Token::If, "if"),
      (Token::Else, "else"),
      (Token::When, "when"),
      (Token::Break, "break"),
      (Token::Continue, "continue"),
      (Token::Return, "return"),
      (Token::Match, "match"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_types_keywords() {
  assert_tokens_stream(
    r#"
      int s8 s16 s32 s64
      uint u8 u16 u32 u64
      float f32 f64
      bool bytes char str
    "#,
    &[
      (Token::IntType, "int"),
      (Token::S8Type, "s8"),
      (Token::S16Type, "s16"),
      (Token::S32Type, "s32"),
      (Token::S64Type, "s64"),
      (Token::UintType, "uint"),
      (Token::U8Type, "u8"),
      (Token::U16Type, "u16"),
      (Token::U32Type, "u32"),
      (Token::U64Type, "u64"),
      (Token::FloatType, "float"),
      (Token::F32Type, "f32"),
      (Token::F64Type, "f64"),
      (Token::BoolType, "bool"),
      (Token::BytesType, "bytes"),
      (Token::CharType, "char"),
      (Token::StrType, "str"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_others_keywords() {
  assert_tokens_stream(
    r#"
      pub raw wasm nursery spawn await
      as is self Self true false
    "#,
    &[
      (Token::Pub, "pub"),
      (Token::Raw, "raw"),
      (Token::Wasm, "wasm"),
      (Token::Nursery, "nursery"),
      (Token::Spawn, "spawn"),
      (Token::Await, "await"),
      (Token::As, "as"),
      (Token::Is, "is"),
      (Token::SelfLower, "self"),
      (Token::SelfUpper, "Self"),
      (Token::True, "true"),
      (Token::False, "false"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_integers() {
  assert_tokens_stream(
    r#"
      123 0xFF 0b101 0o77 1_000
      0x1A3F 0b1101_0101 0o123_456 42 9_876_543
    "#,
    &[
      (Token::Int, "123"),
      (Token::Int, "0xFF"),
      (Token::Int, "0b101"),
      (Token::Int, "0o77"),
      (Token::Int, "1_000"),
      (Token::Int, "0x1A3F"),
      (Token::Int, "0b1101_0101"),
      (Token::Int, "0o123_456"),
      (Token::Int, "42"),
      (Token::Int, "9_876_543"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_base_integers() {
  // b#/o#/x# = display-base hints. The value after # is
  // always decimal. The prefix controls showln formatting.
  // b#30 = decimal 30, displayed as binary "11110".
  // o#75 = decimal 75, displayed as octal "113".
  // x#76 = decimal 76, displayed as hex "4c".
  assert_tokens_stream(
    r#"
      b#0 b#30 b#255
      o#7 o#75 o#1000
      x#0 x#76 x#255
    "#,
    &[
      (Token::Int, "b#0"),
      (Token::Int, "b#30"),
      (Token::Int, "b#255"),
      (Token::Int, "o#7"),
      (Token::Int, "o#75"),
      (Token::Int, "o#1000"),
      (Token::Int, "x#0"),
      (Token::Int, "x#76"),
      (Token::Int, "x#255"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_floats() {
  assert_tokens_stream(
    r#"
      1.0 0.123 1e10 1.2e-5 3.14
      2.71828 0.0 10_000.0 6.022e23 1_000.000_1
    "#,
    &[
      (Token::Float, "1.0"),
      (Token::Float, "0.123"),
      (Token::Float, "1e10"),
      (Token::Float, "1.2e-5"),
      (Token::Float, "3.14"),
      (Token::Float, "2.71828"),
      (Token::Float, "0.0"),
      (Token::Float, "10_000.0"),
      (Token::Float, "6.022e23"),
      (Token::Float, "1_000.000_1"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_consecutive_underscores_in_numbers() {
  assert_tokens_stream(
    "1__000 0x__FF 0b__11",
    &[
      (Token::Int, "1__000"),
      (Token::Int, "0x__FF"),
      (Token::Int, "0b__11"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_hex_mixed_case() {
  assert_tokens_stream(
    "0xAbCdEf 0xABC 0xabc",
    &[
      (Token::Int, "0xAbCdEf"),
      (Token::Int, "0xABC"),
      (Token::Int, "0xabc"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_number_edge_cases() {
  assert_tokens_stream(
    r#"
        0 00 0_0 1_2_3_4_5
        0x0 0xFFFF_FFFF 0xdead_beef
        0b0 0b1111_0000_1111_0000
        0o0 0o777_777
        0.0 00.00 1_234.567_890
        1e0 1E0 1e+10 1E-10 0.5e-5
      "#,
    &[
      // Zero variations
      (Token::Int, "0"),
      (Token::Int, "00"),
      (Token::Int, "0_0"),
      (Token::Int, "1_2_3_4_5"),
      // Hex edge cases
      (Token::Int, "0x0"),
      (Token::Int, "0xFFFF_FFFF"),
      (Token::Int, "0xdead_beef"),
      (Token::Int, "0b0"),
      (Token::Int, "0b1111_0000_1111_0000"),
      // Octal edge cases
      (Token::Int, "0o0"),
      (Token::Int, "0o777_777"),
      // Float edge cases
      (Token::Float, "0.0"),
      (Token::Float, "00.00"),
      (Token::Float, "1_234.567_890"),
      // Scientific notation edge cases
      (Token::Float, "1e0"),
      (Token::Float, "1E0"),
      (Token::Float, "1e+10"),
      (Token::Float, "1E-10"),
      (Token::Float, "0.5e-5"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_chars() {
  assert_tokens_stream(
    "'a' 'Z' '\\0' '\\n' '\\t' '\\\\'",
    &[
      (Token::Char, "'a'"),
      (Token::Char, "'Z'"),
      (Token::Char, "'\\0'"),
      (Token::Char, "'\\n'"),
      (Token::Char, "'\\t'"),
      (Token::Char, "'\\\\'"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_bytes() {
  assert_tokens_stream(
    "`` `hello` `abc123` `test` `123` `hello world` `\\n`",
    &[
      (Token::Bytes, "``"),
      (Token::Bytes, "`hello`"),
      (Token::Bytes, "`abc123`"),
      (Token::Bytes, "`test`"),
      (Token::Bytes, "`123`"),
      (Token::Bytes, "`hello world`"),
      (Token::Bytes, "`\\n`"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_strings() {
  assert_tokens_stream(
    r#"
      "" "hello" "esc\n"
      $"" $"hello\n" $"raw\n"
    "#,
    &[
      (Token::String, "\"\""),
      (Token::String, "\"hello\""),
      (Token::String, "\"esc\\n\""),
      (Token::RawString, "$\"\""),
      (Token::RawString, "$\"hello\\n\""),
      (Token::RawString, "$\"raw\\n\""),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_raw_strings_special_chars() {
  assert_tokens_stream(
    r#"
      $"hello world" $"with'single" $"with`backticks`"
      $"path\to\file" $"tab space"
    "#,
    &[
      (Token::RawString, "$\"hello world\""),
      (Token::RawString, "$\"with'single\""),
      (Token::RawString, "$\"with`backticks`\""),
      (Token::RawString, "$\"path\\to\\file\""),
      (Token::RawString, "$\"tab space\""),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_escape_sequences_strings() {
  assert_tokens_stream(
    r#""\n" "\r" "\t" "\0" "\\""#,
    &[
      (Token::String, "\"\\n\""),
      (Token::String, "\"\\r\""),
      (Token::String, "\"\\t\""),
      (Token::String, "\"\\0\""),
      (Token::String, "\"\\\\\""),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_fragment_templates() {
  assert_tokens_stream(
    r#"
      ::= <></>;
    "#,
    &[
      (Token::TemplateAssign, "::="),
      (Token::TemplateFragmentStart, "<>"),
      (Token::TemplateFragmentEnd, "</>"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_text_templates() {
  assert_tokens_stream(
    r#"
      ::= <>hello world</>;
    "#,
    &[
      (Token::TemplateAssign, "::="),
      (Token::TemplateFragmentStart, "<>"),
      (Token::TemplateText, "hello world"),
      (Token::TemplateFragmentEnd, "</>"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_interpolation_templates() {
  assert_tokens_stream(
    r#"
      ::= <p>{user.name}</p>;
    "#,
    &[
      (Token::TemplateAssign, "::="),
      (Token::LAngle, "<"),
      (Token::Ident, "p"),
      (Token::RAngle, ">"),
      (Token::LBrace, "{"),
      (Token::Ident, "user"),
      (Token::Dot, "."),
      (Token::Ident, "name"),
      (Token::RBrace, "}"),
      (Token::LAngle, "<"),
      (Token::Slash2, "/"),
      (Token::Ident, "p"),
      (Token::RAngle, ">"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_nested_code_templates() {
  assert_tokens_stream(
    "::= <div class={if x { \"a\" } else { \"b\" }} />;",
    &[
      (Token::TemplateAssign, "::="),
      (Token::LAngle, "<"),
      (Token::Ident, "div"),
      (Token::Ident, "class"),
      (Token::Eq, "="),
      (Token::LBrace, "{"),
      (Token::If, "if"),
      (Token::Ident, "x"),
      (Token::LBrace, "{"),
      (Token::String, "\"a\""),
      (Token::RBrace, "}"),
      (Token::Else, "else"),
      (Token::LBrace, "{"),
      (Token::String, "\"b\""),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Slash2, "/"),
      (Token::RAngle, ">"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_template_fat_arrow_closure_body() {
  // `=>` opens a closure body; a following `<` plus tag name
  // rides the expression-template door, switching the lexer
  // into TEMPLATE mode so `<li>` is a template element, not a
  // comparison.
  assert_tokens_stream(
    "fn(t) => <li>{t}</li>",
    &[
      (Token::Fn, "fn"),
      (Token::LParen, "("),
      (Token::Ident, "t"),
      (Token::RParen, ")"),
      (Token::FatArrow, "=>"),
      (Token::LAngle, "<"),
      (Token::Ident, "li"),
      (Token::RAngle, ">"),
      (Token::LBrace, "{"),
      (Token::Ident, "t"),
      (Token::RBrace, "}"),
      (Token::LAngle, "<"),
      (Token::Slash2, "/"),
      (Token::Ident, "li"),
      (Token::RAngle, ">"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_block_simple() {
  assert_tokens_stream(
    "$: { p { color: cyan; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Ident, "p"),
      (Token::LBrace, "{"),
      (Token::Ident, "color"),
      (Token::Colon, ":"),
      (Token::StyleValue, "cyan"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_block_pseudo_class_selector() {
  // The selector colon (`.btn:hover {`) must NOT trigger the
  // property-value scan — `hover` stays an Ident and the rule's
  // braces stay balanced. The lookahead distinguishes it from the
  // property colon (`bg: red;`) by which structural byte comes
  // first (`{` = selector, `;`/`}` = property).
  assert_tokens_stream(
    "$: { .btn:hover { bg: red; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Dot, "."),
      (Token::Ident, "btn"),
      (Token::Colon, ":"),
      (Token::Ident, "hover"),
      (Token::LBrace, "{"),
      (Token::Ident, "bg"),
      (Token::Colon, ":"),
      (Token::StyleValue, "red"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_block_shorthand() {
  assert_tokens_stream(
    "$: { .title { fw: 800; ta: center; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Dot, "."),
      (Token::Ident, "title"),
      (Token::LBrace, "{"),
      (Token::Ident, "fw"),
      (Token::Colon, ":"),
      (Token::StyleValue, "800"),
      (Token::Semicolon, ";"),
      (Token::Ident, "ta"),
      (Token::Colon, ":"),
      (Token::StyleValue, "center"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_block_hex_color() {
  assert_tokens_stream(
    "$: { .card { bg: #b2f5ea; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Dot, "."),
      (Token::Ident, "card"),
      (Token::LBrace, "{"),
      (Token::Ident, "bg"),
      (Token::Colon, ":"),
      (Token::StyleValue, "#b2f5ea"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_block_compound_selector() {
  assert_tokens_stream(
    "$: { html body { w: 100%; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Ident, "html"),
      (Token::Ident, "body"),
      (Token::LBrace, "{"),
      (Token::Ident, "w"),
      (Token::Colon, ":"),
      (Token::StyleValue, "100%"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_returns_to_code() {
  assert_tokens_stream(
    "$: { p { color: cyan; } } fun main() {}",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Ident, "p"),
      (Token::LBrace, "{"),
      (Token::Ident, "color"),
      (Token::Colon, ":"),
      (Token::StyleValue, "cyan"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Fun, "fun"),
      (Token::Ident, "main"),
      (Token::LParen, "("),
      (Token::RParen, ")"),
      (Token::LBrace, "{"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_hyphenated_property() {
  assert_tokens_stream(
    "$: { .x { font-weight: bold; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Dot, "."),
      (Token::Ident, "x"),
      (Token::LBrace, "{"),
      (Token::Ident, "font-weight"),
      (Token::Colon, ":"),
      (Token::StyleValue, "bold"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_style_grouped_selector() {
  assert_tokens_stream(
    "$: { html, body { m: 0; } }",
    &[
      (Token::Dollar, "$"),
      (Token::Colon, ":"),
      (Token::LBrace, "{"),
      (Token::Ident, "html"),
      (Token::Comma, ","),
      (Token::Ident, "body"),
      (Token::LBrace, "{"),
      (Token::Ident, "m"),
      (Token::Colon, ":"),
      (Token::StyleValue, "0"),
      (Token::Semicolon, ";"),
      (Token::RBrace, "}"),
      (Token::RBrace, "}"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_template_fat_arrow_inside_interp() {
  // `{arr.map(fn(t) => <li>{t}</li>)}` — `=>` fires from
  // inside an interp (`brace_depth > 0`). The closure body
  // tokens (`<li>{t}</li>`) must lex as template markup,
  // and the trailing `)` of `.map(...)` must re-tokenize
  // as code (RParen, not template text). Regression test
  // for the lexer's `template_frame_base` +
  // `template_element_depth_at_frame_entry` machinery —
  // without them, `<li>` was tokenized as `Lt` `Ident`
  // `Gt` and the final `;` of the surrounding statement
  // got absorbed as Fn children.
  assert_tokens_stream(
    r#"imu view: </> ::= <ul>{x.map(fn(t) => <li>{t}</li>)}</ul>;"#,
    &[
      (Token::Imu, "imu"),
      (Token::Ident, "view"),
      (Token::Colon, ":"),
      (Token::TemplateType, "</>"),
      (Token::TemplateAssign, "::="),
      (Token::LAngle, "<"),
      (Token::Ident, "ul"),
      (Token::RAngle, ">"),
      (Token::LBrace, "{"),
      (Token::Ident, "x"),
      (Token::Dot, "."),
      (Token::Ident, "map"),
      (Token::LParen, "("),
      (Token::Fn, "fn"),
      (Token::LParen, "("),
      (Token::Ident, "t"),
      (Token::RParen, ")"),
      (Token::FatArrow, "=>"),
      (Token::LAngle, "<"),
      (Token::Ident, "li"),
      (Token::RAngle, ">"),
      (Token::LBrace, "{"),
      (Token::Ident, "t"),
      (Token::RBrace, "}"),
      (Token::LAngle, "<"),
      (Token::Slash2, "/"),
      (Token::Ident, "li"),
      (Token::RAngle, ">"),
      (Token::RParen, ")"),
      (Token::RBrace, "}"),
      (Token::LAngle, "<"),
      (Token::Slash2, "/"),
      (Token::Ident, "ul"),
      (Token::RAngle, ">"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn test_template_self_close_outermost_in_interp() {
  assert_tokens_stream(
    r#"imu view: </> ::= <ul>{x.map(fn(t) => <li />)}</ul>;"#,
    &[
      (Token::Imu, "imu"),
      (Token::Ident, "view"),
      (Token::Colon, ":"),
      (Token::TemplateType, "</>"),
      (Token::TemplateAssign, "::="),
      (Token::LAngle, "<"),
      (Token::Ident, "ul"),
      (Token::RAngle, ">"),
      (Token::LBrace, "{"),
      (Token::Ident, "x"),
      (Token::Dot, "."),
      (Token::Ident, "map"),
      (Token::LParen, "("),
      (Token::Fn, "fn"),
      (Token::LParen, "("),
      (Token::Ident, "t"),
      (Token::RParen, ")"),
      (Token::FatArrow, "=>"),
      (Token::LAngle, "<"),
      (Token::Ident, "li"),
      (Token::Slash2, "/"),
      (Token::RAngle, ">"),
      (Token::RParen, ")"),
      (Token::RBrace, "}"),
      (Token::LAngle, "<"),
      (Token::Slash2, "/"),
      (Token::Ident, "ul"),
      (Token::RAngle, ">"),
      (Token::Semicolon, ";"),
      (Token::Eof, ""),
    ],
  );
}

#[test]
fn radix_prefixed_integers_are_recorded() {
  let mut interner = zo_interner::Interner::new();

  let result =
    crate::Tokenizer::new("7 0xFF 12 0b101 0o17 x#255", &mut interner)
      .tokenize();

  assert_eq!(result.literals.int_literals, [7, 255, 12, 5, 15, 255]);
  assert_eq!(result.literals.int_radix_literals, [1, 3, 4]);
  assert!(result.literals.is_radix_literal(3));
  assert!(!result.literals.is_radix_literal(5));
}

#[test]
fn test_tuple_index_stops_at_its_last_digit() {
  assert_tokens_stream(
    "pair.1.0 + 1.0",
    &[
      (Token::Ident, "pair"),
      (Token::Dot, "."),
      (Token::Int, "1"),
      (Token::Dot, "."),
      (Token::Int, "0"),
      (Token::Plus, "+"),
      (Token::Float, "1.0"),
      (Token::Eof, ""),
    ],
  );
}
