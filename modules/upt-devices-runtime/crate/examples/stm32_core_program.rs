//! Program flash by letting the part's own core do the writes.
//!
//! The debugger cannot make the halfword writes an internal flash needs: the
//! adapter's access port truncates every address to a word boundary. The core
//! can, so the core is told to. A two instruction routine is placed in memory
//! the part is not using, its registers are loaded with a flash address and a
//! value, and the core is let go until it hits a breakpoint. The flash
//! controller is armed and its status polled from the debugger in between.
//!
//! Destructive: it overwrites the page it is pointed at.
//!
//!   UPT_PAGE=0x0800FC00 UPT_PAGE_SIZE=1024 cargo run --example stm32_core_program

use upt_devices::swd::{
    AddressSpace, Ch347Swd, CoreState, PortShape, SwdError, CORE_PC, CORE_R0, CORE_R1,
    WAKE_JTAG_TO_SWD,
};

/// Flash controller on the parts this was written for.
const FLASH_KEYR: u32 = 0x4002_2004;
const FLASH_SR: u32 = 0x4002_200C;
const FLASH_CR: u32 = 0x4002_2010;
const FLASH_AR: u32 = 0x4002_2014;

const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const CR_PROGRAM: u32 = 1 << 0;
const CR_PAGE_ERASE: u32 = 1 << 1;
const CR_START: u32 = 1 << 6;
const SR_ERRORS: u32 = (1 << 2) | (1 << 4);
const SR_END: u32 = 1 << 5;

/// `strh r1, [r0]` followed by `bkpt 0x00`.
///
/// Storing the value is the whole job. Everything around it -- arming the
/// controller, waiting for it, clearing its flags -- is done from the debugger,
/// which keeps the routine small enough to check by eye.
const ROUTINE: [u16; 2] = [0x8001, 0xBE00];

fn main() {
    let page: u32 = std::env::var("UPT_PAGE")
        .ok()
        .and_then(|text| {
            let trimmed = text.trim();
            match trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                Some(rest) => u32::from_str_radix(rest, 16).ok(),
                None => trimmed.parse().ok(),
            }
        })
        .unwrap_or(0x0800_FC00);
    let page_size: usize = std::env::var("UPT_PAGE_SIZE")
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(1024);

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

    // The routine goes just below the initial stack pointer, which is the top of
    // the part's memory. The stack grows down from there, and a routine this
    // short never reaches it.
    let initial_sp = adapter.read_word(shape, 0x0800_0000).unwrap_or(0x2000_5000);
    let routine_at = initial_sp.wrapping_sub(64) & !3;
    println!("initial sp 0x{initial_sp:08X}, routine at 0x{routine_at:08X}");
    if !(0x2000_0000..=0x2000_FFFF).contains(&routine_at) {
        println!("the stack pointer does not point into memory this expects");
        return;
    }

    if let Err(error) = adapter.halt_core(shape) {
        println!("halt failed: {error}");
        return;
    }
    println!("halted");

    // Where the core was before it was hijacked, so it can be put back.
    let saved_pc = adapter.read_core_register(shape, CORE_PC).unwrap_or(0);
    println!("saved pc 0x{saved_pc:08X}");

    let routine_word = u32::from(ROUTINE[0]) | (u32::from(ROUTINE[1]) << 16);
    if let Err(error) = adapter.write_word(shape, routine_at, routine_word) {
        println!("placing the routine failed: {error}");
        return;
    }
    println!("routine placed: 0x{routine_word:08X}");

    // Erase first, from the debugger: an erase takes no narrow write.
    if let Err(error) = erase_page(&adapter, shape, page) {
        println!("erase failed: {error}");
        return;
    }
    println!("erased 0x{page:08X}");

    let pattern: Vec<u8> = (0..page_size).map(|value| (value as u8) ^ 0x3C).collect();
    let started = std::time::Instant::now();
    match program_with_core(&adapter, shape, page, &pattern, routine_at) {
        Ok(()) => {
            let elapsed = started.elapsed().as_secs_f64();
            println!("wrote {} bytes in {elapsed:.1}s", pattern.len());
        }
        Err(error) => {
            println!("programming failed: {error}");
            let _ = erase_page(&adapter, shape, page);
            let _ = adapter.resume_core(shape);
            return;
        }
    }

    // Read it back through the debugger, which is independent of how it was
    // written.
    let mut read_back = Vec::with_capacity(page_size);
    for index in 0..(page_size / 4) {
        match adapter.read_word(shape, page + (index as u32) * 4) {
            Ok(value) => read_back.extend_from_slice(&value.to_le_bytes()),
            Err(error) => {
                println!("verification read failed: {error}");
                return;
            }
        }
    }

    if read_back == pattern {
        println!("verified {} bytes read back identical", read_back.len());
    } else if let Some(at) = read_back.iter().zip(&pattern).position(|(a, b)| a != b) {
        println!(
            "MISMATCH at offset {at}: 0x{:02X} against 0x{:02X}",
            read_back[at], pattern[at]
        );
    } else {
        println!(
            "MISMATCH: read {} bytes, wrote {}",
            read_back.len(),
            pattern.len()
        );
    }

    if let Err(error) = erase_page(&adapter, shape, page) {
        println!("cleaning failed: {error}");
    } else {
        println!("cleaned");
    }
    // Restart the part rather than putting the program counter back: it was
    // stopped part way through a routine, and restarting is what leaves it in a
    // state it understands.
    let _ = saved_pc;
    match adapter.reset_core(shape) {
        Ok(()) => {
            std::thread::sleep(std::time::Duration::from_millis(200));
            match adapter.core_state(shape) {
                Ok(CoreState { halted, .. }) => println!("after reset halted={halted}"),
                Err(error) => println!("state read failed: {error}"),
            }
        }
        Err(error) => println!("reset failed: {error}"),
    }
}

/// Unlock the controller and erase one page, all from the debugger.
fn erase_page(adapter: &Ch347Swd, shape: PortShape, page: u32) -> Result<(), SwdError> {
    adapter.write_word(shape, FLASH_KEYR, KEY1)?;
    adapter.write_word(shape, FLASH_KEYR, KEY2)?;
    adapter.write_word(shape, FLASH_SR, SR_END | SR_ERRORS)?;
    adapter.write_word(shape, FLASH_CR, CR_PAGE_ERASE)?;
    adapter.write_word(shape, FLASH_AR, page)?;
    adapter.write_word(shape, FLASH_CR, CR_PAGE_ERASE | CR_START)?;
    wait_end(adapter, shape)?;
    adapter.write_word(shape, FLASH_CR, 0)?;
    Ok(())
}

fn wait_end(adapter: &Ch347Swd, shape: PortShape) -> Result<(), SwdError> {
    for _ in 0..200_000 {
        let status = adapter.read_word(shape, FLASH_SR)?;
        if status & SR_ERRORS != 0 {
            return Err(SwdError::new(
                "flash",
                format!("status 0x{status:08X} reports an error"),
            ));
        }
        if status & SR_END != 0 {
            return Ok(());
        }
    }
    Err(SwdError::new(
        "flash",
        "the operation never completed".to_string(),
    ))
}

/// Write a run of bytes, one halfword per run of the routine.
fn program_with_core(
    adapter: &Ch347Swd,
    shape: PortShape,
    address: u32,
    data: &[u8],
    routine_at: u32,
) -> Result<(), SwdError> {
    adapter.write_word(shape, FLASH_KEYR, KEY1)?;
    adapter.write_word(shape, FLASH_KEYR, KEY2)?;
    adapter.write_word(shape, FLASH_CR, CR_PROGRAM)?;

    let mut offset = 0usize;
    while offset + 1 < data.len() {
        let halfword = u16::from_le_bytes([data[offset], data[offset + 1]]);
        adapter.write_word(shape, FLASH_SR, SR_END | SR_ERRORS)?;

        // The core does the one thing the debugger cannot.
        adapter.write_core_register(shape, CORE_R0, address + offset as u32)?;
        adapter.write_core_register(shape, CORE_R1, u32::from(halfword))?;
        adapter.write_core_register(shape, CORE_PC, routine_at)?;
        adapter.resume_core(shape)?;

        let mut stopped = false;
        for _ in 0..2000 {
            if adapter.core_state(shape)?.halted {
                stopped = true;
                break;
            }
        }
        if !stopped {
            return Err(SwdError::new(
                "routine",
                format!("the core did not stop after halfword {offset}"),
            ));
        }

        wait_end(adapter, shape)?;
        offset += 2;
    }

    adapter.write_word(shape, FLASH_CR, 0)?;
    Ok(())
}
