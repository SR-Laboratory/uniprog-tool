//! Long-running check of the SWD transport.
//!
//! Reading a block makes the same reply handling run thousands of times, which
//! is where a step out of place shows up. A single word read is too short to
//! catch it.
//!
//! On an RP2350 the first eight bytes of the external flash are
//! `00 20 08 20 49 01 00 10`, which the memory-mapped view and the reference
//! implementation both report.
//!
//! Both the block size and the batch size are settable, so a sweep does not need
//! a rebuild:
//!
//!   UPT_WORDS=8192 UPT_BATCH=4 cargo run --example swd_long_read

use upt_devices::swd::{enumerate_interfaces, AddressSpace, Ch347Swd, PortShape, WAKE_JTAG_TO_SWD};

const DEFAULT_WORDS: usize = 2048;
const DEFAULT_BATCH: usize = 64;

fn main() {
    let words: usize = std::env::var("UPT_WORDS")
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_WORDS);
    let batch: usize = std::env::var("UPT_BATCH")
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(DEFAULT_BATCH);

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

    let shape = PortShape::custom(AddressSpace::Adiv6, 0x2000, WAKE_JTAG_TO_SWD, false);
    // Both wake sequences are tried: a target that has just been powered on is
    // dormant and ignores the ordinary switch.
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

    println!("reading {words} words from 0x10000000, {batch} per packet");
    let started = std::time::Instant::now();
    match adapter.read_words(shape, 0x1000_0000, words, batch) {
        Ok(values) => {
            let elapsed = started.elapsed().as_secs_f64();
            let mut checksum: u64 = 0;
            for (index, value) in values.iter().enumerate() {
                checksum = checksum.wrapping_mul(1_000_003).wrapping_add(*value as u64);
                if index < 4 {
                    println!("  word {index}: 0x{value:08X}");
                }
            }
            println!(
                "read {} words in {elapsed:.2}s, checksum 0x{checksum:016X}",
                values.len()
            );
        }
        Err(error) => println!(
            "failed after {:.2}s: {error}",
            started.elapsed().as_secs_f64()
        ),
    }
}
