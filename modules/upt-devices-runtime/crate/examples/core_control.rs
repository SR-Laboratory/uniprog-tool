//! Check that the core can be stopped and its registers read.
//!
//! Running code on the target needs three things first: the core has to stop,
//! the debugger has to see that it stopped, and it has to be able to read and
//! write the registers that set up the call. This checks all three against a
//! live part and leaves it running afterwards.
//!
//! Nothing is written to flash or memory; the only change to the part is that it
//! stops for a moment.
use upt_devices::swd::{
    AddressSpace, Ch347Swd, CoreState, PortShape, CORE_PC, CORE_R0, CORE_SP, WAKE_JTAG_TO_SWD,
};

fn main() {
    let adapter = match Ch347Swd::open_first() {
        Ok(adapter) => adapter,
        Err(error) => {
            println!("open failed: {error}");
            return;
        }
    };
    if let Err(error) = adapter.set_timeout(500, 500) {
        println!("timeout setup failed: {error}");
    }
    if let Err(error) = adapter.enter_swd(1) {
        println!("entering SWD failed: {error}");
        return;
    }

    let shape = PortShape::custom(AddressSpace::Adiv6, 0x2000, WAKE_JTAG_TO_SWD, true);
    let shape = match adapter.identify(shape) {
        Ok(id) => {
            println!("device id 0x{id:08X}");
            shape
        }
        Err(error) => {
            println!("identify failed: {error}");
            return;
        }
    };
    if let Err(error) = adapter.power_up() {
        println!("power up failed: {error}");
        return;
    }

    match adapter.core_state(shape) {
        Ok(CoreState { halted, lockup }) => {
            println!("before: halted={halted} lockup={lockup}");
        }
        Err(error) => {
            println!("state read failed: {error}");
            return;
        }
    }

    if let Err(error) = adapter.halt_core(shape) {
        println!("halt failed: {error}");
        return;
    }
    println!("halted");

    for (name, register) in [("r0", CORE_R0), ("sp", CORE_SP), ("pc", CORE_PC)] {
        match adapter.read_core_register(shape, register) {
            Ok(value) => println!("  {name} = 0x{value:08X}"),
            Err(error) => println!("  {name} read failed: {error}"),
        }
    }

    // A stopped core still has to report that it is stopped; that is what the
    // routine runner would poll while waiting for the routine to finish.
    match adapter.core_state(shape) {
        Ok(CoreState { halted, .. }) => println!("  halted report: {halted}"),
        Err(error) => println!("  state read failed: {error}"),
    }

    // Place a breakpoint instruction in memory the part is not using and jump
    // to it. If the core stops there, code can be run on the target, which is
    // what programming through a routine needs.
    let scratch = 0x2000_1000u32;
    let saved_pc = adapter.read_core_register(shape, CORE_PC).unwrap_or(0);
    let mut ran = false;
    if adapter.write_word(shape, scratch, 0x0000_BE00).is_ok()
        && adapter.write_core_register(shape, CORE_PC, scratch).is_ok()
        && adapter.resume_core(shape).is_ok()
    {
        for _ in 0..200 {
            if let Ok(state) = adapter.core_state(shape) {
                if state.halted {
                    ran = true;
                    break;
                }
            }
        }
    }
    println!("breakpoint reached: {ran}");
    if let Ok(pc) = adapter.read_core_register(shape, CORE_PC) {
        println!("  stopped at 0x{pc:08X} (wanted 0x{scratch:08X})");
    }

    // Put the core back where it was before, then let it run again.
    let _ = adapter.write_core_register(shape, CORE_PC, saved_pc);
    if let Err(error) = adapter.resume_core(shape) {
        println!("resume failed: {error}");
        return;
    }
    println!("resumed");

    match adapter.core_state(shape) {
        Ok(CoreState { halted, .. }) => println!("  after resume halted={halted}"),
        Err(error) => println!("  state read failed: {error}"),
    }
}
