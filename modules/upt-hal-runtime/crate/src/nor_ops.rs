//! Transport-agnostic SPI NOR command primitives.
//!
//! Every function in this module operates on a [`SpiBus`] implementation, so
//! the same NOR command logic works with built-in CH34X programmers, serprog
//! programmers, and sidecar adapter plugins.

use crate::spi_bus::SpiBus;

/// SPI NOR page-program payload limit.
pub const PAGE_SIZE: usize = 256;
/// Highest address representable by the 3-byte SPI NOR address field.
pub const ADDR_MASK_24: u32 = 0xFF_FFFF;
/// SR1 block-protect bits BP0..BP2.
///
/// A few parts keep BP4 in SR2; [`nor_bp_bits`] adds it when SR2 is valid.
pub const BP_MASK_SR1: u8 = 0x04 | 0x08 | 0x10;

/// Convert a byte address into a 24-bit SPI NOR address field.
pub fn addr24(addr: usize) -> Result<u32, String> {
    let a =
        u32::try_from(addr).map_err(|_| format!("address {addr:#x} does not fit in 32 bits"))?;
    if a > ADDR_MASK_24 {
        return Err(format!(
            "address {addr:#x} exceeds the 24-bit SPI NOR address range"
        ));
    }
    Ok(a)
}

/// Read the JEDEC ID via `[0x9F]` and return its first three bytes.
pub fn read_id(bus: &mut dyn SpiBus) -> Result<[u8; 3], String> {
    let data = bus.transact(&[0x9F], 3)?;
    if data.len() < 3 {
        return Err(format!(
            "JEDEC ID read returned {} bytes, expected at least 3",
            data.len()
        ));
    }
    Ok([data[0], data[1], data[2]])
}

/// Read the factory unique ID via `[0x4B, 0, 0, 0, 0]`.
///
/// The four zero bytes after the opcode are dummy clocks. A Winbond W25Q64JV
/// answers with a 64-bit ID and repeats it if more bytes are clocked. A part
/// that does not implement 0x4B returns no meaningful data; the caller is
/// responsible for telling that apart from a real ID before showing it.
pub fn read_uid(bus: &mut dyn SpiBus, len: usize) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let data = bus.transact(&[0x4B, 0x00, 0x00, 0x00, 0x00], len)?;
    if data.len() != len {
        return Err(format!(
            "SPI NOR UID returned {} bytes, expected {len}",
            data.len()
        ));
    }
    Ok(data)
}

/// Read `len` bytes from `addr` via `[0x03, a2, a1, a0]`.
pub fn read(bus: &mut dyn SpiBus, addr: usize, len: usize) -> Result<Vec<u8>, String> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let a = addr24(addr)?;
    let write = [0x03, (a >> 16) as u8, (a >> 8) as u8, a as u8];
    let data = bus.transact(&write, len)?;
    if data.len() != len {
        return Err(format!(
            "SPI NOR READ returned {} bytes, expected {len}",
            data.len()
        ));
    }
    Ok(data)
}

/// Write-enable (`[0x06]`).
pub fn write_enable(bus: &mut dyn SpiBus) -> Result<(), String> {
    bus.transact(&[0x06], 0)?;
    Ok(())
}

/// Write-enable (`[0x06]`) and page-program (`[0x02]`) `data` at `addr`.
///
/// The data must be non-empty and at most [`PAGE_SIZE`] bytes.
pub fn page_program(bus: &mut dyn SpiBus, addr: usize, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Err("program data must not be empty".to_string());
    }
    if data.len() > PAGE_SIZE {
        return Err(format!(
            "program data too long: {} bytes (max {PAGE_SIZE})",
            data.len()
        ));
    }
    let a = addr24(addr)?;

    write_enable(bus)?;

    let mut write = Vec::with_capacity(4 + data.len());
    write.push(0x02);
    write.push((a >> 16) as u8);
    write.push((a >> 8) as u8);
    write.push(a as u8);
    write.extend_from_slice(data);
    bus.transact(&write, 0)?;
    Ok(())
}

/// Write-enable (`[0x06]`) and erase the entire chip (`[0xC7]`).
pub fn erase_chip(bus: &mut dyn SpiBus) -> Result<(), String> {
    write_enable(bus)?;
    bus.transact(&[0xC7], 0)?;
    Ok(())
}

/// Read back `data` from `addr` and return a readable first-mismatch error.
pub fn verify(bus: &mut dyn SpiBus, addr: usize, data: &[u8]) -> Result<(), String> {
    let actual = read(bus, addr, data.len())?;
    for (i, (&expected, &actual)) in data.iter().zip(actual.iter()).enumerate() {
        if expected != actual {
            return Err(format!(
                "校验失败 @ 0x{:08X}: 期望 0x{:02X}, 读到 0x{:02X}",
                addr + i,
                expected,
                actual
            ));
        }
    }
    Ok(())
}

/// Block-protect bits encoded as SR1 BP0..BP2 plus `0x20` for BP4 (SR2 bit 6)
/// when SR2 is valid (an all-`0xFF` SR2 read means the register does not
/// exist).
pub fn nor_bp_bits(sr1: u8, sr2: u8) -> u8 {
    (sr1 & BP_MASK_SR1)
        | if sr2 != 0xFF && (sr2 & 0x40) != 0 {
            0x20
        } else {
            0
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingBus {
        reply: Vec<u8>,
        seen: Vec<(Vec<u8>, usize)>,
    }

    impl SpiBus for RecordingBus {
        fn transact(&mut self, write: &[u8], read_len: usize) -> Result<Vec<u8>, String> {
            self.seen.push((write.to_vec(), read_len));
            Ok(self.reply.iter().copied().take(read_len).collect())
        }

        fn max_write(&self) -> usize {
            512
        }

        fn max_read(&self) -> usize {
            512
        }
    }

    #[test]
    fn read_uid_sends_the_4b_frame_and_returns_the_reply() {
        let uid = vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let mut bus = RecordingBus {
            reply: uid.clone(),
            seen: Vec::new(),
        };

        let got = read_uid(&mut bus, 8).expect("UID read");

        assert_eq!(got, uid);
        assert_eq!(bus.seen, vec![(vec![0x4B, 0, 0, 0, 0], 8)]);
    }

    #[test]
    fn read_uid_refuses_a_short_reply() {
        let mut bus = RecordingBus {
            reply: vec![0xFF; 4],
            seen: Vec::new(),
        };

        assert!(read_uid(&mut bus, 8).is_err());
    }

    #[test]
    fn nor_bp_bits_no_protection_returns_zero() {
        assert_eq!(nor_bp_bits(0x00, 0x00), 0);
        assert_eq!(nor_bp_bits(0xE3, 0x00), 0);
    }

    #[test]
    fn nor_bp_bits_masks_sr1_bp0_bp2() {
        assert_eq!(nor_bp_bits(0x04, 0x00), 0x04);
        assert_eq!(nor_bp_bits(0x08, 0x00), 0x08);
        assert_eq!(nor_bp_bits(0x10, 0x00), 0x10);
        assert_eq!(nor_bp_bits(0x1C, 0x00), BP_MASK_SR1);
        assert_eq!(nor_bp_bits(0xFF, 0x00), BP_MASK_SR1);
    }

    #[test]
    fn nor_bp_bits_adds_bp4_when_sr2_valid() {
        let sr1_bp = 0x04;
        assert_eq!(nor_bp_bits(sr1_bp, 0x40), 0x20 | sr1_bp);
        assert_eq!(nor_bp_bits(0x1C, 0x40), 0x20 | 0x1C);
        assert_eq!(nor_bp_bits(sr1_bp, 0x42), 0x20 | sr1_bp);
    }

    #[test]
    fn nor_bp_bits_ignores_sr2_ff() {
        assert_eq!(nor_bp_bits(0x1C, 0xFF), 0x1C);
        assert_eq!(nor_bp_bits(0x00, 0xFF), 0);
    }
}
