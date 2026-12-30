// Authored AMD64 probe shared by the PE32+ image and the native Linux oracle.
// Check the integer register arguments, caller home area, fifth argument, and result.
.text
.globl hitode_win64_abi_entry
hitode_win64_abi_entry:
    subq $40, %rsp
    movabsq $0x1201020304050607, %rcx
    movabsq $0x2202030405060708, %rdx
    movabsq $0x3203040506070809, %r8
    movabsq $0x420405060708090a, %r9
    movabsq $0x5205060708090a0b, %rax
    movq %rax, 32(%rsp)
    call .Lmix
    addq $40, %rsp
    cmpq .Lexpected(%rip), %rax
    movl $0, %eax
    je .Lexit
    movl $73, %eax
.Lexit:
    ret

.globl hitode_win64_abi_mix
hitode_win64_abi_mix:
.Lmix:
    movl %esp, %r10d
    andl $15, %r10d
    cmpl $8, %r10d
    jne .Lbad_stack
    movq %rcx, 8(%rsp)
    movq 8(%rsp), %rax
    addq %rdx, %rax
    rolq $7, %rax
    xorq %r8, %rax
    subq %r9, %rax
    xorq 40(%rsp), %rax
    ret
.Lbad_stack:
    xorq %rax, %rax
    ret

.Lexpected:
.ifdef ABI_RESULT_MISMATCH
    .quad 0xa378847c74708c83
.else
    .quad 0xa378847c74708c82
.endif

.section .note.GNU-stack,"",@progbits
