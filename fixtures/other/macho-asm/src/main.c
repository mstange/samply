int asm_add_one(int x);
int asm_double(int x);

int main(int argc, char** argv) {
  return asm_double(asm_add_one(argc));
}
