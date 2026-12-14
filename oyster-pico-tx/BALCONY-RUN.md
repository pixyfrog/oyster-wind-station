# Balcony resilience run — emitter

Purpose: **resilience and battery endurance, not wind accuracy.** The emitter sits on the
balcony for a multi-day run. Wind-side polish is out of scope, and archived rows are not
rescaled (the cloud archive holds only synthetic test rows so far).

Acceptance for the run:

- the station stays up;
- packets keep arriving, with `seq` gaps as the loss measure;
- the heartbeat keeps arriving;
- the pack voltage falls slowly.

## Endurance evidence is external

The field build (`DEBUG_USB = false`, `USE_PLL_CLOCK = false`) reports `batt_mv = 0` **by
design**: the on-board ADC only comes ready with the 48 MHz `clk_adc` from PLL_USB, which the
field clock tree does not run. The packet therefore carries no pack voltage, and **this is not a
missing measurement** — do not read it as one later.

So the endurance evidence has to be taken externally:

> **A multimeter reading of the pack, daily, recorded with its date and time.**

Keep that log here:

| date (UTC) | time (UTC) | pack mV | note |
| --- | --- | --- | --- |
|  |  |  |  |

## Known future change

A second 18650 would roughly double the endurance figure. If it is fitted, the date of that
change belongs in this record, because every endurance number before it is halved after it.
