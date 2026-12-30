# Authored 136-byte stack-pointer adjustment for the paired AMD64 compiler probe.
# spec: EXEC-AMD64-8 A64-ISA-10
.text
.globl entry
entry:
    subq $136, %rsp
    addq $136, %rsp
    movl $136, %eax
    ret
.section .note.GNU-stack,"",@progbits
