//! Run every STM32 family's flash mechanism against a model of the part.
//!
//! No adapter, no probe and no silicon: the family parameters this build
//! carries are fed to a part that answers at the register addresses the family
//! names, and the erase and program paths in
//! [`upt_devices::stm32_flash`] run against it unchanged. Each family is erased,
//! programmed and read back, its capacity register is read, and its second bank
//! is addressed the way its own data says it should be.
//!
//! The model is a statement about what a part does, not a recording of what the
//! driver does. It decodes the control word the way a controller would, keeps
//! its own sector map built from the family's numbers, and stores what the core
//! routine asks it to store. A divergence between the two is the point of the
//! run: the driver has to reach the same map the part has, and the bytes it
//! asked for have to be the bytes the part ended up holding.
//!
//! Usage:
//!   cargo run --example flash_model_check -- [--chiplib PATH] [--only DEVICE_ID]
//!
//! The exit status is non-zero when a family that could be described was driven
//! and did not come out as its own data says it should. A family the data does
//! not describe is reported as skipped, with what is missing, and does not fail
//! the run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use upt_chipdb::{Chiplib, FamilyRecord};
use upt_devices::stm32_flash::{
    BankOption, FamilyBanks, FamilyControl, FlashFamily, FlashRegisters, InternalFlash,
    Stm32Controller,
};
use upt_devices::target::{SwdError, TargetAccess};

/// Where a part's flash starts, as the model holds it.
const FLASH_BASE: u32 = 0x0800_0000;
/// The two pairs of values the Lx block takes to open its control register and
/// its program memory (``).
const LX_PE_KEY1: u32 = 0x89AB_CDEF;
const LX_PE_KEY2: u32 = 0x0203_0405;
const LX_PRG_KEY1: u32 = 0x8C9D_AEBF;
const LX_PRG_KEY2: u32 = 0x1314_1516;

/// The routine that stores one halfword, `STRH R1,[R0]` then `BKPT 0`.
const ROUTINE_HALFWORD: u32 = 0xBE00_8001;
/// The routine that stores one word, `STR R1,[R0]` then `BKPT 0`.
const ROUTINE_WORD: u32 = 0xBE00_6001;

/// One sector a part erased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Erase {
    /// Offset of the sector from the part's flash base.
    offset: u32,
    /// Bytes in the sector.
    size: u32,
    /// Which of the part's register blocks armed the operation.
    block: usize,
}

/// One store the part's core made into its own flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Store {
    address: u32,
    value: u32,
    bytes: usize,
}

/// The state of one flash controller block.
#[derive(Debug, Clone, Copy)]
struct Block {
    registers: FlashRegisters,
    control: u32,
    status: u32,
    /// Lock bits still set. The Lx block has two, the others one.
    locks: u32,
    /// Whether the unlock sequence has been completed.
    unlocked: bool,
    first_key: bool,
    /// Whether the program memory's own pair of keys has been written.
    program_key_done: bool,
    /// Where the address register was left, for a block that has one.
    address_register: Option<u32>,
    /// Whether the block is armed to accept programming stores.
    programming: bool,
    /// Whether the control register has selected an erase that the write of
    /// zero to the page's first word will carry out.
    erase_armed: bool,
    /// Status reads still to be answered with the busy flag before the
    /// completion flag is offered, so the wait path sees a running operation.
    busy_reads: u32,
}

impl Block {
    fn new(registers: FlashRegisters) -> Self {
        Self {
            // A controller comes out of reset locked, and refusing to report
            // anything else would let an unlock sequence that never ran look
            // like one that did. The position of the lock is the block's: on
            // the blocks that take a sector number in the control register it
            // is not bit 7, which is part of that number.
            control: registers.lock_bit,
            registers,
            status: 0,
            locks: registers.lock_bit,
            unlocked: false,
            first_key: false,
            program_key_done: false,
            address_register: None,
            programming: false,
            erase_armed: false,
            busy_reads: 0,
        }
    }

    /// What a finished operation leaves in the status register.
    ///
    /// The position is the block's, not a shared one: it is where that
    /// controller reports completion, and zero on a block that reports a
    /// finished operation by clearing a busy flag instead of setting one. A
    /// fixed bit here would have the part latch a bit the block puts a
    /// programming error at, and the driver would read a completed erase as a
    /// failed one.
    fn completion(&self) -> u32 {
        self.registers.completion_bit
    }
}

/// A part, as far as the erase and program paths can tell.
///
/// Every number here comes from the family record or from the parts the library
/// files under the same device id; nothing is filled in from another family.
struct Part {
    capacity_kb: u32,
    /// Smallest sector with the part configured as one bank.
    page_single: u32,
    /// Smallest sector with both banks enabled.
    page_dual: u32,
    /// Whether this part is in the two-bank arrangement.
    two_banks: bool,
    /// Whether one erase unit covers a bank at one size.
    sector_uniform: bool,
    /// Control bit that names the second bank, zero when none is described.
    bank_select: u32,
    size_reg: u32,
    option: Option<BankOption>,
    /// The word the option register answers with.
    option_word: u32,
    blocks: Vec<Block>,
    flash: Vec<u8>,
    /// Everything that is not flash: SRAM, the option word, a call's arguments.
    words: HashMap<u32, u32>,
    core_halted: bool,
    pending: u32,
    argument_address: u32,
    argument_value: u32,
    routine_at: u32,
    // What the run observed, for the checks below.
    erases: Vec<Erase>,
    stores: Vec<Store>,
    reads: Vec<u32>,
    writes: Vec<(u32, u32)>,
    /// What the model itself found wrong with what it was asked to do: a sector
    /// that does not exist, a store while programming was not armed, a store
    /// past the end of the part. These are the model refusing to play along, and
    /// each is a failure of the operation rather than of the data.
    violations: Vec<String>,
}

impl Part {
    fn bytes(&self) -> u32 {
        self.capacity_kb * 1024
    }

    fn smallest_sector(&self) -> u32 {
        if self.two_banks {
            self.page_dual
        } else {
            self.page_single
        }
    }

    /// Bytes in one bank of this part.
    fn bank_bytes(&self) -> u32 {
        self.bytes() / if self.two_banks { 2 } else { 1 }
    }

    /// Sectors in one bank, sized the way one erase unit is described.
    fn sectors_per_bank(&self) -> u32 {
        match self.sector_uniform {
            true => self.bank_bytes() / self.smallest_sector(),
            false => {
                let rule = self.stepped();
                let mut index = 0;
                while rule.offset_at(index) < self.bank_bytes() {
                    index += 1;
                }
                index
            }
        }
    }

    fn stepped(&self) -> Stepped {
        Stepped {
            largest: self.smallest_sector() * 8,
        }
    }

    /// The sector a bank holds at `index`, as an offset in that bank and a size.
    fn sector(&self, bank: u32, index: u32) -> Option<(u32, u32)> {
        let per_bank = self.sectors_per_bank();
        if index >= per_bank {
            return None;
        }
        let start = if self.sector_uniform {
            index * self.smallest_sector()
        } else {
            self.stepped().offset_at(index)
        };
        if start >= self.bank_bytes() {
            return None;
        }
        let size = if self.sector_uniform {
            self.smallest_sector()
        } else {
            self.stepped().size_at(index).min(self.bank_bytes() - start)
        };
        Some((bank * self.bank_bytes() + start, size))
    }

    /// Every sector the part has, in address order.
    fn sectors(&self) -> Vec<(u32, u32)> {
        let banks = if self.two_banks { 2 } else { 1 };
        let mut out = Vec::new();
        for bank in 0..banks {
            for index in 0..self.sectors_per_bank() {
                if let Some(sector) = self.sector(bank, index) {
                    out.push(sector);
                }
            }
        }
        out
    }

    /// The sector that holds an offset from the part's flash base.
    fn sector_holding(&self, offset: u32) -> Option<(u32, u32)> {
        self.sectors()
            .into_iter()
            .find(|(start, size)| offset >= *start && offset < start + size)
    }

    /// Which block answers at an address, if the address is one of its
    /// registers.
    fn block_at(&self, address: u32, register: impl Fn(&FlashRegisters) -> u32) -> Option<usize> {
        self.blocks
            .iter()
            .position(|block| register(&block.registers) == address)
    }

    /// The offset of an address in the part's flash, when it is in it.
    fn flash_offset(&self, address: u32) -> Option<u32> {
        let offset = address.checked_sub(FLASH_BASE)?;
        (offset < self.bytes()).then_some(offset)
    }

    /// The block that serves a flash address: the second one above the boundary
    /// its description names, when it names one.
    fn serving_block(&self, address: u32) -> usize {
        if self.blocks.len() > 1 && address >= FLASH_BASE + self.bank_bytes() {
            1
        } else {
            0
        }
    }

    fn wipe(&mut self, offset: u32, size: u32, block: usize) {
        let from = offset as usize;
        let to = (offset + size) as usize;
        if to > self.flash.len() {
            self.violations.push(format!(
                "an erase of {size} bytes at 0x{:08X} runs past the part",
                FLASH_BASE + offset
            ));
            return;
        }
        for byte in &mut self.flash[from..to] {
            *byte = 0xFF;
        }
        self.erases.push(Erase {
            offset,
            size,
            block,
        });
    }

    /// Carry out the operation the block was just armed with.
    ///
    /// The control word is read the way a controller reads it: the operation
    /// selects are the low bits, the sector number is above them, and the bank
    /// is either a bit of its own or part of the number, depending on where the
    /// description put it. A word that selects no erase is not an erase.
    fn start(&mut self, index: usize) {
        let block = self.blocks[index];
        let control = block.control;
        let registers = block.registers;
        if !block.unlocked {
            self.violations
                .push(format!("block {index} was started while it was locked"));
            return;
        }
        if control & registers.page_erase == 0 {
            self.violations.push(format!(
                "block {index} was started with control 0x{control:08X}, which selects no erase"
            ));
            return;
        }
        let target = if registers.page_in_control {
            let separate = self.bank_select != 0
                && self.bank_select >= (1 << 3) * self.sectors_per_bank().max(1);
            let bank_bit = if separate {
                control & self.bank_select != 0
            } else {
                false
            };
            let field = if separate {
                control & !self.bank_select
            } else {
                control
            };
            // Where the number starts is the block's, not a fixed bit: the
            // blocks this model was written for put it at bit 3, and the H7
            // parts move it to 6 or 8 with the rest of the word
            // (``, `:227`).
            let number = (field >> registers.page_shift) & 0xFFF;
            // A part whose banks have a block each names the bank by the block
            // that armed the operation, and its number counts from that bank's
            // first sector: the two bases are how the reference selects it
            // (``, `:906-909`).
            let by_block = self.blocks.len() > 1 && self.bank_select == 0;
            let bank = if by_block {
                index as u32
            } else if bank_bit || number >= self.sectors_per_bank() {
                1
            } else {
                0
            };
            let local = if by_block || separate || number < self.sectors_per_bank() {
                number
            } else {
                // The bank is part of the number: the second bank's sectors
                // restart at zero above the first bank's last one.
                number - self.sectors_per_bank()
            };
            match self.sector(bank, local) {
                Some(sector) => Some(sector),
                None => {
                    self.violations.push(format!(
                        "block {index} was asked to erase sector {number}, and one bank has {}",
                        self.sectors_per_bank()
                    ));
                    None
                }
            }
        } else {
            match block.address_register {
                Some(address) => match self.flash_offset(address) {
                    Some(offset) => self.sector_holding(offset),
                    None => {
                        self.violations.push(format!(
                            "block {index} names 0x{address:08X}, which is not in the part's flash"
                        ));
                        None
                    }
                },
                None => {
                    self.violations.push(format!(
                        "block {index} was started with no page address: this controller has \
                         no register for one"
                    ));
                    None
                }
            }
        };
        let Some((offset, size)) = target else {
            return;
        };
        self.wipe(offset, size, index);
        let busy = u32::from(registers.busy_mask != 0);
        if let Some(block) = self.blocks.get_mut(index) {
            block.status |= block.completion();
            block.busy_reads = busy;
            block.control &= !registers.start_bit;
        }
    }

    /// Run the routine the core was handed at the address it was sent to.
    fn run_routine(&mut self) {
        let routine = self
            .words
            .get(&self.routine_at)
            .copied()
            .unwrap_or(0xFFFF_FFFF);
        let (bytes, mask) = match routine {
            ROUTINE_HALFWORD => (2usize, 0xFFFFu32),
            ROUTINE_WORD => (4, 0xFFFF_FFFF),
            other => {
                self.violations.push(format!(
                    "the core was handed 0x{other:08X} at 0x{:08X}, which is not a store followed \
                     by a breakpoint",
                    self.routine_at
                ));
                self.core_halted = true;
                return;
            }
        };
        let address = self.argument_address;
        let index = self.serving_block(address);
        if !self.blocks[index].programming {
            self.violations.push(format!(
                "a {bytes} byte store at 0x{address:08X} ran while block {index} was not armed for \
                 programming"
            ));
            self.core_halted = true;
            return;
        }
        match self.flash_offset(address) {
            Some(offset) if address.is_multiple_of(bytes as u32) => {
                for step in 0..bytes {
                    let value = (self.argument_value >> (8 * step)) & mask & 0xFF;
                    self.flash[offset as usize + step] = value as u8;
                }
                self.stores.push(Store {
                    address,
                    value: self.argument_value,
                    bytes,
                });
                let registers = self.blocks[index].registers;
                if let Some(block) = self.blocks.get_mut(index) {
                    block.status |= block.completion();
                    block.busy_reads = u32::from(registers.busy_mask != 0);
                }
            }
            Some(_) => self.violations.push(format!(
                "a {bytes} byte store was placed at 0x{address:08X}, which is not on its boundary"
            )),
            None => self.violations.push(format!(
                "a store was placed at 0x{address:08X}, which is not in the part's flash"
            )),
        }
        self.core_halted = true;
    }
}

/// The stepped sector rule, as the part applies it: four of an eighth of the
/// largest, one of half of it, then the largest.
struct Stepped {
    largest: u32,
}

impl Stepped {
    const SMALL: u32 = 4;

    fn size_at(&self, index: u32) -> u32 {
        if index < Self::SMALL {
            self.largest / 8
        } else if index == Self::SMALL {
            self.largest / 2
        } else {
            self.largest
        }
    }

    fn offset_at(&self, index: u32) -> u32 {
        let small = self.size_at(0);
        if index <= Self::SMALL {
            return index * small;
        }
        Self::SMALL * small + self.size_at(Self::SMALL) + (index - Self::SMALL - 1) * self.largest
    }
}

impl TargetAccess for Part {
    fn read(&mut self, address: u32) -> Result<u32, SwdError> {
        self.reads.push(address);
        if let Some(index) = self.block_at(address, |registers| registers.status) {
            let block = self.blocks[index];
            if block.busy_reads > 0 {
                self.blocks[index].busy_reads -= 1;
                return Ok(block.registers.busy_mask & !block.completion());
            }
            return Ok(block.status);
        }
        if let Some(index) = self.block_at(address, |registers| registers.control) {
            let block = self.blocks[index];
            return Ok(if block.unlocked {
                block.control & !block.registers.lock_bit
            } else {
                block.control | block.registers.lock_bit
            });
        }
        if self.block_at(address, |registers| registers.key).is_some() {
            return Ok(0);
        }
        if let Some(option) = self.option {
            if option.register == address {
                return Ok(self.option_word);
            }
        }
        if address == self.size_reg & !3 {
            // The part answers one halfword and the register holds it at the
            // address the family names.
            let halfword = self.capacity_kb & 0xFFFF;
            return Ok(if self.size_reg & 2 == 0 {
                halfword
            } else {
                halfword << 16
            });
        }
        if let Some(offset) = self.flash_offset(address) {
            let offset = (offset & !3) as usize;
            if offset + 4 <= self.flash.len() {
                return Ok(u32::from_le_bytes([
                    self.flash[offset],
                    self.flash[offset + 1],
                    self.flash[offset + 2],
                    self.flash[offset + 3],
                ]));
            }
        }
        Ok(self.words.get(&address).copied().unwrap_or(0))
    }

    fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError> {
        self.writes.push((address, value));
        if let Some(index) = self.block_at(address, |registers| registers.key) {
            let registers = self.blocks[index].registers;
            let block = &mut self.blocks[index];
            if registers.program_key.is_some() {
                // The block's pair clears PELOCK and the program memory's pair
                // clears PRGLOCK (``, `:1092-1128`).
                if value == LX_PE_KEY1 {
                    block.first_key = true;
                } else if value == LX_PE_KEY2 && block.first_key {
                    block.locks &= !(1 << 0);
                }
            } else if value == 0x4567_0123 {
                block.first_key = true;
            } else if value == 0xCDEF_89AB && block.first_key {
                block.locks = 0;
            }
            block.unlocked = block.locks == 0;
            if block.unlocked && registers.program_select == 0 {
                block.programming = true;
            }
            return Ok(());
        }
        if let Some(index) = self
            .blocks
            .iter()
            .position(|block| block.registers.program_key == Some(address))
        {
            let registers = self.blocks[index].registers;
            let block = &mut self.blocks[index];
            if value == LX_PRG_KEY1 {
                block.program_key_done = true;
            } else if value == LX_PRG_KEY2 && block.program_key_done {
                block.locks &= !(1 << 1);
            }
            block.unlocked = block.locks == 0;
            if block.unlocked && registers.program_select == 0 {
                block.programming = true;
            }
            return Ok(());
        }
        if let Some(index) = self.block_at(address, |registers| registers.control) {
            let registers = self.blocks[index].registers;
            let block = &mut self.blocks[index];
            block.control = value & !registers.lock_bit;
            if registers.program_select != 0 {
                block.programming = value & registers.program_select != 0;
            }
            // A block whose erase is carried out by the page's first word is
            // armed here and started by that write, not by a control bit.
            if registers.erase_by_first_word && value & registers.page_erase != 0 {
                block.erase_armed = true;
            }
            let starts = value & registers.start_bit != 0;
            if starts {
                self.start(index);
            }
            return Ok(());
        }
        if let Some(index) = self.block_at(address, |registers| registers.clear) {
            // The completion and error flags are cleared by writing them back.
            // Which register takes that write is the block's: every block this
            // model described before the H7 parts clears through its status
            // register, and the H7 blocks answer at `ICR/CCR` instead
            // (``, `:71`, written at `:414`).
            let block = &mut self.blocks[index];
            block.status &= !(value & (block.completion() | block.registers.error_mask));
            return Ok(());
        }
        if let Some(index) = self
            .blocks
            .iter()
            .position(|block| block.registers.address == Some(address))
        {
            self.blocks[index].address_register = Some(value);
            return Ok(());
        }
        // A block whose erase is carried out by the page's first word starts
        // the operation with that write: the word names the page, and the value
        // written is not what lands in the flash (``).
        if let Some(offset) = self.flash_offset(address) {
            let index = self.serving_block(address);
            if self.blocks[index].erase_armed {
                self.blocks[index].erase_armed = false;
                match self.sector_holding(offset) {
                    Some((start, size)) => {
                        self.wipe(start, size, index);
                        let registers = self.blocks[index].registers;
                        let completion = self.blocks[index].completion();
                        self.blocks[index].status |= completion;
                        self.blocks[index].busy_reads = u32::from(registers.busy_mask != 0);
                    }
                    None => self.violations.push(format!(
                        "an erase was started at 0x{address:08X}, which is not in a sector of \
                         the part"
                    )),
                }
                return Ok(());
            }
        }
        if Some(address) == self.option.map(|option| option.register) {
            self.option_word = value;
            return Ok(());
        }
        if address == 0xE000_EDF8 {
            self.pending = value;
            return Ok(());
        }
        if address == 0xE000_EDF4 {
            match value & 0xFFFF {
                register if register == u32::from(upt_devices::target::CORE_R0) => {
                    self.argument_address = self.pending;
                }
                register if register == u32::from(upt_devices::target::CORE_R1) => {
                    self.argument_value = self.pending;
                }
                register if register == u32::from(upt_devices::target::CORE_PC) => {
                    self.routine_at = self.pending;
                }
                _ => {}
            }
            return Ok(());
        }
        if address == 0xE000_EDF0 {
            self.core_halted = false;
            self.run_routine();
            return Ok(());
        }
        self.words.insert(address, value);
        Ok(())
    }

    fn halt_core(&mut self) -> Result<(), SwdError> {
        self.core_halted = true;
        Ok(())
    }

    fn resume_core(&mut self) -> Result<(), SwdError> {
        self.core_halted = false;
        Ok(())
    }

    fn reset_core(&mut self) -> Result<(), SwdError> {
        Ok(())
    }

    fn core_halted(&mut self) -> Result<bool, SwdError> {
        Ok(self.core_halted)
    }
}

/// What one family came out as.
enum Outcome {
    Pass { note: String },
    Skip { reason: String },
    Fail { reason: String },
}

impl Outcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Pass { .. } => "PASS",
            Self::Skip { .. } => "SKIP",
            Self::Fail { .. } => "FAIL",
        }
    }

    fn note(&self) -> &str {
        match self {
            Self::Pass { note } => note,
            Self::Skip { reason } => reason,
            Self::Fail { reason } => reason,
        }
    }
}

/// The flash parameters a family carries, as the driver is described by them.
struct Description {
    family: FlashFamily,
    page: u32,
    capacity_kb: u32,
    /// Where the capacity came from, for the report.
    capacity_from: &'static str,
}

/// The parts the library files under a device id, for a family whose erase unit
/// and capacity come from the part rather than from the family.
struct PartClass {
    capacity_kb: u32,
    page: u32,
}

fn part_class(library: &Chiplib, record: &FamilyRecord) -> Option<PartClass> {
    let mut best: Option<PartClass> = None;
    for chip in library.find_all_by_id(&record.device_id) {
        let (Some(page), Some(size)) = (chip.attr_u32("page"), chip.attr_u64("size")) else {
            continue;
        };
        if page == 0 || size == 0 {
            continue;
        }
        let capacity_kb = u32::try_from(size / 1024).ok()?;
        let larger = match best.as_ref() {
            Some(best) => capacity_kb > best.capacity_kb,
            None => true,
        };
        if larger {
            best = Some(PartClass { capacity_kb, page });
        }
    }
    best
}

/// Build the description the driver is driven by, from the family's numbers.
///
/// This is the same construction the operation path performs from a family
/// description: every number is required and a zero that has no meaning is
/// refused by name, so a family the data does not describe never reaches a
/// register.
fn describe(library: &Chiplib, record: &FamilyRecord) -> Result<Description, String> {
    let (page, capacity_kb, capacity_from) = if record.page > 0 && record.max_flash_kb > 0 {
        (record.page, record.max_flash_kb, "the family record")
    } else if record.page_per_model() {
        let class = part_class(library, record).ok_or_else(|| {
            "the family leaves its erase unit and capacity to the part \
             (`page_source = model`), and no part filed under this device id carries \
             both `page` and `size`"
                .to_string()
        })?;
        (
            record.page.max(class.page),
            record.max_flash_kb.max(class.capacity_kb),
            "the parts filed under this device id",
        )
    } else if record.max_flash_kb > 0 {
        (record.page, record.max_flash_kb, "the family record")
    } else if record.page > 0 {
        return Err(format!(
            "the record carries no capacity (`max_flash_kb`), and the erase map is filled \
             into the part's capacity: {} bytes of smallest sector is not enough to place it",
            record.page
        ));
    } else {
        return Err(
            "the record carries neither a capacity (`max_flash_kb`) nor an erase unit \
             (`page`), so a part of this family cannot be described"
                .to_string(),
        );
    };
    let page_dual = if record.page_dual > 0 {
        record.page_dual
    } else {
        page
    };
    let family = FlashFamily::from_numbers(
        Some(record.controller),
        Some(record.regs_base),
        Some(u32::from(record.block)),
        Some(record.sr_bsy_mask),
        Some(record.sr_error_mask),
        Some(record.cr_page_erase),
    )
    .map_err(|error| error.to_string())?;
    let option = (record.optr_dual_bit != 0).then_some(BankOption {
        register: record.optr_reg,
        dual_bit: record.optr_dual_bit,
        small_bit: record.optr_dual_bit_small,
        dual_bit_clear: record.optr_dual_bit_clear,
        dual_above_kb: record.dual_above_kb,
    });
    let family = family
        .with_banks(FamilyBanks {
            page_single: page,
            page_dual,
            banks: if record.two_banks() { 2 } else { 1 },
            regs_base_dual_offset: record.regs_base_dual_offset,
            size_reg: record.size_reg,
            max_capacity_kb: capacity_kb,
            option,
            bank_select: record.cr_bker,
            sector_uniform: record.sector_uniform,
        })
        .map_err(|error| error.to_string())?;
    // A family whose controller computes the whole control word hands the
    // positions it is built from to the driver. The record carries them, and a
    // family that does not carry them is driven by the controller's fixed bits,
    // which is what every family but the parts that compute one does.
    let family = if record.control_encoded {
        family.with_control(FamilyControl {
            start_bit: record.cr_start_bit,
            page_shift: record.cr_page_shift,
            psize: record.cr_psize,
            completion_bit: record.cr_completion_bit,
            program: record.cr_program,
            key: record.regs_key,
            status: record.regs_status,
            control: record.regs_control,
            clear: record.regs_clear,
        })
    } else {
        family
    };
    Ok(Description {
        family,
        page,
        capacity_kb,
        capacity_from,
    })
}

/// The word a part in this arrangement answers with at its option register.
///
/// The arrangement is a property of the part, so the word is set to say the
/// arrangement the family record claims. A family whose largest parts are
/// always two-bank says so with a capacity rule instead of the bit, and the word
/// is then whatever that rule leaves it free to be.
fn option_word(description: &Description, two_banks: bool) -> u32 {
    let Some(option) = description.family.bank_option else {
        return 0;
    };
    let bit =
        if option.small_bit == 0 || description.capacity_kb == description.family.max_capacity_kb {
            option.dual_bit
        } else {
            option.small_bit
        };
    if bit >= 32 {
        return 0;
    }
    let set = if option.dual_bit_clear {
        !two_banks
    } else {
        two_banks
    };
    if set {
        1 << bit
    } else {
        0
    }
}

fn part(description: &Description) -> Part {
    let registers = description.family.registers();
    let two_banks = description.family.banks > 1;
    let blocks = vec![Block::new(registers)];
    let mut part = Part {
        capacity_kb: description.capacity_kb,
        page_single: description.family.page_single,
        page_dual: description.family.page_dual,
        two_banks,
        sector_uniform: description.family.sector_uniform,
        bank_select: description.family.bank_select,
        size_reg: description.family.size_reg,
        option: description.family.bank_option,
        option_word: option_word(description, two_banks),
        blocks,
        flash: vec![0xFF; (description.capacity_kb as usize) * 1024],
        words: HashMap::new(),
        core_halted: false,
        pending: 0,
        argument_address: 0,
        argument_value: 0,
        routine_at: 0,
        erases: Vec::new(),
        stores: Vec::new(),
        reads: Vec::new(),
        writes: Vec::new(),
        violations: Vec::new(),
    };
    // The second block answers where the description puts it. A family that
    // names its second bank with a control bit has one block for both, which is
    // what the empty list below means.
    if two_banks {
        let offset = description.family.regs_base_dual_offset;
        if offset != 0 {
            // The second block is the same family's, so it builds its control
            // word the same way: a block that lost the description would arm
            // no operation at all, and the wait on it would never finish.
            let second = FlashRegisters::from_family_numbers(
                description.family.controller,
                description.family.regs_base + offset,
                description.family.sr_bsy_mask,
                description.family.sr_error_mask,
                description.family.cr_page_erase,
                description.family.control,
            );
            part.blocks.push(Block::new(second));
        }
    }
    part
}

/// Run one family against the model.
fn check(library: &Chiplib, record: &FamilyRecord) -> Outcome {
    let description = match describe(library, record) {
        Ok(description) => description,
        Err(reason) => {
            return Outcome::Skip {
                reason: format!("the description is refused when it is built: {reason}"),
            }
        }
    };
    let registers = description.family.registers();
    // A controller that takes no page in its control register and has no
    // register for the page's address has no way to be told which page to
    // erase. That is the description, not the part, and it is reported before
    // anything is driven because the refusal is what the operation path does.
    // A block that erases by writing the page's first word names the page with
    // that write, so it needs neither of the other two.
    if !registers.page_in_control && registers.address.is_none() && !registers.erase_by_first_word {
        return Outcome::Skip {
            reason: "the erase path cannot name a page: this controller takes no page \
                     number in its control register, has no address register, and does \
                     not erase by writing the page's first word"
                .to_string(),
        };
    }
    if registers.start_bit == 0 && !registers.erase_by_first_word {
        return Outcome::Skip {
            reason: "the erase path cannot start an operation: this description carries no \
                     start bit, and the controller builds its whole control word per part"
                .to_string(),
        };
    }
    let geometry = match description.family.erase_geometry() {
        Ok(geometry) => geometry,
        Err(error) => {
            return Outcome::Skip {
                reason: format!("the erase map cannot be described: {error}"),
            }
        }
    };
    let second = match description.family.second_bank() {
        Ok(second) => second,
        Err(error) => {
            return Outcome::Skip {
                reason: format!("the second bank cannot be placed: {error}"),
            }
        }
    };
    let mut part = part(&description);
    let capacity_bytes = part.bytes();

    // The capacity register is read the way a caller would read it, and has to
    // answer what the family says the family's largest part holds.
    let read = match part.read(description.family.size_reg & !3) {
        Ok(word) => word,
        Err(error) => {
            return Outcome::Fail {
                reason: format!("the capacity register could not be read: {error}"),
            }
        }
    };
    let reported = if description.family.size_reg & 2 == 0 {
        read & 0xFFFF
    } else {
        read >> 16
    };
    if reported != description.capacity_kb {
        return Outcome::Fail {
            reason: format!(
                "the capacity register reports {reported} KiB and the family describes \
                 {} KiB",
                description.capacity_kb
            ),
        };
    }

    // Each phase keeps its own handle on the part, so what the part ended up
    // holding can be inspected between them.
    let erased = {
        let mut flash = InternalFlash::new(&mut part, registers, description.page as usize);
        flash.set_erase_geometry(geometry);
        flash.set_second_bank(second);
        match flash.erase_range(FLASH_BASE, capacity_bytes as usize, &mut |_, _| {}) {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("the erase failed: {error}")),
        }
    };
    if let Err(reason) = erased {
        return Outcome::Fail { reason };
    }
    if let Some(violation) = part.violations.first() {
        return Outcome::Fail {
            reason: violation.clone(),
        };
    }
    let expected = part.sectors();
    let mut covered: Vec<(u32, u32)> = part.erases.iter().map(|e| (e.offset, e.size)).collect();
    covered.sort_unstable();
    let mut expected_sorted = expected.clone();
    expected_sorted.sort_unstable();
    if covered != expected_sorted {
        return Outcome::Fail {
            reason: format!(
                "the erase covered {} sectors and the part has {}: {}",
                covered.len(),
                expected.len(),
                first_difference(&covered, &expected_sorted)
            ),
        };
    }

    // Program a run into the last sector and read it back. The bytes go in
    // through the core routine, so what lands is what the part stored, not what
    // the driver asked for.
    let block = usize::from(record.block);
    let (offset, size) = match expected.last() {
        Some(sector) => *sector,
        None => {
            return Outcome::Fail {
                reason: "the part describes no sector".to_string(),
            }
        }
    };
    let length = size.min((2 * block as u32).max(64)).max(block as u32);
    let address = FLASH_BASE + offset;
    let data: Vec<u8> = (0..length)
        .map(|index| ((index * 37) ^ 0x5A) as u8)
        .collect();
    let programmed = {
        let mut flash = InternalFlash::new(&mut part, registers, description.page as usize);
        flash.set_erase_geometry(geometry);
        flash.set_second_bank(second);
        flash.set_program_width(block);
        match flash.program_via_core(address, &data, &mut |_, _| {}) {
            Ok(()) => Ok(()),
            Err(error) => Err(format!("programming failed: {error}")),
        }
    };
    if let Err(reason) = programmed {
        return Outcome::Fail { reason };
    }
    if let Some(violation) = part.violations.first() {
        return Outcome::Fail {
            reason: violation.clone(),
        };
    }
    let at = offset as usize;
    if part.flash[at..at + data.len()] != data[..] {
        return Outcome::Fail {
            reason: format!("the part holds different bytes than were written at 0x{address:08X}"),
        };
    }
    let mut readback = Vec::with_capacity(data.len());
    for word in 0..data.len() / 4 {
        match part.read(address + (word as u32) * 4) {
            Ok(value) => readback.extend_from_slice(&value.to_le_bytes()),
            Err(error) => {
                return Outcome::Fail {
                    reason: format!("the part could not be read back: {error}"),
                }
            }
        }
    }
    if readback != data {
        return Outcome::Fail {
            reason: "the bytes read back differ from the bytes written".to_string(),
        };
    }

    let mut note = String::new();
    if geometry.is_some() {
        if !part.reads.contains(&(description.family.size_reg & !3)) {
            return Outcome::Fail {
                reason: "the erase never read the capacity register the family names".to_string(),
            };
        }
    } else {
        note.push_str("no erase-time capacity read: the family leaves the erase unit to the part");
    }

    // The second bank: its own block, a control bit of the erase, or a family
    // nothing names and the driver refuses by name.
    if let Some(bank) = second {
        let before = part.writes.len();
        let outcome = {
            let mut flash = InternalFlash::new(&mut part, registers, description.page as usize);
            flash.set_erase_geometry(geometry);
            flash.set_second_bank(second);
            flash.erase_page(bank.starts_at)
        };
        match (bank.registers.is_some(), bank.named_by_control_bit) {
            (true, _) => match outcome {
                Ok(()) => {
                    let armed = part.erases.last().map(|erase| erase.block);
                    if armed != Some(1) {
                        return Outcome::Fail {
                            reason: format!(
                                "the second bank was erased through block {armed:?}, and its \
                                 description moves the operation to a block of its own"
                            ),
                        };
                    }
                    note.push_str(if note.is_empty() { "" } else { ", " });
                    note.push_str("second bank through its own register block");
                }
                Err(error) => {
                    return Outcome::Fail {
                        reason: format!(
                            "the second bank has a block of its own and was not erased: {error}"
                        ),
                    }
                }
            },
            (false, true) => match outcome {
                Ok(()) => {
                    let armed = part.writes[before..]
                        .iter()
                        .find(|(address, _)| *address == registers.control)
                        .map(|(_, value)| *value)
                        .unwrap_or(0);
                    let names_bank = armed & description.family.bank_select != 0
                        || (armed >> 3) >= part.sectors_per_bank();
                    if !names_bank {
                        return Outcome::Fail {
                            reason: format!(
                                "the second bank was erased with control 0x{armed:08X}, which \
                                 names no bank"
                            ),
                        };
                    }
                    note.push_str(if note.is_empty() { "" } else { ", " });
                    note.push_str("second bank named by a control bit");
                }
                Err(error) => {
                    return Outcome::Fail {
                        reason: format!(
                            "the second bank is named by a control bit and was not erased: \
                             {error}"
                        ),
                    }
                }
            },
            (false, false) => match outcome {
                Ok(()) => {
                    return Outcome::Fail {
                        reason: "the second bank was erased although nothing describes how"
                            .to_string(),
                    }
                }
                Err(error) => {
                    if !error.detail.contains("regs_base_dual_offset") {
                        return Outcome::Fail {
                            reason: format!(
                                "the second bank was refused, and not by name: {error}"
                            ),
                        };
                    }
                    if part.writes.len() != before {
                        return Outcome::Fail {
                            reason: "the second bank was refused only after the bus was touched"
                                .to_string(),
                        };
                    }
                    note.push_str(if note.is_empty() { "" } else { ", " });
                    note.push_str("second bank refused by name: no block and no control bit");
                }
            },
        }
    } else {
        note.push_str(if note.is_empty() { "" } else { ", " });
        note.push_str("one bank");
    }
    if note.is_empty() {
        note.push_str("erase, program and readback agree with the part's own map");
    }
    if description.capacity_from != "the family record" {
        note.push_str(&format!("; capacity from {}", description.capacity_from));
    }
    Outcome::Pass { note }
}

/// The first place two sector lists disagree, for a message.
fn first_difference(left: &[(u32, u32)], right: &[(u32, u32)]) -> String {
    for (index, (left, right)) in left.iter().zip(right.iter()).enumerate() {
        if left != right {
            return format!(
                "at sector {index}: 0x{:08X}+{} against 0x{:08X}+{}",
                FLASH_BASE + left.0,
                left.1,
                FLASH_BASE + right.0,
                right.1
            );
        }
    }
    format!("the first {} agree", left.len().min(right.len()))
}

/// The library's family table, wherever the build put it.
fn find_chiplib(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("{} is not a file", path.display()))
        };
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.extend(cwd.ancestors().map(Path::to_path_buf));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.extend(dir.ancestors().map(Path::to_path_buf));
        }
    }
    for root in &roots {
        let candidate = root.join("build").join("chipdb").join("chiplib.bin");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    for root in &roots {
        let candidate = root.join("chiplib.bin");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(
        "no chiplib.bin was found. Build one with\n  npm run chipdb:build\n\
         (writes build/chipdb/chiplib.bin), or name one with --chiplib <path>"
            .to_string(),
    )
}

fn controller_name(record: &FamilyRecord) -> String {
    match Stm32Controller::from_code(record.controller) {
        Some(Stm32Controller::F1) => "f1".to_string(),
        Some(Stm32Controller::F2) => "f2".to_string(),
        Some(Stm32Controller::Lx) => "lx".to_string(),
        Some(Stm32Controller::L4) => "l4".to_string(),
        Some(Stm32Controller::H7) => "h7".to_string(),
        None => format!("code {}", record.controller),
    }
}

/// What a family's erase map is, in the few words the table has room for.
fn geometry_note(library: &Chiplib, record: &FamilyRecord) -> String {
    if record.page > 0 && record.sector_uniform {
        return format!("uniform {} B", record.page);
    }
    if record.page > 0 {
        return format!("stepped {}..{} B", record.page, record.page * 8);
    }
    // The family leaves the erase unit to the part, so the number here is the
    // one the parts filed under this device id carry.
    match part_class(library, record) {
        Some(class) => format!("part entry, {} B", class.page),
        None => "the part's own entry".to_string(),
    }
}

fn main() -> ExitCode {
    let mut chiplib = None;
    let mut only = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--chiplib" => chiplib = arguments.next(),
            "--only" => only = arguments.next(),
            "--help" | "-h" => {
                println!(
                    "flash_model_check [--chiplib PATH] [--only DEVICE_ID]\n\n\
                     Runs every STM32 family's erase and program path against a model of the\n\
                     part, and reports PASS, SKIP or FAIL for each."
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }
    let path = match find_chiplib(chiplib.as_deref()) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let library = match Chiplib::load_bin(&path.to_string_lossy()) {
        Ok(library) => library,
        Err(error) => {
            eprintln!("{} could not be read: {error}", path.display());
            return ExitCode::from(2);
        }
    };
    let families = library.families();
    if families.is_empty() {
        eprintln!(
            "{} carries no family table; the build that wrote it described no family",
            path.display()
        );
        return ExitCode::from(2);
    }
    println!(
        "{}: {} families, {} parts\n",
        path.display(),
        families.len(),
        library.entry_count()
    );
    let mut rows = Vec::new();
    let mut counts = (0u32, 0u32, 0u32);
    for record in families {
        if let Some(wanted) = &only {
            if !wanted
                .trim_start_matches("0x")
                .eq_ignore_ascii_case(record.device_id.trim_start_matches('0'))
            {
                continue;
            }
        }
        let outcome = check(&library, record);
        match outcome {
            Outcome::Pass { .. } => counts.0 += 1,
            Outcome::Skip { .. } => counts.1 += 1,
            Outcome::Fail { .. } => counts.2 += 1,
        }
        rows.push((
            format!("0x{}", record.device_id),
            controller_name(record),
            record.block.to_string(),
            geometry_note(&library, record),
            if record.two_banks() { "2" } else { "1" }.to_string(),
            outcome,
        ));
    }
    println!(
        "{:<8} {:<6} {:<5} {:<21} {:<6} {:<7} what was run",
        "device", "ctrl", "step", "erase unit", "banks", "result"
    );
    for (device, controller, step, geometry, banks, outcome) in &rows {
        println!(
            "{:<8} {:<6} {:<5} {:<21} {:<6} {:<6} {}",
            device,
            controller,
            step,
            geometry,
            banks,
            outcome.label(),
            outcome.note()
        );
    }
    println!(
        "\n{} families: {} passed, {} skipped, {} failed",
        rows.len(),
        counts.0,
        counts.1,
        counts.2
    );
    let verified = families
        .iter()
        .filter(|family| family.verified_on_hardware())
        .count();
    println!(
        "{verified} of {} families record a check on a part",
        families.len()
    );
    if counts.2 > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part below its family's largest capacity divides at half of its own
    /// flash. The family record only knows the largest part, so a boundary taken
    /// from the record would arm the first bank's block for an address that the
    /// part keeps in its second bank.
    ///
    /// The family reaches 1024 KiB; this part reports 768, which puts its second
    /// bank at 384 KiB. Erasing 448 KiB is therefore second-bank flash.
    #[test]
    fn a_part_below_its_family_maximum_erases_through_the_second_block() {
        let family = FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(0x0000_0001),
            Some(0x0000_0014),
            Some(0x0000_0002),
        )
        .expect("the F1 block")
        .with_banks(FamilyBanks {
            page_single: 2048,
            page_dual: 2048,
            banks: 2,
            regs_base_dual_offset: 0x40,
            size_reg: 0x1FFF_F7E0,
            max_capacity_kb: 1024,
            option: None,
            bank_select: 0,
            sector_uniform: true,
        })
        .expect("the entry is complete");
        let description = Description {
            family,
            page: 2048,
            capacity_kb: 768,
            capacity_from: "the part",
        };
        let registers = description.family.registers();
        let second = description
            .family
            .second_bank()
            .expect("the boundary is a number")
            .expect("two banks");
        let second_registers = second.registers.expect("a block of its own");
        let first_address = registers
            .address
            .expect("the F1 block has an address register");
        let second_address = second_registers
            .address
            .expect("the second block has one too");

        let mut part = part(&description);
        let page = FLASH_BASE + 448 * 1024;
        {
            let mut flash = InternalFlash::new(&mut part, registers, description.page as usize);
            flash.set_capacity_register(description.family.size_reg, 1024);
            flash.set_second_bank(Some(second));
            let outcome = flash.erase_page(page);
            assert!(outcome.is_ok(), "{outcome:?}");
        }

        assert!(
            part.writes
                .iter()
                .any(|(at, value)| *at == second_address && *value == page),
            "the second block's address register takes {page:08X}: {:08X?}",
            part.writes
        );
        assert!(
            part.writes.iter().all(|(at, _)| *at != first_address),
            "the first block took nothing: {:08X?}",
            part.writes
        );
    }
}
