#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>

extern __attribute__((ms_abi)) uint64_t hitode_win64_link_entry(void);

int main(void) {
    const uint64_t actual = hitode_win64_link_entry();
    if (actual == UINT64_C(0x123456700000002f))
        return 0;
    fprintf(stderr, "unexpected native result: 0x%016" PRIx64 "\n", actual);
    return 1;
}
