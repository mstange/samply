#!/bin/sh
# Builds an arm64 executable which contains functions written in assembly.
# The assembler emits a line table for src/asm.s, but no DW_TAG_subprogram.
#  - out/mac-oso: no dSYM, the debug map refers to main.o and asm.o.
#  - out/mac-dsym: the same, plus a dSYM made by dsymutil.
set -e
cd "$(dirname "$0")"
for variant in mac-oso mac-dsym; do
  out=out/$variant
  clang -arch arm64 -g -O1 -c src/main.c -o $out/main.o
  clang -arch arm64 -g -c src/asm.s -o $out/asm.o
  clang -arch arm64 $out/main.o $out/asm.o -o $out/main
done
dsymutil out/mac-dsym/main -o out/mac-dsym/main.dSYM
rm out/mac-dsym/main.o out/mac-dsym/asm.o
