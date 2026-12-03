//! Find the largest number of reads that can share one packet.
//!
//! Several reads travelling together cut the round trip count by that factor,
//! which is what makes a whole-flash read practical. How many fit is not a
//! property of the protocol but of the adapter and its driver, so it has to be
//! measured rather than assumed.
//!
//! Each batch size reads the same block and the results are compared with the
//! single-read answer: a batch that returns different data is worse than one
//! that fails outright, because it would look successful.

use upt_devices::swd::{enumerate_interfaces, AddressSpace, Ch347Swd, PortShape, WAKE_JTAG_TO_SWD};

/// Words per trial. Small enough to run every size quickly, large enough to
/// leave no doubt about a wrong answer.
const WORDS: usize = 1024;
const BASE: u32 = 0x1000_0000;

fn main() {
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
    match adapter.identify(shape) {
        Ok(id) => println!("device id 0x{id:08X}"),
        Err(error) => {
            println!("identify failed: {error}");
            return;
        }
    }
    if let Err(error) = adapter.power_up() {
        println!("power up failed: {error}");
        return;
    }

    // The single read result is the reference every batch size is checked
    // against.
    let reference = match adapter.read_words(shape, BASE, WORDS, 1) {
        Ok(values) => values,
        Err(error) => {
            println!("reference read failed: {error}");
            return;
        }
    };
    let reference_sum = checksum(&reference);
    println!(
        "reference: {WORDS} words, first 0x{:08X}, checksum 0x{reference_sum:016X}",
        reference[0]
    );

    // A size that fails leaves the adapter unusable, so one size is tried per
    // run unless several are named. Set UPT_BATCH to a comma separated list.
    let sizes: Vec<usize> = std::env::var("UPT_BATCH")
        .ok()
        .map(|text| {
            text.split(',')
                .filter_map(|part| part.trim().parse().ok())
                .collect::<Vec<usize>>()
        })
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| vec![2, 4]);

    for batch in sizes {
        let started = std::time::Instant::now();
        match adapter.read_words(shape, BASE, WORDS, batch) {
            Ok(values) => {
                let elapsed = started.elapsed().as_secs_f64();
                let sum = checksum(&values);
                let verdict = if sum == reference_sum {
                    "matches"
                } else {
                    "MISMATCH"
                };
                println!(
                    "  batch {batch:>2}: {:.3}s, checksum 0x{sum:016X}, {verdict}",
                    elapsed
                );
                if sum != reference_sum {
                    // Report where it first diverges, which is more useful than
                    // a checksum.
                    if let Some(at) = values.iter().zip(&reference).position(|(a, b)| a != b) {
                        println!(
                            "             first difference at word {at}: 0x{:08X} against 0x{:08X}",
                            values[at], reference[at]
                        );
                    }
                }
            }
            Err(error) => println!("  batch {batch:>2}: failed: {error}"),
        }
    }
}

fn checksum(values: &[u32]) -> u64 {
    values.iter().fold(0u64, |sum, value| {
        sum.wrapping_mul(1_000_003).wrapping_add(*value as u64)
    })
}
