# Authored 56-byte stack-pointer adjustment for the paired AMD64 compiler probe.
# spec: EXEC-AMD64-8 A64-ISA-10
.text
.globl entry
entry:
    subq $56, %rsp
    addq $56, %rsp
    movl $56, %eax
    ret
.section .note.GNU-stack,"",@progbits
