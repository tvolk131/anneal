#include "meter.h"
int meter_add(meter *m, double v) {
    if (m->count >= METER_CAPACITY) return METER_FULL;
    m->count++; m->total += v; if (v > m->peak) m->peak = v;
    return METER_OK;
}
double meter_mean(const meter *m) { return m->count ? m->total / m->count : 0; }
void meter_reset(meter *m) { m->count = 0; m->total = 0; m->peak = 0; }
int meter_merge(meter *into, const meter *from) {
    if (into->count + from->count > METER_CAPACITY) return METER_FULL;
    if (!from->count) return METER_EMPTY;
    into->count += from->count; into->total += from->total;
    if (from->peak > into->peak) into->peak = from->peak;
    return METER_OK;
}
