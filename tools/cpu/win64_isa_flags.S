# Authored AMD64 probe for flag, shift, string, MXCSR and packed converts.
# spec: EXEC-AMD64-15 EXEC-AMD64-20 EXEC-AMD64-21 EXEC-AMD64-23
.text
.globl entry
entry:
    endbr64
    subq $32, %rsp
    movl $0x1f80, (%rsp)
    ldmxcsr (%rsp)
    stmxcsr 4(%rsp)
    movl $1, %eax
    movl $2, %ecx
    shldl $4, %ecx, %eax
    shrdl $4, %ecx, %eax
    stc
    rcll $1, %eax
    movl %eax, 8(%rsp)
    lahf
    sahf
    pushfq
    popq %rdx
    andl $0xff, %edx
    addl %edx, 8(%rsp)
    leaq 16(%rsp), %rsi
    movl $0x0000002a, 16(%rsp)
    lodsl
    addl 8(%rsp), %eax
    movd %eax, %xmm1
    cvtdq2ps %xmm1, %xmm0
    cvtps2dq %xmm0, %xmm2
    movd %xmm2, %eax
    addl 4(%rsp), %eax
    addq $32, %rsp
    ret
.section .note.GNU-stack,"",@progbits
