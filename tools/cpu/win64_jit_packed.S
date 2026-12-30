# Authored packed register logic for the AMD64 JIT and native oracle.
# spec: EXEC-AMD64-26
.text
.globl entry
entry:
    movabs $0x100000058, %rax
    # Keep the Microsoft x64 nonvolatile XMM6-XMM15 read-only.
    pxor %xmm15, %xmm0
    xorps %xmm2, %xmm2
    xorpd %xmm12, %xmm3
    pand %xmm15, %xmm1
    andps %xmm1, %xmm4
    andpd %xmm11, %xmm2
    por %xmm8, %xmm0
    orps %xmm0, %xmm5
    orpd %xmm6, %xmm1
    pandn %xmm6, %xmm4
    andnps %xmm2, %xmm3
    andnpd %xmm5, %xmm5
    ret
.section .note.GNU-stack,"",@progbits
