//! Serial flash commands issued through a target's SPI bridge.
//!
//! When a part exposes its external flash interface to the debug port, the
//! erase and program sequences are the ordinary serial flash ones: enable
//! writes, issue the command with a 24-bit address, then wait for the part to
//! clear its write-in-progress flag.
//!
//! The transfer itself is supplied by the caller rather than taken from a
//! particular adapter type. That keeps these sequences usable both where the
//! transport is called directly and where the same operation is routed through
//! a separate process.
//!
//! Nothing here knows about a specific chip beyond the command byte layout that
//! every part of this kind shares.

use crate::target::SwdError;

/// Read identification.
const CMD_READ_ID: u8 = 0x9F;
/// Read status register 1.
const CMD_READ_STATUS: u8 = 0x05;
/// Write enable.
const CMD_WRITE_ENABLE: u8 = 0x06;
/// Read data, with a 24-bit address.
const CMD_READ_DATA: u8 = 0x03;
/// Page program, with a 24-bit address.
const CMD_PAGE_PROGRAM: u8 = 0x02;
/// Erase a 4 KiB sector, with a 24-bit address.
const CMD_SECTOR_ERASE: u8 = 0x20;

/// Write-in-progress flag in status register 1.
const STATUS_BUSY: u8 = 0x01;

/// Largest single program operation these parts accept.
pub const PAGE_SIZE: usize = 256;
/// Smallest erasable unit of the common serial flash parts.
pub const SECTOR_SIZE: usize = 4096;

/// Moves bytes through a target's SPI bridge.
///
/// The arguments are the bytes to send, how many clocks to spend sending
/// nothing in between, and how many bytes to clock back. Chip select is held for
/// the whole exchange, so one call is one command.
pub type Bridge<'a> = &'a mut dyn FnMut(&[u8], usize, usize) -> Result<Vec<u8>, SwdError>;

/// A serial flash device reached through a target's SPI bridge.
pub struct SerialFlash<'a> {
    bridge: Bridge<'a>,
}

impl<'a> SerialFlash<'a> {
    pub fn new(bridge: Bridge<'a>) -> Self {
        Self { bridge }
    }

    fn transfer(&mut self, tx: &[u8], rx_len: usize) -> Result<Vec<u8>, SwdError> {
        (self.bridge)(tx, 0, rx_len)
    }

    /// The three identification bytes, which encode manufacturer, type and
    /// capacity in that order.
    pub fn read_id(&mut self) -> Result<[u8; 3], SwdError> {
        let bytes = self.transfer(&[CMD_READ_ID], 3)?;
        if bytes.len() < 3 {
            return Err(SwdError::new(
                "read id",
                format!("short reply: {} bytes", bytes.len()),
            ));
        }
        Ok([bytes[0], bytes[1], bytes[2]])
    }

    /// Capacity in bytes, derived from the identification's last byte.
    ///
    /// The byte holds the base-two logarithm of the capacity in bytes, so 0x18
    /// means sixteen megabytes.
    pub fn capacity_from_id(id: &[u8; 3]) -> usize {
        let exponent = id[2] as u32;
        if exponent > 32 {
            return 0;
        }
        1usize << exponent
    }

    pub fn read_status(&mut self) -> Result<u8, SwdError> {
        let bytes = self.transfer(&[CMD_READ_STATUS], 1)?;
        bytes
            .first()
            .copied()
            .ok_or_else(|| SwdError::new("read status", "empty reply"))
    }

    /// Wait until the part stops reporting a write in progress.
    ///
    /// Erase and program return immediately while the work continues, so every
    /// sequence has to wait here before issuing the next command.
    pub fn wait_ready(&mut self, attempts: usize) -> Result<(), SwdError> {
        for _ in 0..attempts {
            if self.read_status()? & STATUS_BUSY == 0 {
                return Ok(());
            }
        }
        Err(SwdError::new(
            "wait ready",
            format!("still busy after {attempts} polls"),
        ))
    }

    fn write_enable(&mut self) -> Result<(), SwdError> {
        self.transfer(&[CMD_WRITE_ENABLE], 0)?;
        Ok(())
    }

    /// Read `length` bytes starting at a flash-internal address.
    pub fn read(&mut self, address: u32, length: usize) -> Result<Vec<u8>, SwdError> {
        let mut command = vec![CMD_READ_DATA];
        command.extend_from_slice(&address.to_be_bytes()[1..]);
        self.transfer(&command, length)
    }

    /// Erase the sector containing an address.
    pub fn erase_sector(&mut self, address: u32) -> Result<(), SwdError> {
        self.write_enable()?;
        let mut command = vec![CMD_SECTOR_ERASE];
        command.extend_from_slice(&address.to_be_bytes()[1..]);
        self.transfer(&command, 0)?;
        self.wait_ready(10_000)
    }

    /// Program one page. The caller keeps the data within [`PAGE_SIZE`] and
    /// aligned to the page where the part requires it.
    pub fn program_page(&mut self, address: u32, data: &[u8]) -> Result<(), SwdError> {
        if data.is_empty() || data.len() > PAGE_SIZE {
            return Err(SwdError::new(
                "program page",
                format!("{} bytes is outside 1..={PAGE_SIZE}", data.len()),
            ));
        }
        self.write_enable()?;
        let mut command = vec![CMD_PAGE_PROGRAM];
        command.extend_from_slice(&address.to_be_bytes()[1..]);
        command.extend_from_slice(data);
        self.transfer(&command, 0)?;
        self.wait_ready(10_000)
    }

    /// Program an arbitrary run of bytes, splitting it across pages.
    ///
    /// A page program cannot cross a page boundary, so the run is cut at each
    /// boundary before being handed to the part.
    /// Program an arbitrary run of bytes, reporting progress as it goes.
    ///
    /// A whole part takes minutes, so a progress report is the difference
    /// between "working" and "hung".
    pub fn program(
        &mut self,
        address: u32,
        data: &[u8],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<(), SwdError> {
        let mut offset = 0usize;
        while offset < data.len() {
            let current = address + offset as u32;
            let room = PAGE_SIZE - (current as usize % PAGE_SIZE);
            let take = room.min(data.len() - offset);
            self.program_page(current, &data[offset..offset + take])?;
            offset += take;
            progress(offset, data.len());
        }
        Ok(())
    }

    /// Erase every sector needed to cover a run of bytes.
    /// Erase every sector covered by a run of bytes, reporting progress.
    pub fn erase_range(
        &mut self,
        address: u32,
        length: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<(), SwdError> {
        let mut offset = 0usize;
        while offset < length {
            let current = address + offset as u32;
            self.erase_sector(current)?;
            offset += SECTOR_SIZE - (current as usize % SECTOR_SIZE);
            progress(offset.min(length), length);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Records the commands a sequence issues and answers status polls with a
    /// scripted value, so the shapes can be checked without a device.
    #[derive(Clone, Default)]
    struct Recorder {
        commands: Rc<RefCell<Vec<Vec<u8>>>>,
        busy_polls: Rc<RefCell<u32>>,
    }

    impl Recorder {
        /// Run a sequence against this recorder and return the commands it sent.
        ///
        /// The log lives outside the borrow so it can be inspected afterwards.
        fn run<T>(&self, script: impl FnOnce(&mut SerialFlash<'_>) -> T) -> (T, Vec<Vec<u8>>) {
            let commands = Rc::clone(&self.commands);
            let busy = Rc::clone(&self.busy_polls);
            let mut bridge = move |tx: &[u8], _dummy: usize, rx: usize| {
                commands.borrow_mut().push(tx.to_vec());
                if tx.first() == Some(&CMD_READ_STATUS) {
                    // Report busy for the scripted number of polls, then idle.
                    let mut left = busy.borrow_mut();
                    let status = if *left > 0 {
                        *left -= 1;
                        STATUS_BUSY
                    } else {
                        0
                    };
                    return Ok(vec![status; rx.max(1)]);
                }
                Ok(vec![0u8; rx])
            };
            let mut flash = SerialFlash::new(&mut bridge);
            let outcome = script(&mut flash);
            let logged = self.commands.borrow().clone();
            (outcome, logged)
        }
    }

    fn crc_commands(commands: &[Vec<u8>], opcode: u8) -> Vec<Vec<u8>> {
        commands
            .iter()
            .filter(|command| command.first() == Some(&opcode))
            .cloned()
            .collect()
    }

    #[test]
    fn capacity_comes_from_the_last_identification_byte() {
        // The third byte is the base two logarithm of the size in bytes, so 0x18
        // is sixteen megabytes. This part reports 20 40 18 and is expected to be
        // sixteen megabytes, which is the check that pinned the rule down.
        assert_eq!(
            SerialFlash::capacity_from_id(&[0x20, 0x40, 0x18]),
            16 * 1024 * 1024
        );
        assert_eq!(
            SerialFlash::capacity_from_id(&[0xEF, 0x40, 0x17]),
            8 * 1024 * 1024
        );
        assert_eq!(
            SerialFlash::capacity_from_id(&[0xEF, 0x40, 0x14]),
            1024 * 1024
        );
    }

    #[test]
    fn an_absurd_capacity_is_reported_as_zero() {
        // A shift past the width of the result is not a size, and treating it as
        // one would have the caller walk off the end of the device.
        assert_eq!(SerialFlash::capacity_from_id(&[0x00, 0x00, 0xFF]), 0);
        assert_eq!(SerialFlash::capacity_from_id(&[0x00, 0x00, 0x21]), 0);
    }

    #[test]
    fn the_sector_size_is_the_smallest_unit_these_parts_erase() {
        assert_eq!(SECTOR_SIZE, 4096);
        assert_eq!(PAGE_SIZE, 256);
    }

    #[test]
    fn an_erase_enables_writes_then_issues_the_sector_command() {
        let recorder = Recorder::default();
        let (outcome, commands) = recorder.run(|flash| flash.erase_sector(0x00FF_F000));
        assert!(outcome.is_ok());
        assert_eq!(commands[0], vec![CMD_WRITE_ENABLE]);
        assert_eq!(commands[1], vec![CMD_SECTOR_ERASE, 0xFF, 0xF0, 0x00]);
    }

    #[test]
    fn a_program_run_is_cut_at_page_boundaries() {
        let recorder = Recorder::default();
        let data = vec![0xA5u8; 600];
        let (outcome, commands) =
            recorder.run(|flash| flash.program(0x0000_0100, &data, &mut |_, _| {}));
        assert!(outcome.is_ok());

        // The command is one opcode byte and a three byte address, then the data.
        // Starting 0x100 into a page leaves 0x100 to the boundary, then a whole
        // page, then the remainder: three page programs.
        let programs = crc_commands(&commands, CMD_PAGE_PROGRAM);
        assert_eq!(programs.len(), 3);
        assert_eq!(programs[0].len(), 4 + 256);
        assert_eq!(programs[1].len(), 4 + 256);
        assert_eq!(programs[2].len(), 4 + 88);
    }

    #[test]
    fn a_program_run_is_always_preceded_by_write_enable() {
        let recorder = Recorder::default();
        let (outcome, commands) =
            recorder.run(|flash| flash.program(0, &[0x5Au8; 256], &mut |_, _| {}));
        assert!(outcome.is_ok());
        assert_eq!(commands[0], vec![CMD_WRITE_ENABLE]);
        assert_eq!(commands[1][0], CMD_PAGE_PROGRAM);
    }

    #[test]
    fn an_oversized_page_program_is_refused_before_anything_is_sent() {
        let recorder = Recorder::default();
        let oversized = vec![0u8; PAGE_SIZE + 1];
        let (outcome, commands) = recorder.run(|flash| flash.program_page(0, &oversized));
        assert!(outcome.is_err());
        assert!(
            commands.is_empty(),
            "a rejected size must not reach the device"
        );
    }

    #[test]
    fn waiting_reports_failure_when_the_part_stays_busy() {
        let recorder = Recorder::default();
        *recorder.busy_polls.borrow_mut() = 100;
        let (outcome, _) = recorder.run(|flash| flash.wait_ready(3));
        assert!(outcome.is_err());
    }

    #[test]
    fn waiting_returns_once_the_part_clears_the_busy_flag() {
        let recorder = Recorder::default();
        let (outcome, _) = recorder.run(|flash| flash.wait_ready(3));
        assert!(outcome.is_ok());
    }

    #[test]
    fn erasing_a_range_covers_every_sector_it_touches() {
        let recorder = Recorder::default();
        // Starting mid-sector, 5000 bytes spans two sectors.
        let (outcome, commands) =
            recorder.run(|flash| flash.erase_range(0x1000, 5000, &mut |_, _| {}));
        assert!(outcome.is_ok());
        let erases = crc_commands(&commands, CMD_SECTOR_ERASE);
        assert_eq!(erases.len(), 2);
        assert_eq!(erases[0][1..], [0x00, 0x10, 0x00]);
        assert_eq!(erases[1][1..], [0x00, 0x20, 0x00]);
    }
}
