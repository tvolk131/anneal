/* FIXTURE: libmeter, current development version (1.1). */
#ifndef METER_H
#define METER_H
#define METER_OK 0
#define METER_FULL 2
#define METER_EMPTY 3
#define METER_CAPACITY 1000
typedef struct meter { int count; double total; double peak; } meter;
int meter_add(meter *m, double v);
double meter_mean(const meter *m);
void meter_reset(meter *m);
int meter_merge(meter *into, const meter *from);
#endif
