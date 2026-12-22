/* FIXTURE: an application built against libmeter 1.0 and shipped as a binary. */
#include <stdio.h>
#include <stdlib.h>
#include "meter.h"

int main(int argc, char **argv) {
    meter m = {0};
    for (int i = 1; i < argc; i++)
        if (meter_add(&m, atof(argv[i])) != METER_OK) { fprintf(stderr, "full\n"); return 3; }
    printf("{\"count\": %d, \"mean\": %.2f, \"peak\": %.2f}\n", m.count, meter_mean(&m), m.peak);
    meter_reset(&m);
    return m.count;
}
