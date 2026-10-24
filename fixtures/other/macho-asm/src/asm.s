// Assembly functions. The assembler emits line info for this file, but no
// DW_TAG_subprogram entries.
  .text
  .globl _asm_add_one
  .p2align 2
_asm_add_one:
  add w0, w0, #1
  ret

  .globl _asm_double
  .p2align 2
_asm_double:
  add w0, w0, w0
  nop
  ret
