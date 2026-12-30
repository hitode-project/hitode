# Authored index arithmetic for the AMD64 register JIT and native oracle.
# spec: EXEC-AMD64-26
.text
.globl entry
entry:
    movabs $0x10000000a, %rax
    movabs $17, %rcx
    leaq (%rax,%rcx,4), %rax
    ret
.section .note.GNU-stack,"",@progbits
