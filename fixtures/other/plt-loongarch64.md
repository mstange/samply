Small LoongArch64 ELF fixture for PLT stub symbol names.

Generation command (on a LoongArch64 machine):

```sh
gcc -O1 -fno-asynchronous-unwind-tables -Wl,-z,lazy -Wl,-z,max-page-size=0x1000 \
  -o plt-loongarch64 plt-loongarch64.c
```
