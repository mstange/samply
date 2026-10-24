int asm_add_one(int x);
int asm_double(int x);

int compute(int x) {
  return asm_double(asm_add_one(x));
}

// No libc: this is the entry point.
void _start(void) {
  compute(1);
  for (;;) {
  }
}
