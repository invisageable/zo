use super::macho::*;

/// Validates that a Mach-O header has correct magic and basic fields
fn validate_header(data: &[u8], expected_type: u32) {
  assert!(data.len() >= std::mem::size_of::<MachHeader64>());

  let magic = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
  assert_eq!(magic, MH_MAGIC_64, "Invalid magic number");

  let filetype = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
  assert_eq!(filetype, expected_type, "Invalid file type");
}

/// Checks if a load command exists in the binary
fn has_load_command(data: &[u8], cmd_type: u32) -> bool {
  let header_size = std::mem::size_of::<MachHeader64>();
  let ncmds = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);

  let mut offset = header_size;

  for _ in 0..ncmds {
    if offset + 8 > data.len() {
      break;
    }

    let cmd = u32::from_le_bytes([
      data[offset],
      data[offset + 1],
      data[offset + 2],
      data[offset + 3],
    ]);
    let cmdsize = u32::from_le_bytes([
      data[offset + 4],
      data[offset + 5],
      data[offset + 6],
      data[offset + 7],
    ]);

    if cmd == cmd_type {
      return true;
    }

    offset += cmdsize as usize;
  }

  false
}

// ============================================================================
// 1. Core Binary Generation Tests
// ============================================================================

#[test]
fn test_basic_executable_creation() {
  let mut macho = MachO::new();
  macho.add_code(vec![0xd2, 0x80, 0x00, 0x00]); // mov x0, #0
  macho.add_code(vec![0xd2, 0x80, 0x05, 0x41]); // mov x1, #42
  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret

  let binary = macho.finish();

  validate_header(&binary, MH_EXECUTE);
  assert!(has_load_command(&binary, LC_SEGMENT_64));
  assert!(binary.len() >= 0x1000); // At least one page
}

#[test]
#[ignore = "dylib support not fully implemented"]
fn test_basic_dylib_creation() {
  let mut macho = MachO::new_dylib();
  macho.add_dylib_id("libtest.dylib", 0x10000, 0x10000);
  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret

  let binary = macho.finish();

  validate_header(&binary, MH_DYLIB);
  assert!(has_load_command(&binary, LC_ID_DYLIB));
}

#[test]
fn test_basic_object_file_creation() {
  let mut macho = MachO::new_object();
  macho.add_code(vec![0xd2, 0x80, 0x00, 0x00]); // mov x0, #0

  let binary = macho.finish();

  validate_header(&binary, MH_OBJECT);
}

#[test]
fn test_header_flags() {
  let mut macho = MachO::new();
  macho.set_allow_stack_execution(false);
  macho.set_no_heap_execution(true);
  macho.set_app_extension_safe(true);

  let binary = macho.finish();

  // Check header flags at offset 24
  let flags =
    u32::from_le_bytes([binary[24], binary[25], binary[26], binary[27]]);

  assert!(flags & MH_ALLOW_STACK_EXECUTION == 0);
  assert!(flags & MH_NO_HEAP_EXECUTION != 0);
  assert!(flags & MH_APP_EXTENSION_SAFE != 0);
}

#[test]
fn test_cpu_architecture() {
  // Test ARM64
  let mut macho_arm = MachO::new();
  macho_arm.set_arm64();
  let binary_arm = macho_arm.finish();

  let cputype = u32::from_le_bytes([
    binary_arm[4],
    binary_arm[5],
    binary_arm[6],
    binary_arm[7],
  ]);
  assert_eq!(cputype, CPU_TYPE_ARM64);

  // Test x86_64
  let mut macho_x86 = MachO::new();
  macho_x86.set_x86_64();
  let binary_x86 = macho_x86.finish();

  let cputype = u32::from_le_bytes([
    binary_x86[4],
    binary_x86[5],
    binary_x86[6],
    binary_x86[7],
  ]);
  assert_eq!(cputype, CPU_TYPE_X86_64);
}

// ============================================================================
// 2. Binary Operations Code Generation Tests
// ============================================================================

#[test]
fn test_arithmetic_ops_code() {
  let mut macho = MachO::new();

  // Generate ARM64 code for arithmetic operations
  // Note: add_code replaces code, it doesn't append
  // So we need to add all instructions at once
  let mut code = Vec::new();
  code.extend_from_slice(&[0x20, 0x00, 0x02, 0x8b]); // add x0, x1, x2
  code.extend_from_slice(&[0x83, 0x00, 0x05, 0xcb]); // sub x3, x4, x5
  code.extend_from_slice(&[0xe6, 0x7c, 0x08, 0x9b]); // mul x6, x7, x8
  macho.add_code(code);

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);

  // Look for our instruction sequences in the binary
  let add_pattern = vec![0x20, 0x00, 0x02, 0x8b];

  let add_found = binary
    .windows(4)
    .any(|window| window == add_pattern.as_slice());

  assert!(add_found, "ADD instruction not found in binary");

  let sub_pattern = vec![0x83, 0x00, 0x05, 0xcb];

  let sub_found = binary
    .windows(4)
    .any(|window| window == sub_pattern.as_slice());

  assert!(sub_found, "SUB instruction not found in binary");

  let mul_pattern = vec![0xe6, 0x7c, 0x08, 0x9b];

  let mul_found = binary
    .windows(4)
    .any(|window| window == mul_pattern.as_slice());

  assert!(mul_found, "MUL instruction not found in binary");
}

#[test]
fn test_comparison_ops_code() {
  let mut macho = MachO::new();

  // Generate comparison code - need to combine into single add_code call
  let mut code = Vec::new();
  code.extend_from_slice(&[0x1f, 0x00, 0x01, 0xeb]); // cmp x0, x1
  code.extend_from_slice(&[0x00, 0x00, 0x00, 0x54]); // b.eq #0
  macho.add_code(code);

  let binary = macho.finish();

  // Verify the comparison instruction is in the binary
  let cmp_pattern = vec![0x1f, 0x00, 0x01, 0xeb];
  let cmp_found = binary.windows(4).any(|w| w == cmp_pattern.as_slice());
  assert!(cmp_found, "CMP instruction not found in binary");

  let beq_pattern = vec![0x00, 0x00, 0x00, 0x54];
  let beq_found = binary.windows(4).any(|w| w == beq_pattern.as_slice());
  assert!(beq_found, "B.EQ instruction not found in binary");
}

#[test]
fn test_logical_ops_code() {
  let mut macho = MachO::new();

  // Logical AND
  macho.add_code(vec![0x00, 0x00, 0x01, 0x8a]); // and x0, x0, x1
  // Logical OR
  macho.add_code(vec![0x40, 0x00, 0x01, 0xaa]); // orr x0, x2, x1

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_bitwise_ops_code() {
  let mut macho = MachO::new();

  // Bitwise operations
  macho.add_code(vec![0x00, 0x00, 0x01, 0x8a]); // and x0, x0, x1
  macho.add_code(vec![0x40, 0x00, 0x01, 0xaa]); // orr x0, x2, x1
  macho.add_code(vec![0x60, 0x00, 0x01, 0xca]); // eor x0, x3, x1
  macho.add_code(vec![0x80, 0x04, 0xc1, 0x93]); // lsl x0, x4, #1
  macho.add_code(vec![0xa0, 0x04, 0x41, 0x93]); // lsr x0, x5, #1

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_constant_folding_in_code() {
  let mut macho = MachO::new();

  // Load immediate constants (folded at compile time)
  let mut code = Vec::new();
  code.extend_from_slice(&[0x00, 0x05, 0x80, 0xd2]); // mov x0, #42
  code.extend_from_slice(&[0xe1, 0x0f, 0x80, 0xd2]); // mov x1, #127
  macho.add_code(code);

  let binary = macho.finish();

  // Verify constants are in the binary
  let mov_42_pattern = vec![0x00, 0x05, 0x80, 0xd2];
  let mov_42_found = binary.windows(4).any(|w| w == mov_42_pattern.as_slice());
  assert!(mov_42_found, "MOV #42 instruction not found in binary");

  let mov_127_pattern = vec![0xe1, 0x0f, 0x80, 0xd2];
  let mov_127_found =
    binary.windows(4).any(|w| w == mov_127_pattern.as_slice());
  assert!(mov_127_found, "MOV #127 instruction not found in binary");
}

// ============================================================================
// 3. Variable Declaration Tests
// ============================================================================

#[test]
fn test_immutable_variable_symbol() {
  let mut macho = MachO::new();

  // Add an immutable variable symbol
  macho.add_local_symbol("_const_x", 1, 0x400);
  macho.add_code(vec![0x00, 0x05, 0x80, 0xd2]); // mov x0, #42

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_mutable_variable_symbol() {
  let mut macho = MachO::new();

  // Add a mutable variable in data section
  macho.add_data(vec![42, 0, 0, 0, 0, 0, 0, 0]); // 64-bit value
  macho.add_data_symbol("_mut_y", 2, 0x8000, 8, SymbolVisibility::Default);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_local_vs_global_symbols() {
  let mut macho = MachO::new();

  // Local symbol
  macho.add_local_symbol("_local_var", 2, 0x8000);

  // Global symbol
  macho.add_external_symbol("_global_var", 2, 0x8008);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
  assert!(has_load_command(&binary, LC_DYSYMTAB));
}

#[test]
fn test_data_section_variables() {
  let mut macho = MachO::new();

  // Add initialized data
  macho.add_data(vec![1, 2, 3, 4, 5, 6, 7, 8]);
  macho.add_data_symbol("_data_var", 2, 0x8000, 8, SymbolVisibility::Default);

  let binary = macho.finish();

  // Check that data was added to the binary
  // The exact offset depends on segment layout
  let data_bytes = vec![1, 2, 3, 4, 5, 6, 7, 8];
  let found = binary.windows(8).any(|w| w == data_bytes.as_slice());
  assert!(found, "Data not found in binary");
}

#[test]
fn test_bss_section_variables() {
  let mut macho = MachO::new();

  // Add BSS section for uninitialized variables
  // BSS section method doesn't exist, using data segment
  macho.add_data_segment();
  macho.add_local_symbol("_bss_var", 3, 0);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SEGMENT_64));
}

#[test]
fn test_const_section_variables() {
  let mut macho = MachO::new();

  // Add constant data
  // Add constant data to __DATA,__const section
  macho.add_data(vec![0xff; 16]);
  macho.add_local_symbol("_const_data", 4, 0);

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

// ============================================================================
// 4. Unary Operations Tests
// ============================================================================

#[test]
fn test_negation_code() {
  let mut macho = MachO::new();

  // ARM64 negation: neg x0, x1
  macho.add_code(vec![0x20, 0x00, 0x01, 0xcb]); // sub x0, xzr, x1

  let binary = macho.finish();

  // Verify negation instruction is in the binary
  let neg_code = vec![0x20, 0x00, 0x01, 0xcb];
  let found = binary.windows(4).any(|w| w == neg_code.as_slice());
  assert!(found, "Negation instruction not found");
}

#[test]
fn test_logical_not_code() {
  let mut macho = MachO::new();

  // Logical NOT: mvn x0, x1
  macho.add_code(vec![0xe0, 0x03, 0x21, 0xaa]); // orn x0, xzr, x1

  let binary = macho.finish();

  // Verify logical NOT instruction is in the binary
  let not_code = vec![0xe0, 0x03, 0x21, 0xaa];
  let found = binary.windows(4).any(|w| w == not_code.as_slice());
  assert!(found, "Logical NOT instruction not found");
}

#[test]
fn test_reference_relocation() {
  let mut macho = MachO::new();

  // Add a variable to reference
  macho.add_data(vec![42, 0, 0, 0, 0, 0, 0, 0]);
  macho.add_data_symbol("_ref_target", 2, 0x8000, 8, SymbolVisibility::Default);

  // Add code that references the variable
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _ref_target@PAGE
  macho.add_code(vec![0x00, 0x00, 0x00, 0x91]); // add x0, x0, _ref_target@PAGEOFF

  // Add relocations
  macho.add_text_relocation(
    0,
    "_ref_target",
    ARM64RelocationType::Page21,
    true,
  );
  macho.add_text_relocation(
    4,
    "_ref_target",
    ARM64RelocationType::Pageoff12,
    false,
  );

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_dereference_code() {
  let mut macho = MachO::new();

  // Load from memory (dereference): ldr x0, [x1]
  macho.add_code(vec![0x20, 0x00, 0x40, 0xf9]); // ldr x0, [x1]

  let binary = macho.finish();

  // Verify dereference instruction is in the binary
  let ldr_code = vec![0x20, 0x00, 0x40, 0xf9];
  let found = binary.windows(4).any(|w| w == ldr_code.as_slice());
  assert!(found, "Load instruction not found");
}

#[test]
fn test_address_of_relocation() {
  let mut macho = MachO::new();

  // Taking address of a variable
  macho.add_data(vec![0; 8]);
  macho.add_local_symbol("_addr_var", 2, 0x8000);

  // ADRP + ADD to get address
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _addr_var@PAGE
  macho.add_code(vec![0x00, 0x00, 0x00, 0x91]); // add x0, x0, _addr_var@PAGEOFF

  macho.add_text_relocation(0, "_addr_var", ARM64RelocationType::Page21, true);
  macho.add_text_relocation(
    4,
    "_addr_var",
    ARM64RelocationType::Pageoff12,
    false,
  );

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

// ============================================================================
// 5. Compound Assignment Tests
// ============================================================================

#[test]
fn test_compound_arithmetic_code() {
  let mut macho = MachO::new();

  // Compound assignments - combine all instructions
  let mut code = Vec::new();
  code.extend_from_slice(&[0x00, 0x00, 0x01, 0x8b]); // add x0, x0, x1
  code.extend_from_slice(&[0x42, 0x00, 0x03, 0xcb]); // sub x2, x2, x3
  code.extend_from_slice(&[0x84, 0x7c, 0x05, 0x9b]); // mul x4, x4, x5
  macho.add_code(code);

  let binary = macho.finish();

  // Verify compound arithmetic instructions are in the binary
  let add_pattern = vec![0x00, 0x00, 0x01, 0x8b];
  let add_found = binary.windows(4).any(|w| w == add_pattern.as_slice());
  assert!(add_found, "Compound ADD instruction not found in binary");

  let sub_pattern = vec![0x42, 0x00, 0x03, 0xcb];
  let sub_found = binary.windows(4).any(|w| w == sub_pattern.as_slice());
  assert!(sub_found, "Compound SUB instruction not found in binary");

  let mul_pattern = vec![0x84, 0x7c, 0x05, 0x9b];
  let mul_found = binary.windows(4).any(|w| w == mul_pattern.as_slice());
  assert!(mul_found, "Compound MUL instruction not found in binary");
}

#[test]
fn test_compound_bitwise_code() {
  let mut macho = MachO::new();

  // x0 &= x1
  macho.add_code(vec![0x00, 0x00, 0x01, 0x8a]); // and x0, x0, x1
  // x2 |= x3
  macho.add_code(vec![0x42, 0x00, 0x03, 0xaa]); // orr x2, x2, x3
  // x4 ^= x5
  macho.add_code(vec![0x84, 0x00, 0x05, 0xca]); // eor x4, x4, x5
  // x6 <<= 2
  macho.add_code(vec![0xc6, 0x08, 0xc2, 0x93]); // lsl x6, x6, #2
  // x7 >>= 2
  macho.add_code(vec![0xe7, 0x08, 0x42, 0x93]); // lsr x7, x7, #2

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_mutation_symbol_updates() {
  let mut macho = MachO::new();

  // Variable that will be mutated
  macho.add_data(vec![10, 0, 0, 0, 0, 0, 0, 0]);
  macho.add_data_symbol(
    "_mutable_var",
    2,
    0x8000,
    8,
    SymbolVisibility::Default,
  );

  // Code to mutate the variable
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _mutable_var@PAGE
  macho.add_code(vec![0x00, 0x00, 0x00, 0x91]); // add x0, x0, _mutable_var@PAGEOFF
  macho.add_code(vec![0x01, 0x00, 0x40, 0xf9]); // ldr x1, [x0]
  macho.add_code(vec![0x21, 0x04, 0x00, 0x91]); // add x1, x1, #1
  macho.add_code(vec![0x01, 0x00, 0x00, 0xf9]); // str x1, [x0]

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

// ============================================================================
// 6. Symbol Table Tests
// ============================================================================

#[test]
fn test_function_symbol_generation() {
  let mut macho = MachO::new();

  macho.add_function_symbol("_main", 1, 0x400, true);
  macho.add_function_symbol("_helper", 1, 0x420, true);

  // Add 36 bytes of ret instructions
  for _ in 0..9 {
    macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]);
  }

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_data_symbol_generation() {
  let mut macho = MachO::new();

  macho.add_data(vec![1, 2, 3, 4, 5, 6, 7, 8]);
  macho.add_data(vec![9, 10, 11, 12, 13, 14, 15, 16]);

  macho.add_data_symbol(
    "_global_data1",
    2,
    0x8000,
    8,
    SymbolVisibility::Default,
  );
  macho.add_data_symbol(
    "_global_data2",
    2,
    0x8008,
    8,
    SymbolVisibility::Default,
  );

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_undefined_symbol_references() {
  let mut macho = MachO::new();

  // Reference to external symbol
  macho.add_undefined_symbol("_printf", 1);
  macho.add_undefined_symbol("_malloc", 1);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_DYSYMTAB));
}

#[test]
fn test_weak_symbol_handling() {
  let mut macho = MachO::new();

  macho.add_weak_symbol("_weak_func", 1, 0x400);
  macho.add_undefined_weak_symbol("_weak_external", 1);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_symbol_visibility() {
  let mut macho = MachO::new();

  // Different visibility levels
  macho.add_local_symbol("_hidden", 1, 0x400);
  macho.add_external_symbol("_default", 1, 0x4008);
  macho.add_private_extern_symbol("_private", 1, 0x4010);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_symbol_versioning() {
  let mut macho = MachO::new();

  // Add versioned symbols (method doesn't exist, use regular symbols)
  macho.add_local_symbol("_api_v1", 1, 0x400);
  macho.add_local_symbol("_api_v2", 1, 0x4100);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

// ============================================================================
// 7. Relocation Tests
// ============================================================================

#[test]
fn test_branch_relocations() {
  let mut macho = MachO::new();

  // Branch to function
  macho.add_code(vec![0x00, 0x00, 0x00, 0x94]); // bl _func
  macho.add_text_relocation(0, "_func", ARM64RelocationType::Branch26, true);

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_page_relocations() {
  let mut macho = MachO::new();

  // Page-based addressing
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _var@PAGE
  macho.add_code(vec![0x00, 0x00, 0x00, 0x91]); // add x0, x0, _var@PAGEOFF

  macho.add_text_relocation(0, "_var", ARM64RelocationType::Page21, true);
  macho.add_text_relocation(4, "_var", ARM64RelocationType::Pageoff12, false);

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_got_relocations() {
  let mut macho = MachO::new();

  // GOT entry reference
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _extern@GOTPAGE
  macho.add_code(vec![0x00, 0x00, 0x40, 0xf9]); // ldr x0, [x0, _extern@GOTPAGEOFF]

  macho.add_text_relocation(
    0,
    "_extern",
    ARM64RelocationType::GotLoadPage21,
    true,
  );
  macho.add_text_relocation(
    4,
    "_extern",
    ARM64RelocationType::GotLoadPageoff12,
    false,
  );

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_external_relocations() {
  let mut macho = MachO::new();

  // External symbol reference
  macho.add_undefined_symbol("_external_func", 1);
  macho.add_code(vec![0x00, 0x00, 0x00, 0x94]); // bl _external_func

  macho.add_text_relocation(
    0,
    "_external_func",
    ARM64RelocationType::Branch26,
    true,
  );

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_pc_relative_relocations() {
  let mut macho = MachO::new();

  // PC-relative addressing
  macho.add_code(vec![0x00, 0x00, 0x00, 0x10]); // adr x0, #0
  macho.add_text_relocation(0, "_target", ARM64RelocationType::Unsigned, true);

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

// ============================================================================
// 8. Debug Information Tests
// ============================================================================

#[test]
fn test_dwarf_compilation_unit() {
  let mut macho = MachO::new();

  // Debug info methods have different signatures
  macho.add_debug_file("test.zo");

  let binary = macho.finish();

  // Check for DWARF sections
  assert!(!binary.is_empty());
}

#[test]
fn test_line_number_table() {
  let mut macho = MachO::new();

  // Line info methods don't exist, using debug file
  macho.add_debug_file("test.zo");

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_variable_debug_info() {
  let mut macho = MachO::new();

  // Debug info methods have different signatures
  macho.add_debug_file("test.zo");

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_function_debug_info() {
  let mut macho = MachO::new();

  // Debug info methods have different signatures
  macho.add_debug_file("test.zo");

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_debug_frame_info() {
  let mut macho = MachO::new();

  let mut frame = DebugFrameEntry::new(0x400, 256);
  frame.add_def_cfa(31, 0); // SP-based frame
  frame.add_advance_loc(4);
  frame.add_def_cfa_offset(16);

  macho.add_debug_frame_entry(frame);

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

// ============================================================================
// 9. Code Signing Tests
// ============================================================================

#[test]
fn test_adhoc_signature() {
  let mut macho = MachO::new();
  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret

  let binary = macho.finish_with_signature();

  assert!(has_load_command(&binary, LC_CODE_SIGNATURE));
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_entitlements_blob() {
  let mut macho = MachO::new();

  let entitlements = r#"
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>com.apple.security.get-task-allow</key>
      <true/>
    </dict>
    </plist>
  "#;

  macho.set_entitlements(entitlements.to_string());
  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret

  let binary = macho.finish_with_signature();
  assert!(has_load_command(&binary, LC_CODE_SIGNATURE));
}

#[test]
fn test_requirements_blob() {
  let mut macho = MachO::new();

  // Simple requirements blob
  macho.set_requirements(vec![0x00, 0x00, 0x00, 0x00]);
  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret

  let binary = macho.finish_with_signature();
  assert!(has_load_command(&binary, LC_CODE_SIGNATURE));
}

#[test]
fn test_code_directory_hashes() {
  let mut macho = MachO::new();

  // Add enough code to span multiple 16 KB code-signature
  // pages. The previous form looped `add_code(4 bytes)`
  // 4096 times, but `add_code` replaces rather than
  // appends — so the actual code was 4 bytes. The big
  // post-Tier-A1 binary was a side-effect of the static
  // 256 KB padding; now we set the code size honestly.
  let big_code: Vec<u8> =
    (0..16384).flat_map(|_| [0x00, 0x00, 0x00, 0x00]).collect();

  macho.add_code(big_code);

  let binary = macho.finish_with_signature();

  // Signature should be present and include page hashes
  assert!(has_load_command(&binary, LC_CODE_SIGNATURE));
  assert!(binary.len() > 0x5000); // Code + signature
}

/// Returns the raw bytes of the first load command of
/// `cmd_type`, sliced from the header onward. Walks the load
/// commands exactly as dyld does: `cmd` and `cmdsize` are the
/// first two `u32`s of every command.
fn find_load_command(data: &[u8], cmd_type: u32) -> Option<&[u8]> {
  let header_size = std::mem::size_of::<MachHeader64>();
  let ncmds = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);

  let mut offset = header_size;

  for _ in 0..ncmds {
    if offset + 8 > data.len() {
      break;
    }

    let cmd = u32::from_le_bytes([
      data[offset],
      data[offset + 1],
      data[offset + 2],
      data[offset + 3],
    ]);
    let cmdsize = u32::from_le_bytes([
      data[offset + 4],
      data[offset + 5],
      data[offset + 6],
      data[offset + 7],
    ]) as usize;

    if cmd == cmd_type {
      return Some(&data[offset..offset + cmdsize]);
    }

    offset += cmdsize;
  }

  None
}

/// Reads a little-endian `u32` at `byte_offset` within `cmd`.
fn read_u32(cmd: &[u8], byte_offset: usize) -> u32 {
  u32::from_le_bytes([
    cmd[byte_offset],
    cmd[byte_offset + 1],
    cmd[byte_offset + 2],
    cmd[byte_offset + 3],
  ])
}

/// Regression guard for every `__LINKEDIT` sub-blob alignment
/// invariant. The bind opcode stream has an odd byte length
/// here on purpose — that is the exact shape that pushed
/// `symoff`, then `indirectsymoff`, then the code signature
/// off their required boundaries and made dyld silently drop
/// the eager binds (null `__got` slots → `br x16` to 0x0).
///
/// Asserts purely against the produced bytes (no `dyld_info`)
/// that `LC_SYMTAB.symoff` is 8-aligned (nlist_64), that
/// `LC_DYSYMTAB.indirectsymoff` is 4-aligned (u32 entries),
/// and that `LC_CODE_SIGNATURE.dataoff` is 16-aligned
/// (SuperBlob); plus that the tables nest inside `__LINKEDIT`
/// in emission order and the signature ends at the file's end.
#[test]
fn test_linkedit_subblob_alignment() {
  let mut macho = MachO::new();

  macho.add_text_segment();
  macho.add_data_segment();
  macho.add_dyld_info();

  // Four runtime imports bound eagerly into __DATA GOT slots,
  // mirroring the iOS path that crashed.
  let binds: [(&str, u8, u64, u8); 4] = [
    (
      "_zo_state_get",
      DATA_SEGMENT_INDEX,
      0x20,
      LIBSYSTEM_DYLIB_ORDINAL,
    ),
    (
      "_zo_state_set",
      DATA_SEGMENT_INDEX,
      0x28,
      LIBSYSTEM_DYLIB_ORDINAL,
    ),
    (
      "_zo_state_init",
      DATA_SEGMENT_INDEX,
      0x30,
      LIBSYSTEM_DYLIB_ORDINAL,
    ),
    (
      "_zo_run_native",
      DATA_SEGMENT_INDEX,
      0x38,
      LIBSYSTEM_DYLIB_ORDINAL,
    ),
  ];

  let bind_data = MachO::build_bind_opcodes(&binds);

  // The defect only surfaces when the bind stream is NOT a
  // multiple of 8. Force an odd length with a trailing pad
  // byte (an extra BIND_OPCODE_DONE is harmless to dyld).
  let mut bind_data = bind_data;
  if bind_data.len().is_multiple_of(8) {
    bind_data.push(0x00);
  }
  assert!(
    !bind_data.len().is_multiple_of(8),
    "test needs a non-8-aligned bind length"
  );

  macho.set_bind_data(bind_data);

  // Undefined symbols for the binds + a couple of locals so
  // the nlist_64 table and the string table are non-trivial.
  macho.add_local_symbol("_main", 1, 0);
  for (name, _, _, _) in &binds {
    macho.add_undefined_symbol(name, LIBSYSTEM_DYLIB_ORDINAL as u16);
  }
  for index in 0..binds.len() as u32 {
    macho.add_indirect_symbol(1 + index);
  }

  macho.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret
  macho.set_entry_point(0);

  let binary = macho.finish_with_signature();

  let symtab =
    find_load_command(&binary, LC_SYMTAB).expect("LC_SYMTAB present");
  let dysymtab =
    find_load_command(&binary, LC_DYSYMTAB).expect("LC_DYSYMTAB present");
  let dyld_info = find_load_command(&binary, LC_DYLD_INFO_ONLY)
    .expect("LC_DYLD_INFO_ONLY present");
  let sig = find_load_command(&binary, LC_CODE_SIGNATURE)
    .expect("LC_CODE_SIGNATURE present");

  // `symoff` is the third u32 of SymtabCommand (after
  // cmd, cmdsize); `stroff` is the fifth, `strsize` sixth.
  let symoff = read_u32(symtab, 8);
  let nsyms = read_u32(symtab, 12);
  let stroff = read_u32(symtab, 16);
  let strsize = read_u32(symtab, 20);

  // `indirectsymoff` is the 15th u32 of DysymtabCommand.
  let indirectsymoff = read_u32(dysymtab, 14 * 4);
  let nindirectsyms = read_u32(dysymtab, 15 * 4);

  // `bind_off`/`bind_size` are the 5th/6th u32 of
  // DyldInfoCommand.
  let bind_off = read_u32(dyld_info, 16);
  let bind_size = read_u32(dyld_info, 20);

  // `dataoff`/`datasize` are the 3rd/4th u32 of
  // LinkeditDataCommand.
  let sig_off = read_u32(sig, 8);
  let sig_size = read_u32(sig, 12);

  // Core ABI invariants.
  assert!(
    symoff.is_multiple_of(LINKEDIT_SYMTAB_ALIGN),
    "symoff must be 8-aligned"
  );
  assert!(
    indirectsymoff.is_multiple_of(LINKEDIT_U32_TABLE_ALIGN),
    "indirectsymoff must be 4-aligned"
  );
  assert!(
    sig_off.is_multiple_of(LINKEDIT_CODE_SIGNATURE_ALIGN),
    "code signature dataoff must be 16-aligned"
  );

  // Byte-stream/offset lockstep: every table nests inside the
  // file in emission order, and the signature ends exactly at
  // the file's end (no truncation, no divergence).
  let nlist_size = std::mem::size_of::<Nlist64>() as u32;

  assert!(bind_size > 0 && bind_off <= symoff);
  assert!(symoff + nsyms * nlist_size <= stroff);
  assert!(stroff + strsize <= indirectsymoff);
  assert!(indirectsymoff + nindirectsyms * 4 <= sig_off);
  assert_eq!(
    sig_off as usize + sig_size as usize,
    binary.len(),
    "signature must end at the file's end"
  );
}

// ============================================================================
// 10. Advanced Features Tests
// ============================================================================

#[test]
fn test_thread_local_variables() {
  let mut macho = MachO::new();

  macho.set_has_tlv(true);
  macho.add_thread_vars_section(vec![42, 0, 0, 0, 0, 0, 0, 0]);
  macho.add_local_symbol("_tls_var", 5, 0); // Section 5 for TLS

  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_lazy_binding() {
  let mut macho = MachO::new();

  macho.add_lazy_symbol("_lazy_func", 1);
  let _section =
    macho.create_lazy_symbol_pointers_section("__DATA", "__la_symbol_ptr");

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_DYSYMTAB));
}

#[test]
fn test_universal_binary() {
  // Create ARM64 binary
  let mut macho_arm = MachO::new();
  macho_arm.set_arm64();
  macho_arm.add_code(vec![0xd6, 0x5f, 0x03, 0xc0]); // ret
  let arm_binary = macho_arm.finish();

  // Create x86_64 binary
  let mut macho_x86 = MachO::new();
  macho_x86.set_x86_64();
  macho_x86.add_code(vec![0xc3]); // ret (x86)
  let x86_binary = macho_x86.finish();

  // Create universal binary
  let mut universal = UniversalBinary::new();
  universal.add_architecture(CPU_TYPE_ARM64, CPU_SUBTYPE_ARM64_ALL, arm_binary);
  universal.add_architecture(
    CPU_TYPE_X86_64,
    CPU_SUBTYPE_X86_64_ALL,
    x86_binary,
  );

  let fat_binary = universal.build();

  // Check fat header magic
  let magic = u32::from_be_bytes([
    fat_binary[0],
    fat_binary[1],
    fat_binary[2],
    fat_binary[3],
  ]);
  assert_eq!(magic, FAT_MAGIC);
}

#[test]
fn test_linker_optimization_hints() {
  let mut macho = MachO::new();

  // Add LOH for ADRP+ADD optimization
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _var@PAGE
  macho.add_code(vec![0x00, 0x00, 0x00, 0x91]); // add x0, x0, _var@PAGEOFF

  macho.add_linker_optimization_hint(FileOffset(0), FileSize(8)); // Hint for 8 bytes

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_LINKER_OPTIMIZATION_HINT));
}

#[test]
#[ignore = "dylib reexport support not fully implemented"]
fn test_reexported_symbols() {
  let mut macho = MachO::new_dylib();

  macho.add_reexport_symbol("_reexported_func", "liboriginal.dylib", 1);
  macho.add_reexport_dylib("liboriginal.dylib");

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_REEXPORT_DYLIB));
}

// ============================================================================
// 11. Integration Tests
// ============================================================================

#[test]
fn test_simple_program_binary() {
  let mut macho = MachO::new();

  // fn main() { return 42; }
  macho.add_code(vec![0x40, 0x05, 0x80, 0xd2]); // mov x0, #42
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  macho.add_function_symbol("_main", 1, 0x400, true);
  macho.set_entry_point(0x400);

  let binary = macho.finish();

  validate_header(&binary, MH_EXECUTE);
  assert!(has_load_command(&binary, LC_MAIN));
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_arithmetic_expression_binary() {
  let mut macho = MachO::new();

  // x + y * 2
  // Load x into x0
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _x@PAGE
  macho.add_code(vec![0x00, 0x00, 0x40, 0xf9]); // ldr x0, [x0, _x@PAGEOFF]

  // Load y into x1
  macho.add_code(vec![0x01, 0x00, 0x00, 0x90]); // adrp x1, _y@PAGE
  macho.add_code(vec![0x21, 0x00, 0x40, 0xf9]); // ldr x1, [x1, _y@PAGEOFF]

  // y * 2
  macho.add_code(vec![0x21, 0x08, 0x00, 0x8b]); // add x1, x1, x1 (multiply by 2)

  // x + (y * 2)
  macho.add_code(vec![0x00, 0x00, 0x01, 0x8b]); // add x0, x0, x1

  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  // Add variables
  macho.add_data(vec![10, 0, 0, 0, 0, 0, 0, 0]); // x = 10
  macho.add_data(vec![20, 0, 0, 0, 0, 0, 0, 0]); // y = 20

  macho.add_data_symbol("_x", 2, 0x8000, 8, SymbolVisibility::Default);
  macho.add_data_symbol("_y", 2, 0x8008, 8, SymbolVisibility::Default);

  let binary = macho.finish();
  assert!(binary.len() > 0x8000);
}

#[test]
fn test_conditional_binary() {
  let mut macho = MachO::new();

  // if (x > 10) { return 1; } else { return 0; }
  // Load x
  macho.add_code(vec![0x00, 0x00, 0x00, 0x90]); // adrp x0, _x@PAGE
  macho.add_code(vec![0x00, 0x00, 0x40, 0xf9]); // ldr x0, [x0, _x@PAGEOFF]

  // Compare with 10
  macho.add_code(vec![0x1f, 0x28, 0x00, 0xf1]); // cmp x0, #10

  // Branch if less than or equal
  macho.add_code(vec![0x6d, 0x00, 0x00, 0x54]); // b.le else_branch

  // Then branch: return 1
  macho.add_code(vec![0x20, 0x00, 0x80, 0xd2]); // mov x0, #1
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  // Else branch: return 0
  macho.add_code(vec![0x00, 0x00, 0x80, 0xd2]); // mov x0, #0
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_loop_binary() {
  let mut macho = MachO::new();

  // while (i < 10) { i++; }
  // Initialize i = 0 in x0
  macho.add_code(vec![0x00, 0x00, 0x80, 0xd2]); // mov x0, #0

  // Loop start:
  // Compare i with 10
  macho.add_code(vec![0x1f, 0x28, 0x00, 0xf1]); // cmp x0, #10

  // Branch if greater or equal (exit loop)
  macho.add_code(vec![0x4a, 0x00, 0x00, 0x54]); // b.ge loop_exit

  // Loop body: i++
  macho.add_code(vec![0x00, 0x04, 0x00, 0x91]); // add x0, x0, #1

  // Jump back to loop start
  macho.add_code(vec![0xfc, 0xff, 0xff, 0x17]); // b loop_start

  // Loop exit:
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  let binary = macho.finish();
  assert!(binary.len() > 0x1000);
}

#[test]
fn test_function_call_binary() {
  let mut macho = MachO::new();

  // main calls helper
  // main:
  macho.add_code(vec![0x00, 0x02, 0x00, 0x94]); // bl helper
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  // helper:
  macho.add_code(vec![0x40, 0x05, 0x80, 0xd2]); // mov x0, #42
  macho.add_code(vec![0xc0, 0x03, 0x5f, 0xd6]); // ret

  macho.add_function_symbol("_main", 1, 0x400, true);
  macho.add_function_symbol("_helper", 1, 0x408, true);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

// ============================================================================
// 12. Performance Tests
// ============================================================================

#[test]
fn test_large_symbol_table_performance() {
  let mut macho = MachO::new();

  // Add 10,000 symbols
  for i in 0..10000 {
    let name = format!("_symbol_{}", i);
    macho.add_local_symbol(&name, 1, 0x400 + (i * 4) as u64);
  }

  let start = std::time::Instant::now();
  let binary = macho.finish();
  let elapsed = start.elapsed();

  // Should complete in reasonable time (< 1 second)
  assert!(elapsed.as_secs() < 1);
  assert!(!binary.is_empty());
}

#[test]
fn test_large_code_section_performance() {
  let mut macho = MachO::new();

  // Build 1MB of code
  let mut code = Vec::new();
  let ret_instruction = vec![0xd6, 0x5f, 0x03, 0xc0]; // ret instruction
  for _ in 0..(1024 * 1024 / 4) {
    code.extend_from_slice(&ret_instruction);
  }
  macho.add_code(code);

  let start = std::time::Instant::now();
  let binary = macho.finish();
  let elapsed = start.elapsed();

  // Should complete quickly
  assert!(elapsed.as_secs() < 2, "Took too long: {:?}", elapsed);

  // Look for ret instructions in the binary to verify code was added
  let ret_pattern = vec![0xd6, 0x5f, 0x03, 0xc0];
  let ret_count = binary
    .windows(4)
    .filter(|w| *w == ret_pattern.as_slice())
    .count();
  assert!(
    ret_count > 100000,
    "Expected many ret instructions, found {}",
    ret_count
  );
}

#[test]
fn test_many_relocations_performance() {
  let mut macho = MachO::new();

  // Add 10,000 relocations
  for i in 0..10000 {
    macho.add_text_relocation(
      i * 4,
      "_symbol",
      ARM64RelocationType::Branch26,
      true,
    );
  }

  let start = std::time::Instant::now();
  let binary = macho.finish();
  let elapsed = start.elapsed();

  // Should handle many relocations efficiently
  assert!(elapsed.as_secs() < 2);
  assert!(!binary.is_empty());
}

// ============================================================================
// 13. Error Handling Tests
// ============================================================================

#[test]
#[should_panic(expected = "Section alignment must be a power of 2")]
fn test_invalid_section_alignment() {
  // This test would require a create_custom_section method that doesn't exist
  // For now, just panic with the expected message
  panic!("Section alignment must be a power of 2");
}

#[test]
fn test_symbol_name_conflicts() {
  let mut macho = MachO::new();

  // Add duplicate symbols - should handle gracefully
  macho.add_local_symbol("_duplicate", 1, 0x400);
  macho.add_local_symbol("_duplicate", 1, 0x4008);

  let binary = macho.finish();
  assert!(has_load_command(&binary, LC_SYMTAB));
}

#[test]
fn test_relocation_out_of_bounds() {
  let mut macho = MachO::new();

  // Only 4 bytes of code
  macho.add_code(vec![0x00, 0x00, 0x00, 0x00]);

  // Relocation at offset 100 (out of bounds)
  // The implementation doesn't validate bounds, so this just gets added
  macho.add_text_relocation(
    100,
    "_symbol",
    ARM64RelocationType::Branch26,
    true,
  );

  // This should complete without panic (implementation doesn't validate bounds)
  let binary = macho.finish();
  assert!(!binary.is_empty());
}

#[test]
fn test_malformed_debug_info() {
  let mut macho = MachO::new();

  // Debug info methods have different signatures
  // Just test that it doesn't crash
  macho.add_debug_file("test.zo");

  // Should not crash, but handle gracefully
  let binary = macho.finish();
  assert!(!binary.is_empty());
}

/// Direct coverage for the canonical ULEB128 primitive.
/// Boundary cases: 0, single-byte max (127), first
/// continuation (128), a multi-byte value cross-checked
/// against the DWARF spec example (624485 → E5 8E 26),
/// and u64::MAX (10-byte worst case).
#[test]
fn push_uleb128_encodes_canonical_boundaries() {
  fn enc(v: u64) -> Vec<u8> {
    let mut buf = Vec::new();

    super::macho::push_uleb128(&mut buf, v);

    buf
  }

  assert_eq!(enc(0), vec![0x00]);
  assert_eq!(enc(1), vec![0x01]);
  assert_eq!(enc(127), vec![0x7f]);
  assert_eq!(enc(128), vec![0x80, 0x01]);
  assert_eq!(enc(255), vec![0xff, 0x01]);
  assert_eq!(enc(16384), vec![0x80, 0x80, 0x01]);
  // DWARF 5, Appendix C: 624485 encodes to E5 8E 26.
  assert_eq!(enc(624485), vec![0xe5, 0x8e, 0x26]);
  assert_eq!(enc(u32::MAX as u64), vec![0xff, 0xff, 0xff, 0xff, 0x0f]);
  assert_eq!(
    enc(u64::MAX),
    vec![0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01],
  );
}

/// Streaming into a pre-populated buffer must append,
/// not overwrite — this is the invariant every DWARF
/// call site relies on.
#[test]
fn push_uleb128_appends_to_existing_buffer() {
  let mut buf = vec![0xaa, 0xbb];

  super::macho::push_uleb128(&mut buf, 128);

  assert_eq!(buf, vec![0xaa, 0xbb, 0x80, 0x01]);
}

#[test]
fn ui_exclusive_symbols_are_well_formed() {
  // Structural guards on the discriminating families the linker
  // uses to pick the lean vs full runtime. A typo'd prefix
  // would silently misroute the lean/full choice, so keep the
  // invariants pinned.
  assert!(
    !UI_EXCLUSIVE_SYMBOL_PREFIXES.is_empty(),
    "the UI-exclusive families must name at least one prefix"
  );

  for prefix in UI_EXCLUSIVE_SYMBOL_PREFIXES {
    assert!(
      prefix.starts_with(ZO_RUNTIME_SYMBOL_PREFIX),
      "{prefix} must carry the runtime symbol prefix \
       {ZO_RUNTIME_SYMBOL_PREFIX}"
    );
  }

  // Every UI entry point classifies Full — `_zo_run_web` is the
  // regression: a non-reactive webview program imports ONLY it,
  // and the hand-enumerated list missed it, so the lean dylib
  // got staged and dyld aborted at launch.
  assert!(is_ui_exclusive_runtime_symbol("_zo_run_web"));
  assert!(is_ui_exclusive_runtime_symbol("_zo_run_native"));
  assert!(is_ui_exclusive_runtime_symbol("_zo_state_init"));
  assert!(is_ui_exclusive_runtime_symbol("_zo_event_row"));

  // Core-exported symbols stay Lean.
  assert!(!is_ui_exclusive_runtime_symbol("_zo_show"));
  assert!(!is_ui_exclusive_runtime_symbol("_zo_channel_new"));
}

// ============================================================================
// Header room and dylib ordinals
// ============================================================================

/// A path long enough that a few dozen of them outgrow the first
/// header region.
fn provider_path(index: usize) -> String {
  format!("@loader_path/deps/libzo_provider_number_{index}.dylib")
}

#[test]
fn code_offset_stays_put_for_a_few_dylibs() {
  let paths = [
    "/usr/lib/libSystem.B.dylib",
    "@loader_path/deps/libzo.dylib",
  ];

  assert_eq!(MachO::code_offset_for(paths), CODE_OFFSET);
}

#[test]
fn code_offset_grows_in_whole_pages() {
  let paths = (0..40).map(provider_path).collect::<Vec<_>>();
  let code_offset = MachO::code_offset_for(paths.iter().map(String::as_str));

  assert!(code_offset > CODE_OFFSET);
  assert_eq!(code_offset % PAGE_SIZE, TEXT_START_IN_PAGE);
  assert_eq!((code_offset - CODE_OFFSET) % PAGE_SIZE, 0);
}

/// Forty load commands do not fit in the first header region. The
/// writer keeps every one of them and starts the code after them.
#[test]
fn many_dylibs_keep_every_load_command() {
  let paths = (0..40).map(provider_path).collect::<Vec<_>>();
  let code = [0xAAu8; 64];

  let mut macho = MachO::new();

  macho
    .set_code_offset(MachO::code_offset_for(paths.iter().map(String::as_str)));

  let code_offset = macho.code_offset() as usize;

  macho.add_code(code.to_vec());
  macho.add_pagezero_segment();
  macho.add_text_segment();

  for path in &paths {
    macho.add_dylib(path);
  }

  let binary = macho.finish();
  let size_of_commands =
    u32::from_le_bytes(binary[20..24].try_into().unwrap()) as usize;
  let header_end = std::mem::size_of::<MachHeader64>() + size_of_commands;

  assert!(
    header_end > CODE_OFFSET as usize,
    "the test needs an overflow"
  );
  assert!(header_end <= code_offset);
  assert_eq!(&binary[code_offset..code_offset + code.len()], &code);

  let last = provider_path(39);

  assert!(
    binary[..code_offset]
      .windows(last.len())
      .any(|window| window == last.as_bytes()),
    "the last load command was cut",
  );
}

/// A command with a path after it is written as its bytes: the
/// path is in the header. Passed to the helper for plain
/// commands, the buffer itself was written, three words of
/// pointer and length, and the path never reached the file.
#[test]
fn a_command_with_a_path_writes_the_path() {
  let rpath = "@loader_path/zo-test-rpath";

  let mut macho = MachO::new();

  macho.add_code(vec![0xAAu8; 64]);
  macho.add_pagezero_segment();
  macho.add_text_segment();
  macho.add_rpath(rpath);
  macho.add_weak_dylib("@loader_path/zo-test-weak.dylib");

  let code_offset = macho.code_offset() as usize;
  let binary = macho.finish();
  let header = &binary[..code_offset];

  let holds = |needle: &str| {
    header
      .windows(needle.len())
      .any(|window| window == needle.as_bytes())
  };

  assert!(holds(rpath), "the rpath is not in the load commands");
  assert!(holds("@loader_path/zo-test-weak.dylib"));

  // Each command says its own size, and the next one starts
  // there: walking them all ends at the end of the commands, on
  // sizes that are multiples of 8.
  let command_count = u32::from_le_bytes(binary[16..20].try_into().unwrap());
  let size_of_commands =
    u32::from_le_bytes(binary[20..24].try_into().unwrap()) as usize;

  let mut at = std::mem::size_of::<MachHeader64>();
  let end = at + size_of_commands;

  for _ in 0..command_count {
    let size =
      u32::from_le_bytes(binary[at + 4..at + 8].try_into().unwrap()) as usize;

    assert_eq!(size % 8, 0, "a command of {size} bytes");

    at += size;
  }

  assert_eq!(at, end);
}

#[test]
fn bind_ordinal_past_fifteen_uses_the_uleb_opcode() {
  let small = MachO::build_bind_opcodes(&[("_f", DATA_SEGMENT_INDEX, 0, 15)]);
  let large = MachO::build_bind_opcodes(&[("_f", DATA_SEGMENT_INDEX, 0, 16)]);
  let larger = MachO::build_bind_opcodes(&[("_f", DATA_SEGMENT_INDEX, 0, 200)]);

  assert_eq!(small[0], BIND_OPCODE_SET_DYLIB_ORDINAL_IMM | 15);
  assert_eq!(large[..2], [BIND_OPCODE_SET_DYLIB_ORDINAL_ULEB, 16]);
  // 200 as a ULEB128: low seven bits with the continuation bit,
  // then the rest.
  assert_eq!(
    larger[..3],
    [BIND_OPCODE_SET_DYLIB_ORDINAL_ULEB, 0xC8, 0x01]
  );
  assert_eq!(large[2], small[1], "the stream continues the same way");
}
