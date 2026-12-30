.text
.macro call_export name
.ifdef PE_ENTRY
    call *__imp_\name(%rip)
.else
    call \name
.endif
.endm

.ifndef PE_DLL
.globl hitode_win64_link_entry
hitode_win64_link_entry:
    subq $40, %rsp
    movl $20, %ecx
    call_export hitode_by_name
    movq %rax, 32(%rsp)
    movl $5, %ecx
    call_export hitode_by_ordinal
    addq 32(%rsp), %rax
    movl %eax, %ecx
.ifdef PE_ENTRY
    call_export ExitProcess
.endif
    addq $40, %rsp
    ret
.endif

.ifndef PE_ENTRY
.globl hitode_by_name
hitode_by_name:
    movq .Ldata_pointer(%rip), %rax
    movq (%rax), %rax
    addq %rcx, %rax
    ret

.globl hitode_by_ordinal
hitode_by_ordinal:
    movq %rcx, %rax
    addq $6, %rax
    ret

.ifdef PE_DLL
.section .rdata,"dr"
.else
.section .rodata
.endif
.p2align 3
.Llinked_data:
    .quad 0x1234567000000010
.data
.p2align 3
.Ldata_pointer:
    .quad .Llinked_data
.endif

.ifndef PE_DLL
.ifndef PE_ENTRY
.section .note.GNU-stack,"",@progbits
.endif
.endif
