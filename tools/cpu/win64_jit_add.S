# Authored register addition for the AMD64 register JIT and native oracle.
# spec: A64-ISA-9
.text
.globl entry
entry:
    movabs $0x10000000a, %rax
    movabs $17, %rcx
    addq %rcx, %rax
    ret
.section .note.GNU-stack,"",@progbits
