//! Erase, program and read back a sector of a part's external flash.
//!
//! This is the whole write path in one run: find the part, identify its flash,
//! pick the last sector, erase it, program a pattern, read it back through the
//! flash's own read command, erase again to leave it as found.
//!
//! The last sector is chosen because firmware occupies the beginning, so the
//! tail is the least likely place to hold anything worth keeping.
//!
//!   UPT_SECTOR=0xFFF000 cargo run --example swd_flash_cycle
//!
//! The address is flash-internal, not memory mapped.

use upt_devices::serial_flash::{SerialFlash, SECTOR_SIZE};
use upt_devices::swd::{AddressSpace, Ch347Swd, PortShape, WAKE_JTAG_TO_SWD};

fn main() {
    let sector = std::env::var("UPT_SECTOR")
        .ok()
        .and_then(|text| {
            let trimmed = text.trim();
            let digits = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"));
            match digits {
                Some(rest) => u32::from_str_radix(rest, 16).ok(),
                None => trimmed.parse().ok(),
            }
        })
        .unwrap_or(0x00FF_F000);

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

    let shape = PortShape::custom(AddressSpace::Adiv6, 0x2000, WAKE_JTAG_TO_SWD, false);
    let shape = match adapter.identify_trying_both(shape) {
        Ok((id, wake)) => {
            println!("device id 0x{id:08X}");
            PortShape { wake, ..shape }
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

    // The bridge is the part's own SPI passthrough, so the sequences below are
    // the ordinary serial flash ones.
    let mut bridge =
        |tx: &[u8], dummy: usize, rx: usize| adapter.rp2350_spi_transfer(shape, tx, dummy, rx);
    let mut flash = SerialFlash::new(&mut bridge);

    let id = match flash.read_id() {
        Ok(id) => id,
        Err(error) => {
            println!("flash identification failed: {error}");
            return;
        }
    };
    let capacity = SerialFlash::capacity_from_id(&id);
    println!(
        "flash id {:02X} {:02X} {:02X}, capacity {} KiB",
        id[0],
        id[1],
        id[2],
        capacity / 1024
    );
    if capacity < SECTOR_SIZE {
        println!("the reported capacity is too small to hold a sector");
        return;
    }

    let pattern: Vec<u8> = (0..SECTOR_SIZE).map(|value| (value as u8) ^ 0xA5).collect();

    match flash.read(sector, 16) {
        Ok(bytes) => println!("  before  {}", render(&bytes)),
        Err(error) => {
            println!("  initial read failed: {error}");
            return;
        }
    }

    match flash.erase_sector(sector) {
        Ok(()) => println!("  erased  sector 0x{sector:06X}"),
        Err(error) => {
            println!("  erase failed: {error}");
            return;
        }
    }
    match flash.read(sector, 16) {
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

    // A whole sector, so the page splitting and the wait between pages are both
    // exercised rather than just the first page.
    match flash.program(sector, &pattern, &mut |done, total| {
        println!("    {done}/{total}");
    }) {
        Ok(()) => println!("  wrote   {} bytes", pattern.len()),
        Err(error) => {
            println!("  program failed: {error}");
            return;
        }
    }

    match flash.read(sector, pattern.len()) {
        Ok(bytes) => {
            if bytes == pattern {
                println!("  verified {} bytes read back identical", bytes.len());
            } else if let Some(at) = bytes.iter().zip(&pattern).position(|(a, b)| a != b) {
                println!(
                    "  MISMATCH at offset {at}: 0x{:02X} against 0x{:02X}",
                    bytes[at], pattern[at]
                );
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

    match flash.erase_sector(sector) {
        Ok(()) => match flash.read(sector, 16) {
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
