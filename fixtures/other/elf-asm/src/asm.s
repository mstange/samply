# Assembly functions. The assembler emits line info for this file, but no
# DW_TAG_subprogram entries.
  .text
  .globl asm_add_one
  .type asm_add_one, @function
asm_add_one:
  leal 1(%rdi), %eax
  ret
  .size asm_add_one, .-asm_add_one

  .globl asm_double
  .type asm_double, @function
asm_double:
  movl %edi, %eax
  addl %eax, %eax
  ret
  .size asm_double, .-asm_double
