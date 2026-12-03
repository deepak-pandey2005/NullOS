#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char *argv[]) {
    printf("[dyn_musl_demo] Dynamically linked musl ELF running on NullOS!\n");
    printf("[dyn_musl_demo] pid=%d, argc=%d, argv[0]=%s\n",
           (int)getpid(), argc, argc > 0 ? argv[0] : "(null)");

    char *buf = (char *)malloc(64);
    if (!buf) {
        fprintf(stderr, "[dyn_musl_demo] malloc failed\n");
        return 1;
    }
    snprintf(buf, 64, "PT_INTERP + ld-musl-x86_64.so.1 verified");
    printf("[dyn_musl_demo] heap buffer: %s (len=%zu)\n", buf, strlen(buf));
    free(buf);
    return 0;
}
