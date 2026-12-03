//! Time how long an internal-flash write takes, and prove it disturbed nothing
//! else.
//!
//! The write runs through `InternalFlash::program_via_core`, which is what the
//! application uses, rather than a copy of it living in an example.
//!
//! The order matters. The whole part is read into memory first and read again
//! afterwards: a timing number is worth little if the operation only half
//! worked, and the page used here is blank in the firmware this was written
//! against, so a difference anywhere else would mean something went wrong
//! outside the page.
//!
//! Destructive: the page named by `UPT_PAGE` is erased, written and erased
//! again.
//!
//!   UPT_PAGE=0x0800FC00 UPT_BYTES=1024 cargo run --release --example stm32_write_bench

use upt_devices::stm32_flash::{FlashRegisters, InternalFlash};
use upt_devices::swd::{AddressSpace, Ch347Swd, PortShape, SwdError, CORE_PC, WAKE_JTAG_TO_SWD};
use upt_devices::target::TargetAccess;

/// The whole part, which is what gets compared before and after.
const FLASH_BASE: u32 = 0x0800_0000;
const FLASH_SIZE: usize = 64 * 1024;

/// Word access to the part, which is what the flash sequences need.
struct AdapterPort<'a> {
    adapter: &'a Ch347Swd,
    shape: PortShape,
}

impl TargetAccess for AdapterPort<'_> {
    fn read(&mut self, address: u32) -> Result<u32, SwdError> {
        self.adapter.read_word(self.shape, address)
    }

    fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError> {
        self.adapter.write_word(self.shape, address, value)
    }

    fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), SwdError> {
        self.adapter.write_halfword(self.shape, address, value)
    }

    fn write_pairs(&mut self, writes: &[(u32, u32)]) -> Result<(), SwdError> {
        self.adapter.write_pairs(self.shape, writes)
    }

    fn halt_core(&mut self) -> Result<(), SwdError> {
        self.adapter.halt_core(self.shape)
    }

    fn resume_core(&mut self) -> Result<(), SwdError> {
        self.adapter.resume_core(self.shape)
    }

    fn reset_core(&mut self) -> Result<(), SwdError> {
        self.adapter.reset_core(self.shape)
    }

    fn core_halted(&mut self) -> Result<bool, SwdError> {
        Ok(self.adapter.core_state(self.shape)?.halted)
    }

    fn read_core_register(&mut self, register: u16) -> Result<u32, SwdError> {
        self.adapter.read_core_register(self.shape, register)
    }

    fn write_core_register(&mut self, register: u16, value: u32) -> Result<(), SwdError> {
        self.adapter
            .write_core_register(self.shape, register, value)
    }
}

fn number(name: &str, fallback: u32) -> u32 {
    std::env::var(name)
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
        .unwrap_or(fallback)
}

/// Order-sensitive sum, so a reshuffle cannot pass as unchanged.
fn digest(bytes: &[u8]) -> u64 {
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        state ^= u64::from(*byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    state
}

fn read_flash(adapter: &Ch347Swd, shape: PortShape) -> Result<Vec<u8>, SwdError> {
    let words = adapter.read_words(shape, FLASH_BASE, FLASH_SIZE / 4, 64)?;
    let mut bytes = Vec::with_capacity(FLASH_SIZE);
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    Ok(bytes)
}

fn main() {
    let page = number("UPT_PAGE", 0x0800_FC00);
    let bytes_to_write = number("UPT_BYTES", 1024) as usize;
    let divider = number("UPT_DIVIDER", 1) as u16;

    let adapter = match Ch347Swd::open_first() {
        Ok(adapter) => adapter,
        Err(error) => {
            println!("open failed: {error}");
            return;
        }
    };
    if let Err(error) = adapter.set_timeout(2000, 2000) {
        println!("timeout setup failed: {error}");
    }
    if let Err(error) = adapter.enter_swd(divider) {
        println!("entering SWD failed: {error}");
        return;
    }
    println!("swd divider {divider}");

    // The shape identification settles on is the one the application would use.
    let requested = PortShape::custom(AddressSpace::Adiv5, 0, WAKE_JTAG_TO_SWD, false);
    let shape = match adapter.identify_trying_both(requested) {
        Ok((id, _used)) => {
            println!("device id 0x{id:08X}");
            requested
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

    // A plausible stack pointer at the vector table is the cheapest proof that
    // this is a shape the part actually answers on.
    let initial_sp = match adapter.read_word(shape, FLASH_BASE) {
        Ok(value) => value,
        Err(error) => {
            println!("cannot read the vector table: {error}");
            return;
        }
    };
    if !(0x2000_0000..=0x2000_FFFF).contains(&initial_sp) {
        println!("the vector table does not hold a stack pointer: 0x{initial_sp:08X}");
        return;
    }
    println!("initial sp 0x{initial_sp:08X}");

    // Back up the whole part before touching it.
    let backup_started = std::time::Instant::now();
    let before = match read_flash(&adapter, shape) {
        Ok(bytes) => bytes,
        Err(error) => {
            println!("backup read failed: {error}");
            return;
        }
    };
    println!(
        "backup {} bytes in {:.2}s, digest {:016X}",
        before.len(),
        backup_started.elapsed().as_secs_f64(),
        digest(&before)
    );
    if before.len() != FLASH_SIZE {
        println!("backup is short: {} bytes", before.len());
        return;
    }
    if page < FLASH_BASE || (page - FLASH_BASE) as usize + bytes_to_write > FLASH_SIZE {
        println!("the page is outside the part");
        return;
    }
    let page_at = (page - FLASH_BASE) as usize;
    if before[page_at..page_at + bytes_to_write]
        .iter()
        .any(|byte| *byte != 0xFF)
    {
        println!("the page is not blank; refusing to overwrite it");
        return;
    }

    // The core has to be stopped before the route that uses it will run, and it
    // is stopped through the adapter because the flash object borrows the port.
    if let Err(error) = adapter.halt_core(shape) {
        println!("halt failed: {error}");
        return;
    }
    let core_pc = match adapter.read_core_register(shape, CORE_PC) {
        Ok(value) => value,
        Err(error) => {
            println!("cannot read the program counter: {error}");
            return;
        }
    };
    println!("halted at pc 0x{core_pc:08X}");

    let (erase_elapsed, write_elapsed, per_kilobyte, pattern, read_back) = {
        let mut port = AdapterPort {
            adapter: &adapter,
            shape,
        };
        let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), 1024);

        let erase_started = std::time::Instant::now();
        if let Err(error) = flash.erase_page(page) {
            println!("erase failed: {error}");
            let _ = adapter.reset_core(shape);
            return;
        }
        let erase_elapsed = erase_started.elapsed().as_secs_f64();
        println!("erased 0x{page:08X} in {erase_elapsed:.2}s");

        let pattern: Vec<u8> = (0..bytes_to_write).map(|i| (i as u8) ^ 0x3C).collect();
        let write_started = std::time::Instant::now();
        let mut progress = |done: usize, total: usize| {
            if done == total || done.is_multiple_of(256) {
                println!("  {done}/{total}");
            }
        };
        match flash.program_via_core(page, &pattern, &mut progress) {
            Ok(()) => {}
            Err(error) => {
                println!(
                    "programming failed after {:.2}s: {error}",
                    write_started.elapsed().as_secs_f64()
                );
                let _ = flash.erase_page(page);
                let _ = adapter.reset_core(shape);
                return;
            }
        }
        let write_elapsed = write_started.elapsed().as_secs_f64();
        let per_kilobyte = write_elapsed / (pattern.len() as f64 / 1024.0);
        println!(
            "wrote {} bytes in {write_elapsed:.2}s ({per_kilobyte:.1}s/KB)",
            pattern.len()
        );

        // Read back through the debugger, independently of how it was written.
        let verify_started = std::time::Instant::now();
        let mut read_back = Vec::with_capacity(pattern.len());
        match adapter.read_words(shape, page, pattern.len() / 4, 64) {
            Ok(words) => {
                for word in words {
                    read_back.extend_from_slice(&word.to_le_bytes());
                }
            }
            Err(error) => {
                println!("verification read failed: {error}");
                let _ = flash.erase_page(page);
                let _ = adapter.reset_core(shape);
                return;
            }
        }
        println!(
            "read back {} bytes in {:.2}s",
            read_back.len(),
            verify_started.elapsed().as_secs_f64()
        );

        if let Err(error) = flash.erase_page(page) {
            println!("cleaning failed: {error}");
        } else {
            println!("page erased again");
        }

        (
            erase_elapsed,
            write_elapsed,
            per_kilobyte,
            pattern,
            read_back,
        )
    };

    if read_back == pattern {
        println!("verified: identical");
    } else if let Some(at) = read_back.iter().zip(&pattern).position(|(a, b)| a != b) {
        println!(
            "MISMATCH at offset {at}: read 0x{:02X}, wrote 0x{:02X}",
            read_back[at], pattern[at]
        );
    } else {
        println!(
            "MISMATCH: {} bytes back, {} written",
            read_back.len(),
            pattern.len()
        );
    }

    let _ = adapter.reset_core(shape);
    std::thread::sleep(std::time::Duration::from_millis(300));
    match adapter.core_state(shape) {
        Ok(state) => println!("after reset halted={}", state.halted),
        Err(error) => println!("state read failed: {error}"),
    }

    // The rest of the part has to be exactly what it was.
    let after = match read_flash(&adapter, shape) {
        Ok(bytes) => bytes,
        Err(error) => {
            println!("second backup read failed: {error}");
            return;
        }
    };
    println!("before digest {:016X}", digest(&before));
    println!("after  digest {:016X}", digest(&after));
    if after == before {
        println!("part unchanged outside the page");
    } else if let Some(at) = after.iter().zip(&before).position(|(a, b)| a != b) {
        println!(
            "DIFFERS at offset 0x{at:04X}: now 0x{:02X}, was 0x{:02X}",
            after[at], before[at]
        );
    } else {
        println!("DIFFERS in length");
    }

    println!();
    println!("SUMMARY erase {erase_elapsed:.2}s write {write_elapsed:.2}s ({per_kilobyte:.1}s/KB)");
}
