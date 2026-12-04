# Internal flash model check

`npm run verify:flash-models` loads the family table out of `chiplib.bin` and,
for every STM32 family the build describes, builds a part from that family's own
numbers: the register block, the status and control masks, the erase unit, the
bank arrangement and the capacity register. The real erase, program and readback
paths in `modules/upt-devices-runtime/crate/src/stm32_flash.rs` then run against
it unchanged — the part is erased through its own sector map, a run is
programmed through the core routine, the bytes read back have to be the bytes
written, and a part with a second bank has to be driven through the register
block or the control bit its description names. Each family comes out PASS, SKIP
or FAIL; a skipped family is reported with the field its record is missing, a
family whose own data drives the paths to a different result is a failure, and
the process exits non-zero when any family fails.

The model is not a part. It carries no electrical timing, the status bits it
answers with are the ones this driver reads rather than the ones silicon drives,
and it holds none of the behaviour a controller has outside the erase and
program sequences it is asked for. An erase or a program that comes out correct
here can still fail on a real device, so this check is not a substitute for a
part on a bench; what it covers is the arithmetic and the register sequencing —
that a family's numbers put an operation into the registers and onto the sectors
that family claims.
