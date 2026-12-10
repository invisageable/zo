use crate::{LinkError, link_macho};

use zo_codegen_backend::{MachoLinkObject, Target};
use zo_writer_macho::{CODE_OFFSET, TEXT_START_IN_PAGE};

use rustc_hash::FxHashMap as HashMap;

/// Bytes of one extern stub: `ADRP`, `LDR`, `BR`.
const STUB_SIZE: u32 = 12;
/// Size of the `mach_header_64`.
const HEADER_SIZE: usize = 32;
/// `LC_LOAD_DYLIB`.
const LC_LOAD_DYLIB: u32 = 0xC;
/// `LC_MAIN`.
const LC_MAIN: u32 = 0x8000_0028;
/// Page size the code offset moves by.
const PAGE_SIZE: u32 = 0x1000;

/// A link object whose code is `count` extern stubs, each bound
/// to a symbol in its own `#link` library.
fn object_with_dylibs(count: usize) -> MachoLinkObject {
  let mut extern_used = Vec::new();
  let mut extern_stub_offsets = HashMap::default();
  let mut extern_dylib_paths = HashMap::default();

  for index in 0..count {
    let symbol = format!("_provider_{index}_call");

    extern_stub_offsets.insert(symbol.clone(), index as u32 * STUB_SIZE);
    extern_dylib_paths.insert(
      symbol.clone(),
      format!("@executable_path/libzo_provider_number_{index}.dylib"),
    );
    extern_used.push(symbol);
  }

  MachoLinkObject {
    code: vec![0; count * STUB_SIZE as usize],
    functions: HashMap::default(),
    string_data: Vec::new(),
    string_fixups: Vec::new(),
    function_addr_fixups: Vec::new(),
    template_data: Vec::new(),
    has_templates: false,
    extern_used,
    extern_stub_offsets,
    extern_fixups: Vec::new(),
    call_fixups: Vec::new(),
    main_offset: Some(0),
    ui_entry_offset: None,
    extern_dylib_paths,
  }
}

fn read_u32(binary: &[u8], at: usize) -> u32 {
  u32::from_le_bytes(binary[at..at + 4].try_into().unwrap())
}

/// Every load command of `binary` as `(command, offset)`.
fn load_commands(binary: &[u8]) -> Vec<(u32, usize)> {
  let count = read_u32(binary, 16);
  let mut offset = HEADER_SIZE;
  let mut commands = Vec::new();

  for _ in 0..count {
    commands.push((read_u32(binary, offset), offset));

    offset += read_u32(binary, offset + 4) as usize;
  }

  commands
}

/// A program with twenty `#link` libraries used to lose its last
/// load commands: they ran past the room in front of the code.
#[test]
fn twenty_link_libraries_fit_before_the_code() {
  let output = link_macho(object_with_dylibs(20), Target::Arm64AppleDarwin)
    .expect("twenty libraries link");

  let binary = &output.executable;
  let commands = load_commands(binary);
  let header_end = HEADER_SIZE + read_u32(binary, 20) as usize;

  let dylibs = commands
    .iter()
    .filter(|(command, _)| *command == LC_LOAD_DYLIB)
    .count();

  // The twenty libraries and libSystem.
  assert_eq!(dylibs, 21);

  let (_, main_at) = commands
    .iter()
    .find(|(command, _)| *command == LC_MAIN)
    .expect("an entry point command");

  // `LC_MAIN` holds the entry point's file offset, which is the
  // start of the code here.
  let code_offset = read_u32(binary, main_at + 8);

  assert!(
    header_end > CODE_OFFSET as usize,
    "the test needs an overflow"
  );
  assert!(header_end <= code_offset as usize);
  assert_eq!(code_offset % PAGE_SIZE, TEXT_START_IN_PAGE);
}

#[test]
fn a_few_libraries_keep_the_first_code_offset() {
  let output = link_macho(object_with_dylibs(2), Target::Arm64AppleDarwin)
    .expect("two libraries link");

  let binary = &output.executable;
  let (_, main_at) = load_commands(binary)
    .into_iter()
    .find(|(command, _)| *command == LC_MAIN)
    .expect("an entry point command");

  assert_eq!(read_u32(binary, main_at + 8), CODE_OFFSET);
}

#[test]
fn more_libraries_than_an_ordinal_names_is_an_error() {
  let result = link_macho(object_with_dylibs(300), Target::Arm64AppleDarwin);

  assert!(matches!(
    result,
    Err(LinkError::TooManyDylibs {
      count: 301,
      limit: 253,
    })
  ));
}
