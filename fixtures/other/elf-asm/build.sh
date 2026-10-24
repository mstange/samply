#!/bin/sh
# Builds a freestanding x86_64 Linux executable with debug info, which contains
# functions written in assembly. The assembler emits a line table for src/asm.s,
# but no DW_TAG_subprogram entries. Needs clang and ld.lld.
set -e
cd "$(dirname "$0")"
CLANG=${CLANG:-clang}
$CLANG --target=x86_64-unknown-linux-gnu -g -O1 -ffreestanding -fno-pie -c src/start.c -o out/start.o
$CLANG --target=x86_64-unknown-linux-gnu -g -c src/asm.s -o out/asm.o
$CLANG --target=x86_64-unknown-linux-gnu -fuse-ld=lld -nostdlib -static \
  out/start.o out/asm.o -o out/main
rm out/start.o out/asm.o
