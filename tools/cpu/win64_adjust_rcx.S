# Authored RCX adjustment for the paired AMD64 compiler probe.
# spec: EXEC-AMD64-20 A64-ISA-10
.text
.globl entry
entry:
    subq $56, %rcx
    addq $56, %rcx
    movl $1, %eax
    ret
.section .note.GNU-stack,"",@progbits
