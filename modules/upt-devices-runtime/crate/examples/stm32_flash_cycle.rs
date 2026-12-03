//! Erase, program and read back a page of a part's internal flash.
//!
//! The internal flash path differs from the external one: the part provides a
//! controller that has to be unlocked, told what to do, and then waited on. This
//! drives that sequence against a real part, which is the only way to know the
//! register layout and the halfword programming are right.
//!
//! Destructive: it overwrites the page it is pointed at. Point it at a page that
//! is not in use.
//!
//!   UPT_PAGE=0x0800FC00 UPT_PAGE_SIZE=1024 cargo run --example stm32_flash_cycle

use upt_devices::stm32_flash::{FlashRegisters, InternalFlash};
use upt_devices::swd::{
    enumerate_interfaces, AddressSpace, Ch347Swd, PortShape, SwdError, WAKE_JTAG_TO_SWD,
};
use upt_devices::target::TargetAccess;

/// Debug port access to a halted part's memory.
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
}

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

    let paths = match enumerate_interfaces() {
        Ok(paths) => paths,
        Err(error) => {
            println!("enumeration failed: {error}");
            return;
        }
    };
    println!("interfaces: {}", paths.len());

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

    // Flash controller accesses latch an error on the first failed transfer, and a
    // latched error makes every later one fault too, so the flags are cleared
    // around each transfer.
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

    // The pattern is designed so a halfword written to the wrong place shows up:
    // no byte repeats its neighbour.
    let pattern: Vec<u8> = (0..page_size).map(|value| (value as u8) ^ 0x5A).collect();
    // Flash sits in the address space, so reading it needs no controller work.
    let read_back = |address: u32, length: usize| -> Result<Vec<u8>, SwdError> {
        let mut data = Vec::with_capacity(length);
        let words = length.div_ceil(4);
        for index in 0..words {
            let value = adapter.read_word(shape, address + (index as u32) * 4)?;
            data.extend_from_slice(&value.to_le_bytes());
        }
        data.truncate(length);
        Ok(data)
    };

    println!("page 0x{page:08X}, {page_size} bytes");

    match read_back(page, 16) {
        Ok(bytes) => println!("  before  {}", render(&bytes)),
        Err(error) => {
            println!("  initial read failed: {error}");
            return;
        }
    }

    let mut port = AdapterPort {
        adapter: &adapter,
        shape,
    };
    let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), page_size);

    match flash.erase_page(page) {
        Ok(()) => println!("  erased"),
        Err(error) => {
            println!("  erase failed: {error}");
            return;
        }
    }

    match read_back(page, 16) {
        Ok(bytes) => {
            let blank = bytes.iter().all(|value| *value == 0xFF);
            println!(
                "  blank   {} ({})",
                render(&bytes),
                if blank { "yes" } else { "NO" }
            );
        }
        Err(error) => println!("  read after erase failed: {error}"),
    }

    match flash.program(page, &pattern) {
        Ok(()) => println!("  wrote   {} bytes", pattern.len()),
        Err(error) => {
            println!("  program failed: {error}");
            return;
        }
    }

    match read_back(page, pattern.len()) {
        Ok(bytes) => {
            if bytes == pattern {
                println!("  verified {} bytes read back identical", bytes.len());
            } else if let Some(at) = bytes.iter().zip(&pattern).position(|(a, b)| a != b) {
                println!("  MISMATCH: first at offset {at}");
                let shown = at.saturating_sub(8);
                println!(
                    "  read back {}",
                    render(&bytes[shown..(shown + 32).min(bytes.len())])
                );
                println!(
                    "  expected  {}",
                    render(&pattern[shown..(shown + 32).min(pattern.len())])
                );
                let count = bytes.iter().zip(&pattern).filter(|(a, b)| a != b).count();
                println!("  {count} bytes differ of {}", pattern.len());
            } else {
                println!(
                    "  MISMATCH: read {} bytes, wrote {}",
                    bytes.len(),
                    pattern.len()
                );
            }
        }
        Err(error) => println!("  verification read failed: {error}"),
    }

    // Leave the page as it was found, which for a page chosen for testing is
    // blank.
    let mut port = AdapterPort {
        adapter: &adapter,
        shape,
    };
    let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), page_size);

    match flash.erase_page(page) {
        Ok(()) => match read_back(page, 16) {
            Ok(bytes) => {
                let blank = bytes.iter().all(|value| *value == 0xFF);
                println!(
                    "  cleaned {} ({})",
                    render(&bytes),
                    if blank { "blank" } else { "NOT BLANK" }
                );
            }
            Err(error) => println!("  final read failed: {error}"),
        },
        Err(error) => println!("  final erase failed: {error}"),
    }
}

fn render(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|value| format!("{value:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}
