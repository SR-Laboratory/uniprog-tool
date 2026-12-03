//! Hardware check for the SWD transport.
//!
//! Reads the debug port identification register and, once a port is up, one word
//! of target memory. On an RP2350 it also moves bytes through the QSPI
//! passthrough and asks the external flash chip who it is.
//!
//! Several port shapes are tried because the wake sequence and the address space
//! version are independent of each other, and which pair a part needs is a
//! property of the part.
//!
//! Known good answers:
//!
//!   STM32F103   device id 0x1BA01477, CPUID at 0xE000ED00 is 0x411FC231
//!               ADIv5, port 0, plain switch
//!   RP2350      device id 0x4C013477, CPUID at 0xE000ED00 is 0x411FD210
//!               ADIv6, port 0x2000, plain switch or dormant wake

use upt_devices::swd::{
    enumerate_interfaces, AddressSpace, Ch347Swd, PortShape, WAKE_JTAG_TO_DORMANT_TO_SWD,
    WAKE_JTAG_TO_SWD,
};

/// Serial flash "read identification": one command byte, three response bytes.
const SPI_READ_ID: u8 = 0x9F;
/// Serial flash "read status register 1".
const SPI_READ_STATUS: u8 = 0x05;
/// Serial flash "read data": command, 24-bit address, then the payload.
const SPI_READ_DATA: u8 = 0x03;

fn main() {
    let paths = match enumerate_interfaces() {
        Ok(paths) => paths,
        Err(error) => {
            println!("enumeration failed: {error}");
            return;
        }
    };
    println!("interfaces: {}", paths.len());
    if paths.is_empty() {
        println!("nothing to open");
        return;
    }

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

    let shapes = [
        (
            "adiv6 port 0x2000, plain switch",
            PortShape::custom(AddressSpace::Adiv6, 0x2000, WAKE_JTAG_TO_SWD, false),
        ),
        ("adiv5 port 0, plain switch", PortShape::adiv5()),
        (
            "adiv6 port 0x2000, dormant wake",
            PortShape::custom(
                AddressSpace::Adiv6,
                0x2000,
                WAKE_JTAG_TO_DORMANT_TO_SWD,
                false,
            ),
        ),
    ];

    let mut working: Vec<(PortShape, u32)> = Vec::new();
    for (label, shape) in shapes {
        match adapter.identify_trying_both(shape) {
            Ok((id, wake)) if id != 0xFFFF_FFFF => {
                println!("{label}: device id 0x{id:08X}");
                if let Err(error) = adapter.power_up() {
                    println!("  power up failed: {error}");
                    continue;
                }
                match adapter.read_word(shape, 0xE000_ED00) {
                    Ok(value) => println!("  CPUID 0x{value:08X}"),
                    Err(error) => println!("  CPUID read failed: {error}"),
                }
                working.push((PortShape { wake, ..shape }, id));
                // A failed wake attempt can leave the port unresponsive, so the
                // remaining shapes are not tried once one has answered.
                break;
            }
            Ok((id, _)) => println!("{label}: no answer (0x{id:08X})"),
            Err(error) => println!("{label}: {error}"),
        }
    }

    if working.is_empty() {
        println!("no port answered");
        return;
    }

    // Ask the external flash chip who it is, through the part's own SPI bridge.
    //
    // Only the ADIv6 shapes are tried: the QSPI controller belongs to the part
    // this test was written for, and an ADIv5 shape reaches the debug port
    // without reaching the access port behind it. Trying a wrong shape can also
    // leave the port wedged, which would make the correct one fail afterwards
    // for no good reason.
    for (index, (shape, id)) in working.iter().enumerate() {
        if shape.address_space != AddressSpace::Adiv6 {
            println!(
                "\nQSPI passthrough skipped for shape {} (id 0x{id:08X}, {:?})",
                index + 1,
                shape.address_space
            );
            continue;
        }
        println!(
            "\nQSPI passthrough, shape {} (id 0x{id:08X}, {:?} AP 0x{:X}):",
            index + 1,
            shape.address_space,
            shape.ap_number
        );
        match adapter.rp2350_spi_transfer(*shape, &[SPI_READ_ID], 0, 3) {
            Ok(bytes) => {
                let shown: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
                println!("  flash id: {}", shown.join(" "));
                if bytes.iter().all(|b| *b == 0xFF || *b == 0x00) {
                    println!("  (all ones or all zeros: the flash did not answer)");
                }

                // Status register: bit 0 is the write-in-progress flag, which
                // any erase or program sequence has to wait on.
                match adapter.rp2350_spi_transfer(*shape, &[SPI_READ_STATUS], 0, 1) {
                    Ok(status) => match status.first() {
                        Some(value) => println!("  status: 0x{value:02X} (busy: {})", value & 1),
                        None => println!("  status: empty reply"),
                    },
                    Err(error) => println!("  status read failed: {error}"),
                }

                // Data read through the same bridge, so the address the flash
                // answers on can be compared with the memory-mapped view.
                let mut command = vec![SPI_READ_DATA, 0x00, 0x00, 0x00];
                match adapter.rp2350_spi_transfer(*shape, &command, 0, 8) {
                    Ok(bytes) => {
                        let shown: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
                        println!("  flash[0..8]: {}", shown.join(" "));
                    }
                    Err(error) => println!("  data read failed: {error}"),
                }
                command.clear();
            }
            Err(error) => println!("  transfer failed: {error}"),
        }
    }
}
