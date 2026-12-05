//! Programming a part's internal flash through its debug port.
//!
//! Unlike the external flash of a part that exposes an SPI bridge, an internal
//! flash is behind a controller that the part itself provides: unlock it, tell
//! it what to erase or program, start the operation, then wait for it to finish.
//! The sequence has to run while the part is halted, which is what the debug
//! port is for.
//!
//! The register layout differs between controllers: the base of the block, the
//! order of the registers inside it, and which of them exist at all. Every
//! register is therefore described by its own absolute address, and a
//! controller's addresses come from its own row of a table rather than from one
//! offset added to the base. Only rows checked against a reference are listed;
//! adding one is a matter of giving each of its registers an offset.

use crate::target::SwdError;
use crate::target::{
    TargetAccess, CORE_PC, CORE_R0, CORE_R1, DCRDR, DCRSR, DCRSR_WRITE, DHCSR, DHCSR_ENABLE,
    DHCSR_KEY,
};
use std::borrow::Cow;

/// Where a family keeps its flash controller.
///
/// Every field that names a register holds the absolute address of that
/// register, because the controllers do not agree on the base, on the order of
/// the registers within the block, or on which of them exist. The F1 block is
/// key at +0x04, status at +0x0C, control at +0x10 and address at +0x14; the F2
/// block keeps those first three and has no address register; the L4 block is
/// key at +0x08, status at +0x10 and control at +0x14; the H7 block is key at
/// +0x04, control at +0x0C and status at +0x10, so its status and control
/// registers trade places; and the Lx block keeps its control register at +0x04,
/// its key at +0x0C and its status at +0x18.
#[derive(Debug, Clone, Copy)]
pub struct FlashRegisters {
    /// Key register, where the two unlock values are written in order.
    pub key: u32,
    /// Status register, holding the busy flag and the error flags.
    pub status: u32,
    /// Control register, holding the operation selects and the start bit.
    pub control: u32,
    /// Address register, where the page address is placed for an erase.
    ///
    /// Present on the F1 block only: the F2, L4 and H7 blocks take the page or
    /// sector number in the control register, and the Lx block starts an erase
    /// by writing the page's first word.
    pub address: Option<u32>,
    /// Second key register, where a block keeps the program memory's unlock
    /// values apart from its own.
    ///
    /// The Lx block unlocks in two steps: the block's two values go to `PEKEYR`
    /// and the program memory's two to `PRGKEYR` (``), and the
    /// second pair is what clears `PRGLOCK` (``). Every other
    /// block takes one pair at one register.
    pub program_key: Option<u32>,
    /// Offset from the control register to the second one, where a family has
    /// the operation select and the start bit in separate registers.
    pub second_control: Option<u32>,
    /// Whether the page number goes into the control register.
    ///
    /// The two arrangements are not interchangeable. On the older layout the
    /// page is identified by writing its address to the address register, and
    /// the bits above the operation selects are not page number at all — one of
    /// them is the start bit, so encoding a page there starts an erase of
    /// whatever the address register happens to hold.
    pub page_in_control: bool,
    /// Whether an erase is started by writing the page's first word rather than
    /// by a bit of the control register.
    ///
    /// The Lx block arms the erase by writing `PROG|ERASE` to its control
    /// register and then writes zero to the first word of the page
    /// (``); that write is what starts the operation, so
    /// there is no start bit to set and no register for the page address.
    pub erase_by_first_word: bool,
    /// Bit that starts an erase. Not the same on every controller: 6 on the older
    /// ones and 16 on the F2/F4/F7 block, so it travels with the registers. Zero
    /// where the operation is started by something other than a control bit.
    pub start_bit: u32,
    /// Control bits that select programming, zero on a block that takes the
    /// store without one.
    ///
    /// Bit 0 on the F1, F2 and L4 blocks. The Lx block programs a word by
    /// writing it to the flash once the program memory is unlocked and needs no
    /// select at all (``); the H7 block's select belongs to a
    /// control word computed per part and is not described here.
    pub program_select: u32,
    /// Status bits that are set while the controller is working.
    ///
    /// Zero for a description that carries no busy signal; the wait then watches
    /// the completion bit only, which is what [`FlashRegisters::f1`] does. A
    /// family description fills this in, because the bit that reports a running
    /// operation is not at the same position on every controller.
    pub busy_mask: u32,
    /// Status bit that is set once an operation has finished, zero where the
    /// block names none.
    ///
    /// Travels with the controller for the same reason the start bit does. The
    /// F1 block reports completion at bit 5, but that position belongs to a
    /// programming alignment error on the F2 and L4 blocks, and the F2 block
    /// names no completion flag at all: it reports a finished operation by
    /// clearing the busy flag, which `busy_mask` above already describes.
    pub completion_bit: u32,
    /// Bit of the control register that reports the controller as locked.
    ///
    /// The F1 block keeps it at bit 7, but the control word the F2 and L4 blocks
    /// take carries sector numbers from bit 3 upwards, so bit 7 is part of a
    /// sector number there and a fixed position would read a locked controller
    /// as unlocked.
    pub lock_bit: u32,
    /// Status bits that mean the last operation failed.
    pub error_mask: u32,
    /// Control bits that select a page or sector erase.
    pub page_erase: u32,
    /// Register the latched flags are written back to.
    ///
    /// Equal to [`status`](Self::status) where the status register is itself
    /// write-to-clear, which is every block this driver described before the H7
    /// parts. The H7 blocks keep a register of their own for it: the flags are
    /// acknowledged at `ICR/CCR`, `0x14` above the classic block's base and
    /// `0x28` above the one the H7R/S parts present (``, `:71`),
    /// while the flag the wait polls is read from `SR` at `0x10` (`:54`) or,
    /// on those parts, from `ISR` at `0x24` (`:74`, `:377-380`).
    pub clear: u32,
    /// Where the sector or page number starts in the control register.
    ///
    /// Three on the blocks whose word the F2 and L4 drivers write, and the
    /// position the erase path used before a family could describe its own
    /// word. The H7 families do not share one: the parts that keep the whole
    /// word as the driver builds it put the number at bit 8
    /// (``), and the ones whose encoder masks the parallelism
    /// field out put it at bit 6 (`:227`).
    pub page_shift: u32,
    /// Parallelism bits the erase asks the controller for.
    ///
    /// Zero where the block has no such field, and zero on the H7 parts whose
    /// encoding masks it out of the word (``): the erase still
    /// asks those parts for a 64 bit step (`:612`), and the answer is a word
    /// with no parallelism in it.
    pub psize: u32,
}

impl FlashRegisters {
    /// The layout used by the F1 family, checked against the reference manual.
    ///
    /// The masks are the constants this driver has always used: the
    /// end-of-operation bit reports completion, and no busy mask is carried
    /// because the poll below reads that bit instead. An operation that names
    /// no family therefore behaves exactly as it did before family data could
    /// travel with one.
    pub const fn f1() -> Self {
        Self {
            key: 0x4002_2004,
            status: 0x4002_200C,
            control: 0x4002_2010,
            address: Some(0x4002_2014),
            program_key: None,
            second_control: None,
            // The page is given by its address, not by a number in the control
            // register.
            page_in_control: false,
            erase_by_first_word: false,
            start_bit: CONTROL_START,
            program_select: CONTROL_PROGRAM,
            busy_mask: 0,
            completion_bit: STATUS_END_OF_OPERATION,
            lock_bit: CONTROL_LOCK,
            error_mask: STATUS_ERRORS,
            page_erase: CONTROL_PAGE_ERASE,
            clear: 0x4002_200C,
            page_shift: CONTROL_PAGE_SHIFT,
            psize: 0,
        }
    }
}

const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;

/// The two values that unlock the Lx block's control register.
///
/// They go to `PEKEYR` and clear `PELOCK` (``, written at
/// `:1092-1098`).
const LX_PE_KEY1: u32 = 0x89AB_CDEF;
const LX_PE_KEY2: u32 = 0x0203_0405;

/// The two values that unlock the Lx program memory.
///
/// They go to `PRGKEYR` and clear `PRGLOCK` (``, written at
/// `:1113-1118`).
const LX_PRG_KEY1: u32 = 0x8C9D_AEBF;
const LX_PRG_KEY2: u32 = 0x1314_1516;

/// Start bit on the older controllers, which begins an erase.
const CONTROL_START: u32 = 1 << 6;

/// The routine that writes one halfword: `STRH R1,[R0]` then `BKPT 0`.
///
/// The store is encoding T1 of the Thumb halfword store, `1000 0 imm5 Rn Rt`,
/// with imm5 = 0, Rn = R0 and Rt = R1, which gives `0x8001`; the breakpoint is
/// `1011 1110 imm8` with imm8 = 0, which gives `0xBE00` and stops the core so
/// the caller can see the result. A reference loader's bytes use the same field
/// split: `0x8026` there is `STRH r6,[r4]`.
const ROUTINE_HALFWORD: u32 = 0xBE00_8001;

/// The routine that writes one word: `STR R1,[R0]` then `BKPT 0`.
///
/// The store is encoding T1 of the Thumb immediate-offset store,
/// `0110 0 imm5 Rn Rt`, where bit 11 clear selects the store rather than the
/// load form, and imm5 = 0, Rn = R0, Rt = R1, which gives `0x6001`. One 32-bit
/// register carries the whole value, so a step of four bytes needs nothing
/// wider. A reference loader's bytes carry the same split: `86 67` there is
/// `STR r6,[r0,#0x78]`, and `42 f8 04 7b` is `STR.W r7,[r2],#4` — a whole
/// register into memory, with writeback, which is the same operation with the
/// address advancing by itself.
const ROUTINE_WORD: u32 = 0xBE00_6001;

/// One programming step: how many bytes it covers and the store that delivers
/// them.
///
/// The part takes this many bytes in one operation, so the width decides the
/// store and the stride together. Keeping the two in one value is what lets the
/// write path be a single loop instead of one loop per width.
///
/// A step of two or four bytes is one store, handed over in one go. A wider step
/// is a group of word stores — eight bytes is two of them, sixteen is four and
/// thirty-two is eight — that the controller accepts and completes as one
/// operation.
#[derive(Debug, Clone, Copy)]
struct ProgramStep {
    /// Bytes one step covers, which is also its stride through the run.
    bytes: usize,
    /// The two instruction routine the core runs, storing R1 to the address in
    /// R0 and stopping on a breakpoint.
    routine: u32,
}

impl ProgramStep {
    /// The step a width asks for.
    ///
    /// Two bytes is the halfword store and four the word store. A wider step is
    /// that many bytes delivered in word stores, because the core has one
    /// register's worth of value to give per hand-over and the controller
    /// accepts the group as one operation regardless of how it arrives. Any
    /// other width is not offered here: the write path refuses it by name
    /// rather than serving it with a store that covers a different number of
    /// bytes.
    fn for_width(width: usize) -> Option<Self> {
        match width {
            2 => Some(Self {
                bytes: 2,
                routine: ROUTINE_HALFWORD,
            }),
            4 | 8 | 16 | 32 => Some(Self {
                bytes: width,
                routine: ROUTINE_WORD,
            }),
            _ => None,
        }
    }

    /// Bytes one hand-over to the core delivers.
    ///
    /// The halfword store carries two. Every wider step is delivered in word
    /// stores, the same value the four byte step hands over, so a step is always
    /// a whole number of them.
    fn store_bytes(self) -> usize {
        if self.bytes == 2 {
            2
        } else {
            4
        }
    }

    /// How many hand-overs deliver one step.
    fn stores(self) -> usize {
        self.bytes / self.store_bytes()
    }

    /// What one hand-over is called in a message.
    fn store_name(self) -> &'static str {
        if self.bytes == 2 {
            "halfword"
        } else {
            "word"
        }
    }

    /// What one step is called when a run is not a whole number of them.
    ///
    /// A wider step names its own width, so the message says which multiple the
    /// run has to be a whole number of.
    fn step_name(self) -> Cow<'static, str> {
        match self.bytes {
            2 | 4 => Cow::Borrowed(self.store_name()),
            bytes => Cow::Owned(format!("{bytes} byte step")),
        }
    }
}

/// The value for one step, taken little endian out of the run.
///
/// A step is at most a word, so its value fits in one core register, which is
/// how it reaches the routine: R1 for the store, R0 for the address.
fn step_value(data: &[u8], offset: usize, bytes: usize) -> u32 {
    data[offset..offset + bytes]
        .iter()
        .enumerate()
        .fold(0u32, |value, (index, byte)| {
            value | (u32::from(*byte) << (8 * index))
        })
}

/// Which flash controller a family carries.
///
/// The families differ by mechanism, not by numbers: where the start bit sits,
/// whether the page is named by its address or by a number in the control
/// register, and how wide one programming step is. Five controllers cover the
/// twelve series, so the differences are implemented five times rather than
/// twelve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stm32Controller {
    /// F0, F1, F3: halfword programming, page erase by address, start bit 6.
    F1,
    /// F2, F4, F7: halfword programming, sector erase by number, start bit 16.
    F2,
    /// L0, L1: halfword programming; a page is erased by writing its first word,
    /// so the block has no register that takes a page address.
    Lx,
    /// L4 and the families folded into its driver: quad-word programming.
    L4,
    /// H7 and H7RS: programming width per family, control register encoded per
    /// part rather than by fixed bits.
    H7,
}

impl Stm32Controller {
    /// Bit that starts an erase.
    ///
    /// This is the field that made a shared register description wrong: the bit
    /// is 6 on F0/F1/F3 and 16 on F2/F4/F7, so a description that assumed one
    /// position would start an erase of whatever the address register happened
    /// to hold on the other family.
    pub const fn start_bit(self) -> u32 {
        match self {
            Self::F1 => 1 << 6,
            Self::F2 | Self::L4 => 1 << 16,
            // The Lx block has no start bit: the erase is carried out by the
            // write of zero to the page's first word (``).
            Self::Lx => 0,
            // H7 computes the whole control word per part; the bit is not
            // reachable through this description and must not be guessed.
            Self::H7 => 0,
        }
    }

    /// Whether an erase is started by writing the page's first word.
    ///
    /// Only the Lx block works this way: its control register selects the
    /// operation, and the write of zero to the page's first word carries it out
    /// (``).
    pub const fn erases_by_first_word(self) -> bool {
        matches!(self, Self::Lx)
    }

    /// Control bits that select programming.
    ///
    /// Bit 0 on the blocks this driver arms with a select. Zero on the Lx block,
    /// which takes the store itself once its program memory is unlocked
    /// (``), and on the H7 block, whose select belongs to a
    /// control word computed per part.
    pub const fn program_select(self) -> u32 {
        match self {
            Self::F1 | Self::F2 | Self::L4 => CONTROL_PROGRAM,
            Self::Lx | Self::H7 => 0,
        }
    }

    /// Whether the page is identified by a number in the control register
    /// rather than by an address in the address register.
    pub const fn page_in_control(self) -> bool {
        matches!(self, Self::F2 | Self::L4 | Self::H7)
    }

    /// Bit the status register sets when an operation has finished.
    ///
    /// Zero where the block names no such flag. The F1 block puts it at 5
    /// (``), and the F2 and L4 blocks put a programming alignment
    /// error there instead (``, ``), so a fixed
    /// position would read a finished erase as a failed one on those two. The
    /// L4 block reports completion at bit 0 (``), the Lx block at
    /// bit 1 (``). The F2 block names no flag: its operations
    /// finish by clearing the busy flag at bit 16 (``, waited on
    /// at `:289`), which the family's busy mask already describes.
    ///
    /// The H7 controller names none either, and for the same reason: the block
    /// reports a finished operation by clearing its queue-busy flag
    /// (``, waited on at `:389-402`), and only the H7R/S parts
    /// latch an end-of-operation flag, which is that family's own bit 16
    /// (`:100`, read from `ISR` at `:379`).
    pub const fn completion_bit(self) -> u32 {
        match self {
            Self::F1 => STATUS_END_OF_OPERATION,
            Self::F2 => 0,
            Self::Lx => 1 << 1,
            Self::L4 => 1 << 0,
            Self::H7 => 0,
        }
    }

    /// Bit of the control register that reports the controller as locked.
    ///
    /// Per controller for the same reason as the rest of the block: the older
    /// block keeps the lock at bit 7 (``), but bit 7 is part of a
    /// sector number in the control word the F2 and L4 blocks take, so checking
    /// it there would call a locked part unlocked and skip the two unlock keys
    /// (``, ``). The H7 block keeps its lock at bit 0
    /// (``). The Lx block has two: `PELOCK` at bit 0 and `PRGLOCK`
    /// at bit 1 (``), and both have to be clear before the
    /// program memory can be written (`:1108`, `:1128`).
    pub const fn lock_bit(self) -> u32 {
        match self {
            Self::F1 => CONTROL_LOCK,
            Self::F2 | Self::L4 => 1 << 31,
            Self::Lx => (1 << 0) | (1 << 1),
            Self::H7 => 1 << 0,
        }
    }

    /// Whether the controller needs a whole-word encode instead of fixed bits.
    pub const fn encodes_control_per_part(self) -> bool {
        matches!(self, Self::H7)
    }

    /// The controller a family's numeric code names.
    ///
    /// The codes are what the library writes into its family table: the order
    /// the variants are declared in above. A code outside that range is not a
    /// layout this driver can build, so it is refused rather than mapped to a
    /// neighbour.
    pub const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::F1),
            1 => Some(Self::F2),
            2 => Some(Self::Lx),
            3 => Some(Self::L4),
            4 => Some(Self::H7),
            _ => None,
        }
    }
}

/// How a family's part builds the control word, when its controller encodes the
/// whole word rather than exposing fixed bits.
///
/// The H7 controller has no fixed start bit (`` names one, but the
/// encoder moves it): a part's erase word is assembled as
/// `selects | parallelism | sector << shift`, and the encoder decides whether
/// the start bit stays where it is and whether the parallelism field survives
/// (`:214-217`, `:219-228`). Two such encoders are in use, one per group of
/// parts, so the numbers travel rather than being picked from a controller
/// enum: a family with the numbers wrong erases the wrong sector, and a guess
/// here is not something the erase sequence can recover from.
///
/// The block's offsets travel with them because the parts do not agree on where
/// their registers are either: the parts that report through `SR` keep their
/// flags-acknowledge register at `0x14` (`:54-56`), and the parts that report
/// through `ISR` keep status at `0x24` and the acknowledge register at `0x28`
/// (`:71`, `:74`).
///
/// Every number is a complete description rather than a patch on the
/// controller's row: a zero is a described absence, and a bit position of 32 or
/// more is not a bit of a control word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilyControl {
    /// Bit position that starts the operation.
    pub start_bit: u8,
    /// Bit position the sector number starts at.
    pub page_shift: u8,
    /// Parallelism bits the word carries, zero where the encoding drops them.
    pub psize: u32,
    /// Status bit that reports a finished operation, zero where the block
    /// reports it by clearing its busy flag.
    pub completion_bit: u8,
    /// The whole control word that selects programming.
    pub program: u32,
    /// Offset of the key register from the family's register base.
    pub key: u8,
    /// Offset of the status register, read to wait for an operation.
    pub status: u8,
    /// Offset of the control register, written to select and start one.
    pub control: u8,
    /// Offset of the register the latched flags are written back to.
    pub clear: u8,
}

impl FamilyControl {
    /// One bit of a 32 bit control or status word, or zero for a position that
    /// names none.
    ///
    /// Zero is not a bit position here: a description that carries no
    /// completion flag says so with zero, and a start bit at position zero is
    /// not something these blocks have. A record read from a file is free to
    /// carry anything else, and shifting by 32 or more is not an answer: it
    /// aborts the process that hosts this code.
    const fn mask(position: u8) -> u32 {
        if position == 0 || position >= 32 {
            0
        } else {
            1 << position
        }
    }
}

/// One family's flash parameters, all of them carried by data.
///
/// Nothing here is derived from a device id at run time: the values come from
/// the family table that ships with the library. A family with a missing field
/// must be refused rather than filled in with a plausible default.
#[derive(Debug, Clone, Copy)]
pub struct FamilyParams {
    pub controller: Stm32Controller,
    /// Base of the flash register block.
    pub regs_base: u32,
    /// Erase unit with the part configured as one bank.
    pub page_single: u32,
    /// Erase unit with both banks enabled; equal to `page_single` when the
    /// family has no such choice.
    pub page_dual: u32,
    /// Where the part reports its flash size. Not diagnostics: the size decides
    /// the page size on the families that split by capacity.
    pub size_reg: u32,
    /// Bytes written per programming step: 2 for the halfword controllers,
    /// 16 or 32 for H7.
    pub block: u32,
}

/// One family's parameters with every field present, as read from a table that
/// could have been incomplete.
///
/// The caller builds this from data and gets an error naming the missing field,
/// so a half-described family is refused instead of programmed through
/// defaults.
pub fn family_params(
    controller: Option<Stm32Controller>,
    regs_base: Option<u32>,
    page_single: Option<u32>,
    page_dual: Option<u32>,
    size_reg: Option<u32>,
    block: Option<u32>,
) -> Result<FamilyParams, SwdError> {
    let missing = |field: &'static str| SwdError::new("family", format!("missing {field}"));
    Ok(FamilyParams {
        controller: controller.ok_or_else(|| missing("controller"))?,
        regs_base: regs_base.ok_or_else(|| missing("regs_base"))?,
        page_single: page_single.ok_or_else(|| missing("page_single"))?,
        page_dual: page_dual.ok_or_else(|| missing("page_dual"))?,
        size_reg: size_reg.ok_or_else(|| missing("size_reg"))?,
        block: block.ok_or_else(|| missing("block"))?,
    })
}

/// The four register offsets of one controller's block.
///
/// One row per controller, because the blocks are not one layout with a register
/// moved: four of the five have no address register at all, the Lx block keeps
/// its control register where the F1 block keeps its key, and the L4 block moves
/// its key above that. Each row was read from the reference driver for its block
#[derive(Debug, Clone, Copy)]
struct BlockOffsets {
    key: u32,
    status: u32,
    control: u32,
    /// The offset of the register the latched flags are written back to, which
    /// is the status register itself on every block that clears through it.
    clear: u32,
    /// The offset of the address register, `None` where the block has no such
    /// register.
    address: Option<u32>,
    /// The offset of the program memory's key register, `None` where the block
    /// unlocks its program memory with the same pair as the block itself.
    program_key: Option<u32>,
}

impl BlockOffsets {
    /// The row a controller is described by.
    ///
    /// The address is `None` where the block has no register for the page
    /// address: borrowing another row's address would put the page number where
    /// nothing reads it and then start an erase of whatever that register held.
    const fn of(controller: Stm32Controller) -> Self {
        match controller {
            // KEYR, :34 SR, :35 CR, :36 AR. The status register
            // is write-to-clear (`:80`), so it acknowledges its own flags.
            Stm32Controller::F1 => Self {
                key: 0x04,
                status: 0x0C,
                control: 0x10,
                clear: 0x0C,
                address: Some(0x14),
                program_key: None,
            },
            // KEYR, :132 SR, :133 CR; the register at +0x14 is
            // the option word, not an address.
            Stm32Controller::F2 => Self {
                key: 0x04,
                status: 0x0C,
                control: 0x10,
                clear: 0x0C,
                address: None,
                program_key: None,
            },
            // PECR, :31 PEKEYR, :34 SR; the program memory's keys
            // go to PRGKEYR at :32.
            Stm32Controller::Lx => Self {
                key: 0x0C,
                status: 0x18,
                control: 0x04,
                clear: 0x18,
                address: None,
                program_key: Some(0x10),
            },
            // KEYR, :189 SR, :190 CR.
            Stm32Controller::L4 => Self {
                key: 0x08,
                status: 0x10,
                control: 0x14,
                clear: 0x10,
                address: None,
                program_key: None,
            },
            // KEYR, :54 SR, :55 CR, and the flags are written
            // back to ICR/CCR at :56 rather than to the status register. The
            // parts that report through `ISR` answer at other offsets, which
            // their families carry in a control description of their own.
            Stm32Controller::H7 => Self {
                key: 0x04,
                status: 0x10,
                control: 0x0C,
                clear: 0x14,
                address: None,
                program_key: None,
            },
        }
    }
}

impl FlashRegisters {
    /// Build the register description from a family's data.
    ///
    /// The four addresses come from the row for that controller, and no row is
    /// derived from another: an F1 description and an L4 description differ in
    /// the key, the status and the control address, and only the F1 one has an
    /// address register.
    ///
    /// These parameters carry no masks, so the description names no busy signal
    /// and keeps the error and page erase bits this driver has always used; a
    /// family that travels with its own numbers uses
    /// [`from_numbers`](Self::from_numbers) instead. The completion flag still
    /// comes from the controller, because the position it sits at is a property
    /// of the block rather than of the family.
    pub const fn from_family(params: &FamilyParams) -> Self {
        Self::from_numbers(
            params.controller,
            params.regs_base,
            0,
            STATUS_ERRORS,
            CONTROL_PAGE_ERASE,
        )
    }

    /// Build a register description and masks from a family's own numbers.
    ///
    /// The addresses follow the controller, because the register order differs
    /// between them. The masks are what that controller reports and starts an
    /// operation with, so they travel with the family rather than being shared
    /// between the families that happen to use the same layout.
    pub const fn from_numbers(
        controller: Stm32Controller,
        regs_base: u32,
        busy_mask: u32,
        error_mask: u32,
        page_erase: u32,
    ) -> Self {
        Self::from_family_numbers(
            controller, regs_base, busy_mask, error_mask, page_erase, None,
        )
    }

    /// Build a register description from a family's masks and its own control
    /// word description.
    ///
    /// A family that carries a [`FamilyControl`] uses it whole: the start bit,
    /// the position of the sector number, the parallelism field, the register
    /// offsets and the bit that reports completion all come from it, and none
    /// of them falls back to the controller's row. Two of those are positions
    /// the controller cannot answer for — the start bit of an H7 part is moved
    /// by its encoder (``) — and the rest are per part: one H7
    /// part reads its status at `0x24` while the controller's row says `0x10`
    /// (`:74`).
    pub const fn from_family_numbers(
        controller: Stm32Controller,
        regs_base: u32,
        busy_mask: u32,
        error_mask: u32,
        page_erase: u32,
        control: Option<FamilyControl>,
    ) -> Self {
        let offsets = BlockOffsets::of(controller);
        let address = match offsets.address {
            Some(offset) => Some(regs_base + offset),
            None => None,
        };
        let program_key = match offsets.program_key {
            Some(offset) => Some(regs_base + offset),
            None => None,
        };
        let (key, status, control_register, clear) = match control {
            Some(by_family) => (
                regs_base + by_family.key as u32,
                regs_base + by_family.status as u32,
                regs_base + by_family.control as u32,
                regs_base + by_family.clear as u32,
            ),
            None => (
                regs_base + offsets.key,
                regs_base + offsets.status,
                regs_base + offsets.control,
                regs_base + offsets.clear,
            ),
        };
        let (start_bit, page_shift, psize, completion_bit, program_select) = match control {
            Some(by_family) => (
                FamilyControl::mask(by_family.start_bit),
                by_family.page_shift as u32,
                by_family.psize,
                FamilyControl::mask(by_family.completion_bit),
                by_family.program,
            ),
            None => (
                controller.start_bit(),
                CONTROL_PAGE_SHIFT,
                0,
                controller.completion_bit(),
                controller.program_select(),
            ),
        };
        Self {
            key,
            status,
            control: control_register,
            address,
            program_key,
            second_control: None,
            page_in_control: controller.page_in_control(),
            erase_by_first_word: controller.erases_by_first_word(),
            start_bit,
            program_select,
            busy_mask,
            completion_bit,
            lock_bit: controller.lock_bit(),
            error_mask,
            page_erase,
            clear,
            page_shift,
            psize,
        }
    }

    /// The status bits a write acknowledges.
    ///
    /// The completion flag this block reports plus its error flags: the default
    /// layout yields [`STATUS_CLEAR`], and a family yields its own error bits so
    /// a flag it does not report is not written back to it. A block that names
    /// no completion flag acknowledges its error flags alone, which is what the
    /// F2 block's own driver does (``).
    pub const fn status_clear(&self) -> u32 {
        self.completion_bit | self.error_mask
    }

    /// The address register of a layout that has one.
    ///
    /// A controller without one is refused by name. The alternative — using a
    /// stand-in address — writes the page number somewhere the controller does
    /// not read it and then starts an erase of whatever the real address
    /// register still held.
    fn address_register(&self) -> Result<u32, SwdError> {
        self.address.ok_or_else(|| {
            SwdError::new(
                "erase",
                "this controller has no address register: the page address is written \
                 into the control register, or the page itself is written to"
                    .to_string(),
            )
        })
    }
}

/// A family's flash controller as a caller describes it on an operation.
///
/// Unlike [`FamilyParams`], which is the shape the library's table is read
/// into, this is exactly what the erase and program paths act on: the layout
/// selector, the register base, the programming width, and the masks that say
/// how the controller reports and starts an operation. The sidecar keeps no
/// family table, so these numbers travel with the operation that uses them.
#[derive(Debug, Clone, Copy)]
pub struct FlashFamily {
    /// Which controller the family carries.
    pub controller: Stm32Controller,
    /// Base of the flash register block.
    pub regs_base: u32,
    /// How many banks the part presents: one, or two.
    ///
    /// A part with two banks either has a register block for each —
    /// [`regs_base_dual_offset`](Self::regs_base_dual_offset) then carries the
    /// distance between them — or names the second one with a control bit of the
    /// erase, which is what the families whose sectors step do. A description
    /// that carries neither cannot address the second bank at all, so an address
    /// that falls in it is refused rather than driven through the first bank's
    /// registers.
    pub banks: u32,
    /// Bytes added to `regs_base` to reach the second bank's register block.
    ///
    /// Zero when the part's banks share one block. Where the blocks are
    /// separate the whole operation moves with it — the key, the status, the
    /// control and the address register are the same offsets above the second
    /// base.
    pub regs_base_dual_offset: u32,
    /// Bytes written per programming step.
    pub block: u32,
    /// Status bits that are set while the controller is working.
    pub sr_bsy_mask: u32,
    /// Status bits that mean an operation failed.
    pub sr_error_mask: u32,
    /// Control bits that select a page or sector erase.
    pub cr_page_erase: u32,
    /// Erase unit when the part reports one bank, or the smallest sector of that
    /// arrangement on a family whose sectors step.
    pub page_single: u32,
    /// Erase unit when it reports two, or the smallest sector of that
    /// arrangement on a family whose sectors step.
    pub page_dual: u32,
    /// Address of the register that reports the part's flash capacity.
    pub size_reg: u32,
    /// Largest capacity the family has, in KiB. A register value above this is
    /// not a capacity, and a part at this value is at the family's top part.
    pub max_capacity_kb: u32,
    /// Where the part stores its bank arrangement, when the family has one.
    pub bank_option: Option<BankOption>,
    /// Control bit that names the second bank.
    pub bank_select: u32,
    /// Whether one erase unit covers the whole part at one size.
    ///
    /// False for the families whose sectors step: four of an eighth of the
    /// largest, one of half, then the largest. Their sector number is not a
    /// capacity divided by one size, so `page` names the smallest sector there
    /// and the rest of the map is built from the rule it came from
    /// (``).
    pub sector_uniform: bool,
    /// How a part of this family builds its control word, when its controller
    /// encodes the whole word instead of exposing fixed bits.
    ///
    /// `None` for every family whose controller answers with fixed bits, which
    /// is what [`from_numbers`](Self::from_numbers) leaves. A family that
    /// carries one hands it to both register descriptions it builds —
    /// [`registers`](Self::registers) and the second bank's block in
    /// [`second_bank`](Self::second_bank) — so the encoder cannot be applied to
    /// one bank and lost on the other.
    pub control: Option<FamilyControl>,
}

/// What a family says about its erase map and its bank arrangement.
///
/// The erase unit, the register the part reports its capacity in and the option
/// word are one description, so they arrive together rather than one argument at
/// a time: a caller that sends the option bit without the capacity register has
/// described half an erase, and [`FlashFamily::with_banks`] names the missing
/// half instead of defaulting it.
#[derive(Debug, Clone, Copy)]
pub struct FamilyBanks {
    /// Erase unit when the part reports one bank, or the smallest sector of that
    /// arrangement on a family whose sectors step.
    pub page_single: u32,
    /// Erase unit when it reports two, or the smallest sector of that
    /// arrangement on a family whose sectors step.
    pub page_dual: u32,
    /// How many banks the part presents: one, or two.
    pub banks: u32,
    /// Bytes added to the register base to reach the second bank's block, zero
    /// when the banks share one.
    pub regs_base_dual_offset: u32,
    /// Address of the register that reports the part's flash capacity, in KiB.
    pub size_reg: u32,
    /// Largest capacity the family has, in KiB.
    pub max_capacity_kb: u32,
    /// Where the part stores its arrangement, when the family has a choice.
    pub option: Option<BankOption>,
    /// Control bit that names the second bank, zero when none is described.
    pub bank_select: u32,
    /// Whether one erase unit covers the whole part at one size, false for a
    /// family whose sectors step.
    pub sector_uniform: bool,
}

impl FlashFamily {
    /// Build a description from the numbers a caller sent.
    ///
    /// Every number is required. An absent one, or a zero where a zero has no
    /// meaning, is named in the error rather than replaced with a value from
    /// another family: a controller driven through a neighbour's masks erases
    /// the wrong pages, and one driven through a neighbour's completion bit
    /// reports success before the work has started. A zero busy mask is the
    /// exception: it says the wait watches the completion flag rather than a
    /// busy bit, which is a description of the controller, not a missing value.
    pub fn from_numbers(
        controller: Option<u8>,
        regs_base: Option<u32>,
        block: Option<u32>,
        sr_bsy_mask: Option<u32>,
        sr_error_mask: Option<u32>,
        cr_page_erase: Option<u32>,
    ) -> Result<Self, SwdError> {
        let named = |field: &'static str| SwdError::new("family", format!("missing {field}"));
        let required = |field: &'static str, value: Option<u32>| match value {
            None => Err(named(field)),
            Some(0) => Err(SwdError::new("family", format!("{field} is zero"))),
            Some(value) => Ok(value),
        };
        let code = controller.ok_or_else(|| named("controller"))?;
        let controller = Stm32Controller::from_code(code)
            .ok_or_else(|| SwdError::new("family", format!("unknown controller {code}")))?;
        Ok(Self {
            controller,
            regs_base: required("regs_base", regs_base)?,
            banks: 1,
            regs_base_dual_offset: 0,
            block: required("block", block)?,
            sr_bsy_mask: sr_bsy_mask.ok_or_else(|| named("sr_bsy_mask"))?,
            sr_error_mask: required("sr_error_mask", sr_error_mask)?,
            cr_page_erase: required("cr_page_erase", cr_page_erase)?,
            page_single: 0,
            page_dual: 0,
            size_reg: 0,
            max_capacity_kb: 0,
            bank_option: None,
            bank_select: 0,
            sector_uniform: true,
            control: None,
        })
    }

    /// Give the family the control word description its part needs.
    ///
    /// A family whose controller computes the whole word per part cannot be
    /// driven without this, and one whose controller does not is unaffected by
    /// it: the numbers are the family's own, and nothing else is derived from
    /// them.
    pub fn with_control(mut self, control: FamilyControl) -> Self {
        self.control = Some(control);
        self
    }

    /// Add what the family says about its erase map and its bank arrangement.
    ///
    /// A family with no option bit leaves the arrangement fields at zero and is
    /// erased exactly as this path has always erased it. A family that does carry
    /// one is refused unless the capacity register, the largest capacity and the
    /// bit that names the second bank travel with it: the alternative is an erase
    /// that divides by a page size read from nowhere.
    pub fn with_banks(mut self, banks: FamilyBanks) -> Result<Self, SwdError> {
        self.page_single = banks.page_single;
        self.page_dual = banks.page_dual;
        self.banks = banks.banks.max(1);
        self.regs_base_dual_offset = banks.regs_base_dual_offset;
        self.size_reg = banks.size_reg;
        self.max_capacity_kb = banks.max_capacity_kb;
        self.bank_option = banks.option;
        self.bank_select = banks.bank_select;
        self.sector_uniform = banks.sector_uniform;
        if self.bank_option.is_some() {
            let named =
                |field: &'static str| Err(SwdError::new("family", format!("missing {field}")));
            if self.size_reg == 0 {
                return named("size_reg");
            }
            if self.max_capacity_kb == 0 {
                return named("max_capacity_kb");
            }
            if self.bank_select == 0 {
                return named("cr_bker");
            }
        }
        Ok(self)
    }

    /// What this family's two-bank arrangement changes about an erase.
    ///
    /// `None` when the family carries no option bit and its sectors are one
    /// unit: its erase unit and its bank count are then fixed properties of the
    /// part, which is the arrangement the erase path has always assumed.
    ///
    /// A family whose sectors step is described even when it names no option
    /// bit. That map is a property of the part rather than of the arrangement:
    /// its sectors are not one unit for the whole part, so the fixed page size
    /// the erase path falls back on erases the first sector again for every
    /// step and leaves the rest of the part untouched.
    ///
    /// The part's capacity is not part of this: the description carries the
    /// register it is read from, and the erase path reads it before it decides
    /// anything, so a part that reports no usable capacity is refused there
    /// rather than served a page size taken from the other arrangement.
    ///
    /// A family whose sectors step in size is described as such rather than
    /// refused. Its `page` and `page_dual` are then the smallest sector of the
    /// arrangement, and the rest of the map follows from the rule those numbers
    /// were read from (``).
    pub fn erase_geometry(&self) -> Result<Option<EraseGeometry>, SwdError> {
        // A part whose banks have a block each names its bank with that block
        // rather than with a bit, and the erase path then has to number the
        // sectors from the bank they are in: the second block's control word
        // takes the sector's index in its own bank, which is how the reference
        // counts them (``, `:1001`). That only matters where a
        // number is what names the sector; the blocks whose page goes by address
        // are driven the same way either way.
        let banks_by_block = self.banks.max(1) > 1
            && self.regs_base_dual_offset != 0
            && self.controller.page_in_control();
        if self.bank_option.is_none() && self.sector_uniform && !banks_by_block {
            return Ok(None);
        }
        Ok(Some(EraseGeometry {
            page_single: self.page_single,
            page_dual: self.page_dual,
            bank_option: self.bank_option,
            bank_select: self.bank_select,
            size_reg: self.size_reg,
            max_capacity_kb: self.max_capacity_kb,
            banks: self.banks.max(1),
            blocks_apart: self.regs_base_dual_offset != 0,
            sector_map: if self.sector_uniform {
                SectorMap::Uniform
            } else {
                SectorMap::Stepped
            },
        }))
    }

    /// The register description and masks these numbers name.
    pub fn registers(&self) -> FlashRegisters {
        FlashRegisters::from_family_numbers(
            self.controller,
            self.regs_base,
            self.sr_bsy_mask,
            self.sr_error_mask,
            self.cr_page_erase,
            self.control,
        )
    }

    /// How the part's second bank is addressed, when it presents one.
    ///
    /// `None` for a family whose part presents one bank: every address is then
    /// served by the first block, which is the arrangement this path has always
    /// driven.
    ///
    /// A part whose banks have a block each moves every register of the
    /// operation by [`regs_base_dual_offset`](Self::regs_base_dual_offset). The
    /// second bank starts at the middle of the family's largest capacity, which
    /// is where the reference driver puts it: bank 0 is a fixed half of the
    /// part and the second bank answers at `0x08080000` (``),
    /// so the boundary is half of the family's largest capacity rather than of
    /// whatever the part reports — a part with less than the largest second bank
    /// still starts that bank at the same address.
    ///
    /// A part that names its second bank with a control bit of the erase needs
    /// no second block. One that names neither is described by the value it
    /// gets here, and the refusal waits for an address: which bank an address is
    /// in is the question the operation path asks, and refusing the whole family
    /// would take the first bank down with the second.
    pub fn second_bank(&self) -> Result<Option<SecondBank>, SwdError> {
        let banks = self.banks.max(1);
        if banks < 2 {
            return Ok(None);
        }
        // Half of the family's largest capacity is where its second bank starts,
        // so a family that does not say how large its largest part is has no
        // boundary to place it at.
        if self.max_capacity_kb == 0 {
            return Err(SwdError::new(
                "family",
                "missing max_capacity_kb".to_string(),
            ));
        }
        let half_bytes = self
            .max_capacity_kb
            .checked_div(banks)
            .and_then(|kb| kb.checked_mul(1024))
            .ok_or_else(|| {
                SwdError::new(
                    "family",
                    format!(
                        "a capacity of {} KiB does not divide into {banks} banks",
                        self.max_capacity_kb
                    ),
                )
            })?;
        let starts_at = FLASH_BASE.checked_add(half_bytes).ok_or_else(|| {
            SwdError::new(
                "family",
                format!("a second bank above 0x{FLASH_BASE:08X} is not an address"),
            )
        })?;
        if self.regs_base_dual_offset != 0 {
            return Ok(Some(SecondBank {
                starts_at,
                registers: Some(FlashRegisters::from_family_numbers(
                    self.controller,
                    self.regs_base + self.regs_base_dual_offset,
                    self.sr_bsy_mask,
                    self.sr_error_mask,
                    self.cr_page_erase,
                    self.control,
                )),
                named_by_control_bit: false,
            }));
        }
        // No block of its own: the description has to say how the bank is
        // named, or nothing does.
        Ok(Some(SecondBank {
            starts_at,
            registers: None,
            named_by_control_bit: self.bank_option.is_some() || self.bank_select != 0,
        }))
    }
}

/// A part's second bank, as the operation path addresses it.
///
/// The registers of a bank either sit in a block of their own — the parts whose
/// two blocks are `0x40` apart, where every register of the operation moves —
/// or the bank is named by a control bit of the erase and one block serves both.
/// A description that says neither is kept as it stands, and an address that
/// falls in the bank is refused by [`InternalFlash::registers_at`]: driving it
/// through the first bank's registers would erase or program the wrong bank
/// while the caller believed the second one was being written.
#[derive(Debug, Clone, Copy)]
pub struct SecondBank {
    /// First address of the second bank.
    pub starts_at: u32,
    /// The block its registers sit in, when they are not the first bank's.
    pub registers: Option<FlashRegisters>,
    /// Whether a control bit of the erase names this bank, which is what makes
    /// one block for both banks enough.
    pub named_by_control_bit: bool,
}

/// Where a part stores the choice between its one-bank and two-bank
/// arrangement, and which bit of it holds that choice.
///
/// The bit is not one number per controller: some families select the
/// arrangement with bit 22, and the smaller parts of the same family select it
/// with bit 21, so a description that named one bit for the family would read
/// the wrong bit on half of its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BankOption {
    /// Address of the register that holds the stored option word.
    pub register: u32,
    /// Bit that selects the arrangement on the family's largest capacity.
    pub dual_bit: u8,
    /// Bit that selects it on the smaller capacities, zero when one bit decides
    /// at every capacity.
    pub small_bit: u8,
    /// Whether the bit selects the two-bank arrangement by reading clear.
    ///
    /// Not every family writes the choice as a set bit: the parts whose option
    /// word names the single-bank arrangement instead answer the other way
    /// round, and a description that only knows "bit set means two banks" reads
    /// their default as the arrangement they are not in.
    pub dual_bit_clear: bool,
    /// Capacity above which the part is always in the two-bank arrangement, in
    /// KiB, zero when the family has no such rule.
    ///
    /// The largest parts of a family can be two-bank whatever their option word
    /// says, because the choice the word carries only exists on the parts whose
    /// capacity is below the top one.
    pub dual_above_kb: u32,
}

impl BankOption {
    /// The bit this part's option word is tested against.
    ///
    /// One bit answers for the whole family when only one is named. When two are
    /// named, the part's capacity relative to the family's largest decides which
    /// one applies; that relation is answered by the capacity the erase path
    /// reads, so this cannot be asked of a description that has none.
    fn bit_for(&self, full_capacity: bool) -> u8 {
        if self.small_bit == 0 || full_capacity {
            return self.dual_bit;
        }
        self.small_bit
    }
}

/// Whether a family's sectors are all one size, or step up from the bottom.
///
/// The stepped map is a rule rather than a table: four sectors of an eighth of
/// the largest, one of half of it, then the largest until the bank is full
/// (``, built by `setup_bank` at `:935-951`). A family that
/// names it carries its smallest sector in `page` and `page_dual`, because the
/// largest is the size the rule divides by eight (``).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorMap {
    /// One erase unit covers the whole part at one size.
    Uniform,
    /// Sectors step from an eighth of the largest, to half of it, to the
    /// largest.
    Stepped,
}

/// One sector of a part's flash, as the erase path names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sector {
    /// Address of the sector's first byte.
    pub address: u32,
    /// Bytes in the sector.
    ///
    /// The last sector of a bank can be smaller than the rule: it is cut down to
    /// what is left of the capacity, which is how the map is filled in when the
    /// capacity does not end on a sector boundary (``).
    pub size: u32,
    /// The number the controller takes for this sector, counted from the first
    /// sector of its own bank: the second bank restarts at zero
    /// (``).
    pub number: u32,
    /// Whether the sector sits in the bank the family's bank bit names.
    pub second_bank: bool,
}

/// What a two-bank arrangement changes about an erase.
///
/// The option word decides which arrangement the part is in, and the arrangement
/// decides both the erase unit and where the second bank's page numbering
/// restarts. A caller that describes none of this gets the erase this path has
/// always run: one fixed page size and no bank to name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EraseGeometry {
    /// Erase unit when the part reports one bank, or the smallest sector of that
    /// arrangement when the map steps.
    pub page_single: u32,
    /// Erase unit when it reports two, or the smallest sector of that
    /// arrangement when the map steps.
    pub page_dual: u32,
    /// The option register and bits, when the family has the arrangement.
    pub bank_option: Option<BankOption>,
    /// Control bit that names the second bank, zero when none is described.
    pub bank_select: u32,
    /// Address of the register that reports the part's flash capacity, in KiB.
    pub size_reg: u32,
    /// Largest capacity the family has, in KiB.
    pub max_capacity_kb: u32,
    /// Whether one erase unit covers the part, or its sectors step.
    pub sector_map: SectorMap,
    /// How many banks the part presents.
    pub banks: u32,
    /// Whether the part's banks have a register block each.
    ///
    /// Such a part names its bank by the block the operation is armed on, so it
    /// needs no control bit for it, and its sector numbers count from the first
    /// sector of the bank the block serves (``, `:1001`).
    pub blocks_apart: bool,
}

impl EraseGeometry {
    /// What this description says about a part that reports `capacity_kb` and is
    /// in the arrangement `two_banks` names.
    ///
    /// Every sector is named with its address, its size and the bank it belongs
    /// to, so a caller can see the map an erase runs against instead of one
    /// erase unit standing for all of them.
    pub fn sectors(&self, capacity_kb: u32, two_banks: bool) -> Result<Vec<Sector>, SwdError> {
        self.layout(capacity_kb, two_banks)?.sectors()
    }

    /// Whether this part presents two banks in the arrangement it is in.
    ///
    /// The option word decides it where the part stores the choice, and the
    /// family's bank count decides it where the banks have a block each: a part
    /// whose second bank has its own registers is in the two-bank arrangement
    /// whatever a word nothing reads says.
    fn presents_two_banks(&self, from_word: bool) -> bool {
        if self.bank_option.is_some() {
            from_word
        } else {
            self.banks.max(1) > 1 && self.blocks_apart
        }
    }

    /// The arrangement an erase of such a part runs under.
    ///
    /// The unit comes from the arrangement, the bank boundary from the capacity,
    /// and the second bank's numbering from the bank bit. A part whose numbers
    /// cannot describe a map is refused here by name rather than erased through a
    /// guess: a zero unit cannot be divided by, and a two-bank part without a
    /// bank bit would erase the first bank's sector instead of the second one's.
    fn layout(&self, capacity_kb: u32, two_banks: bool) -> Result<EraseLayout, SwdError> {
        let two_banks = self.presents_two_banks(two_banks);
        let smallest = if two_banks {
            self.page_dual
        } else {
            self.page_single
        };
        if smallest == 0 {
            return Err(SwdError::new(
                "erase",
                "a page size of zero cannot describe a page".to_string(),
            ));
        }
        // A part whose banks have a block each is named by that block, so it
        // needs no control bit for the second one. One without either would erase
        // the first bank's sector instead of the second one's.
        if two_banks && self.bank_select == 0 && !self.blocks_apart {
            return Err(SwdError::new(
                "erase",
                "this part reports two banks, and the description names no control bit \
                 that selects the second one (missing bank_select)"
                    .to_string(),
            ));
        }
        // The two banks are arranged the same way and each holds half of the
        // capacity, which is where the second bank's numbering starts
        // (``).
        let banks: u32 = if two_banks { 2 } else { 1 };
        let capacity = capacity_kb.checked_mul(1024).ok_or_else(|| {
            SwdError::new(
                "erase",
                format!("a capacity of {capacity_kb} KiB is not a number of bytes"),
            )
        })?;
        let bank_bytes = capacity / banks;
        let sectors = match self.sector_map {
            SectorMap::Uniform => BankSectors::Uniform { unit: smallest },
            SectorMap::Stepped => {
                let largest = smallest.checked_mul(8).ok_or_else(|| {
                    SwdError::new(
                        "erase",
                        format!("a smallest sector of {smallest} bytes has no largest sector"),
                    )
                })?;
                BankSectors::Stepped(SteppedMap { largest })
            }
        };
        let bank_sectors = match sectors {
            BankSectors::Uniform { unit } => bank_bytes / unit,
            BankSectors::Stepped(map) => map.count_for(bank_bytes),
        };
        if bank_sectors == 0 {
            return Err(SwdError::new(
                "erase",
                format!(
                    "a capacity of {capacity_kb} KiB is less than one erase unit of \
                     {smallest} bytes"
                ),
            ));
        }
        Ok(EraseLayout {
            sectors,
            bank_bytes,
            bank_sectors,
            bank_select: if two_banks { self.bank_select } else { 0 },
            blocks_apart: two_banks && self.blocks_apart,
        })
    }
}

/// How the sectors of one bank are sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BankSectors {
    /// Every sector is one erase unit.
    Uniform { unit: u32 },
    /// The sectors step through the rule.
    Stepped(SteppedMap),
}

/// The stepped map, as the rule names it (``).
///
/// Only the largest sector is held: the smallest is an eighth of it, the medium
/// one is half, and every sector past those is the largest, so the whole map
/// follows from that one number and the capacity it is filled into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SteppedMap {
    /// Bytes in the largest sector.
    largest: u32,
}

impl SteppedMap {
    /// Sectors of the smallest size at the bottom of a bank.
    const SMALL_SECTORS: u32 = 4;

    /// Bytes in the sector at `index` of one bank, before the last one is cut
    /// down to what is left of the capacity.
    fn size_at(&self, index: u32) -> u32 {
        if index < Self::SMALL_SECTORS {
            self.largest / 8
        } else if index == Self::SMALL_SECTORS {
            self.largest / 2
        } else {
            self.largest
        }
    }

    /// Where the sector at `index` starts, counted from the bank's first byte.
    ///
    /// Each sector starts where the one before it ended, which is how the
    /// reference fills its table in (``, `:940-950`).
    fn offset_at(&self, index: u32) -> u32 {
        let small = self.size_at(0);
        if index <= Self::SMALL_SECTORS {
            return index * small;
        }
        // Past the medium sector every step is the largest size, so the sum does
        // not have to be walked one sector at a time.
        Self::SMALL_SECTORS * small
            + self.size_at(Self::SMALL_SECTORS)
            + (index - Self::SMALL_SECTORS - 1) * self.largest
    }

    /// The sector an offset from the bank's first byte falls in.
    fn index_of(&self, offset: u32) -> u32 {
        let small = self.size_at(0);
        let after_small = Self::SMALL_SECTORS * small;
        if offset < after_small {
            return offset / small;
        }
        let after_medium = after_small + self.size_at(Self::SMALL_SECTORS);
        if offset < after_medium {
            return Self::SMALL_SECTORS;
        }
        Self::SMALL_SECTORS + 1 + (offset - after_medium) / self.largest
    }

    /// Sectors one bank of `bank_bytes` has.
    ///
    /// Counted the way the reference counts them: sizes are added until the
    /// capacity is used up, so a bank that ends inside a sector ends with a
    /// smaller one (``).
    fn count_for(&self, bank_bytes: u32) -> u32 {
        let mut index = 0;
        while self.offset_at(index) < bank_bytes {
            index += 1;
        }
        index
    }
}

/// The arrangement one erase actually runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EraseLayout {
    /// How the sectors of one bank are sized.
    sectors: BankSectors,
    /// Bytes in each bank: half the part's capacity on a two-bank part.
    bank_bytes: u32,
    /// Sectors in one bank, both banks being arranged the same way.
    bank_sectors: u32,
    /// Control bit that names the second bank, zero when there is one bank.
    bank_select: u32,
    /// Whether the bank is named by the register block rather than by a bit.
    ///
    /// A part whose second bank has its own block is selected by the block the
    /// operation is armed on, and its sector numbers count from the first sector
    /// of that bank (``, `:1001`).
    blocks_apart: bool,
}

impl EraseLayout {
    /// The sector that holds `offset`, counted from the part's flash base.
    fn sector_at(&self, offset: u32) -> Result<Sector, SwdError> {
        let second_bank = (self.bank_select != 0 || self.blocks_apart) && offset >= self.bank_bytes;
        let bank_start = if second_bank { self.bank_bytes } else { 0 };
        let local = offset - bank_start;
        let (number, start, size) = match self.sectors {
            BankSectors::Uniform { unit } => {
                let number = local / unit;
                (number, number * unit, unit)
            }
            BankSectors::Stepped(map) => {
                // An address past the capacity has no sector to name. On a
                // stepped map the number is not the address divided by one
                // size, so the map has to say where it ends rather than let
                // the arithmetic run on.
                if local >= self.bank_bytes {
                    return Err(SwdError::new(
                        "erase",
                        format!(
                            "0x{:08X} is past the last sector this part describes",
                            FLASH_BASE + offset
                        ),
                    ));
                }
                let number = map.index_of(local);
                let start = map.offset_at(number);
                let size = map.size_at(number).min(self.bank_bytes - start);
                (number, start, size)
            }
        };
        Ok(Sector {
            address: FLASH_BASE + bank_start + start,
            size,
            number,
            second_bank,
        })
    }

    /// Where the sector at `index` of a bank starts, from that bank's first byte.
    fn start_of(&self, index: u32) -> u32 {
        match self.sectors {
            BankSectors::Uniform { unit } => index * unit,
            BankSectors::Stepped(map) => map.offset_at(index),
        }
    }

    /// Every sector of the part, in address order.
    fn sectors(&self) -> Result<Vec<Sector>, SwdError> {
        let banks = if self.bank_select != 0 || self.blocks_apart {
            2
        } else {
            1
        };
        let mut sectors = Vec::with_capacity((self.bank_sectors * banks) as usize);
        for bank in 0..banks {
            for index in 0..self.bank_sectors {
                sectors.push(self.sector_at(bank * self.bank_bytes + self.start_of(index))?);
            }
        }
        Ok(sectors)
    }

    /// How many bytes from `address` to the end of the erase unit it falls in.
    ///
    /// The step is the unit the address falls in rather than one number for the
    /// part: a stepped map's sectors are not one size, so stepping by a fixed
    /// number would erase one of them twice and leave the next one behind.
    fn step_from(&self, address: u32) -> Result<usize, SwdError> {
        match self.sectors {
            BankSectors::Uniform { unit } => Ok((unit - address % unit) as usize),
            BankSectors::Stepped(_) => {
                let sector = self.sector_at(flash_offset(address)?)?;
                Ok((sector.size - (address - sector.address)) as usize)
            }
        }
    }
}

/// Lock bit in the control register; set means the controller is locked.
///
/// This is the F1 block's position. The position travels with the controller
/// because the blocks that take a sector number in the control register use
/// this bit for part of that number.
const CONTROL_LOCK: u32 = 1 << 7;
/// Page erase select.
const CONTROL_PAGE_ERASE: u32 = 1 << 1;
/// Program select.
const CONTROL_PROGRAM: u32 = 1 << 0;
/// Page number occupies the bits above the operation selects.
const CONTROL_PAGE_SHIFT: u32 = 3;

/// Where a part's flash starts in the address space.
///
/// The page number a controller takes is an index into the part's flash, not
/// into the address space, so an erase address is measured from here. Every
/// family this driver describes puts its flash at the same base: the second bank
/// of a two-bank part starts above it, at the middle of the capacity.
const FLASH_BASE: u32 = 0x0800_0000;

/// An address's distance from the part's flash base.
///
/// A page number counts sectors from the first byte of the part's flash, so an
/// address below the base names none of them. Refusing it here keeps a caller
/// that passed an SRAM or peripheral address from erasing a sector near the
/// bottom of the part instead.
fn flash_offset(address: u32) -> Result<u32, SwdError> {
    address.checked_sub(FLASH_BASE).ok_or_else(|| {
        SwdError::new(
            "erase",
            format!("0x{address:08X} is below the flash base 0x{FLASH_BASE:08X}"),
        )
    })
}

/// Errors that mean the last operation did not take.
const STATUS_ERRORS: u32 = (1 << 2) | (1 << 4);

/// Busy flag in the status register.
#[allow(dead_code)] // used by the tests that script the status register
const STATUS_BUSY: u32 = 1 << 0;

/// Set when an operation has completed, on the F1 block.
///
/// The position is that block's, not a shared one: it is what
/// [`Stm32Controller::completion_bit`] answers with for `F1`, and every other
/// controller reports completion somewhere else or not with a flag at all.
const STATUS_END_OF_OPERATION: u32 = 1 << 5;

/// Flags cleared by writing one back.
///
/// The end-of-operation flag is latched too, and leaving it set makes the next
/// operation look as though it failed. This is the default layout's clear mask;
/// an operation that carries a family builds the same value from the completion
/// flag and the error mask that family reports, and the tests pin this constant
/// as the default.
#[allow(dead_code)] // pinned by the tests that check the default clear mask
const STATUS_CLEAR: u32 = (1 << 5) | (1 << 2) | (1 << 4);

/// Number of times to poll the status register before giving up.
const POLL_LIMIT: usize = 100_000;

/// Where the core's memory starts. Every Cortex-M part puts SRAM here.
const SRAM_BASE: u32 = 0x2000_0000;

/// Where the programming routine goes when the part has no vector table yet.
///
/// A blank part reports `0xFFFFFFFF` as its initial stack pointer, so there is
/// no stack to place the routine below. Nothing runs on the part then and the
/// routine never touches the stack, so the bottom of SRAM is a safe home; the
/// offset leaves the very first words free for parts that mirror a table there.
const ROUTINE_WITHOUT_VECTORS: u32 = SRAM_BASE + 0x100;

/// Reject a run that is not a whole number of steps.
///
/// Shared by every programming path and every width so the rule and its message
/// cannot drift apart. The core path used to drop a trailing byte silently and
/// report success, which left half a write behind while the caller believed all
/// of it had landed.
///
/// `operation` is `&'static str` because it is stored in the error verbatim, and
/// every call site passes a literal. `unit` is built by the caller: a step of two
/// or four bytes is a halfword or a word, and a wider one names its own width.
fn ensure_whole_steps(
    operation: &'static str,
    unit: &str,
    bytes: usize,
    data: &[u8],
) -> Result<(), SwdError> {
    if !data.len().is_multiple_of(bytes) {
        return Err(SwdError::new(
            operation,
            format!("{} bytes is not a whole number of {unit}s", data.len()),
        ));
    }
    Ok(())
}

/// Reject a run that is not a whole number of halfwords.
fn ensure_whole_halfwords(operation: &'static str, data: &[u8]) -> Result<(), SwdError> {
    ensure_whole_steps(operation, "halfword", 2, data)
}

/// Programming an internal flash.
pub struct InternalFlash<'a> {
    port: &'a mut dyn TargetAccess,
    registers: FlashRegisters,
    page_size: usize,
    /// Bytes the part takes per programming step: two for a halfword controller,
    /// four for one that takes a whole word, and eight, sixteen or thirty-two
    /// for one that takes a group of word stores. Any other value is refused by
    /// name instead of being served with a store the part would not accept.
    program_width: usize,
    /// What the part's two-bank arrangement changes, when the caller described
    /// it. `None` is the arrangement this path had before a family could travel
    /// with an operation: one page size, no bank to name.
    geometry: Option<EraseGeometry>,
    /// The part's second bank, when it presents one.
    ///
    /// `None` for a part with one bank. A part whose banks have a block each is
    /// driven through that block for every address in the second bank, and one
    /// whose second bank nothing names is refused at such an address rather than
    /// driven through the first block.
    second_bank: Option<SecondBank>,
    /// The register a part's capacity is read from, and the largest capacity its
    /// family has.
    ///
    /// Carried apart from the arrangement because the whole point of it is that
    /// a family whose erase unit is fixed still reports a capacity: the bank
    /// boundary follows the part's own flash, and that number is not something
    /// the fixed page size can stand in for.
    capacity_register: Option<(u32, u32)>,
}

impl<'a> InternalFlash<'a> {
    pub fn new(
        port: &'a mut dyn TargetAccess,
        registers: FlashRegisters,
        page_size: usize,
    ) -> Self {
        Self {
            port,
            registers,
            page_size,
            program_width: 2,
            geometry: None,
            second_bank: None,
            capacity_register: None,
        }
    }

    /// Tell the erase and program paths where the part's second bank is.
    ///
    /// A part whose banks have a block each is programmed through that block
    /// above the boundary this describes; the caller builds it from the family
    /// with [`FlashFamily::second_bank`]. A part with one bank is described by
    /// `None`, which is the arrangement this path had before.
    pub fn set_second_bank(&mut self, bank: Option<SecondBank>) {
        self.second_bank = bank;
    }

    /// Tell the bank boundary where the part reports its capacity.
    ///
    /// The arrangement's own copy of these two numbers is only present on the
    /// families whose erase unit depends on the part; a family whose unit is
    /// fixed has no arrangement and still has a capacity register, and the
    /// second bank's block is chosen by half of what that register says.
    pub fn set_capacity_register(&mut self, size_reg: u32, max_capacity_kb: u32) {
        self.capacity_register = Some((size_reg, max_capacity_kb));
    }

    /// The register the part's capacity is read from, when the caller named one.
    ///
    /// The explicit pair wins over the arrangement's: it is set by callers that
    /// have the family's numbers whether or not the erase path uses a map.
    fn capacity_source(&self) -> Option<(u32, u32)> {
        self.capacity_register.or_else(|| {
            self.geometry
                .map(|geometry| (geometry.size_reg, geometry.max_capacity_kb))
        })
    }

    /// Where this part's second bank begins, from the capacity the part reports.
    ///
    /// The description can only give half of the *family's* largest capacity.
    /// That is the wrong boundary for any smaller part: the two blocks are
    /// selected by where the part's own flash divides, so a 1 MiB part of a
    /// 2 MiB family switches blocks at 512 KiB rather than at 1 MiB, and using
    /// the description's number for it would arm the first bank's block for an
    /// address in the second bank's flash.
    ///
    /// Only a part whose banks have a block each is answered from the capacity.
    /// That is the arrangement where the wrong block erases or programs the
    /// other bank, and the one this boundary exists for; a bank named by a
    /// control bit is served by the first block either way, so its
    /// description's boundary is left as it stands. A family that names no size
    /// register has nothing to read, and the description's boundary is all the
    /// caller can be given.
    fn bank_start_for_operation(&mut self) -> Result<Option<u32>, SwdError> {
        let Some(bank) = self.second_bank else {
            return Ok(None);
        };
        if bank.registers.is_none() {
            return Ok(Some(bank.starts_at));
        }
        let Some((size_reg, max_capacity_kb)) = self.capacity_source() else {
            return Ok(Some(bank.starts_at));
        };
        if size_reg == 0 || max_capacity_kb == 0 {
            return Ok(Some(bank.starts_at));
        }
        let capacity_kb = self.read_capacity(size_reg, max_capacity_kb)?;
        let half = capacity_kb
            .checked_mul(1024)
            .and_then(|bytes| bytes.checked_div(2))
            .ok_or_else(|| {
                SwdError::new(
                    "family",
                    format!("a capacity of {capacity_kb} KiB has no half to place a bank at"),
                )
            })?;
        let starts_at = FLASH_BASE.checked_add(half).ok_or_else(|| {
            SwdError::new(
                "family",
                format!("a second bank {half} bytes above 0x{FLASH_BASE:08X} is not an address"),
            )
        })?;
        Ok(Some(starts_at))
    }

    /// The register block that serves a flash-internal address.
    ///
    /// The second bank of a part whose blocks are separate is driven by the same
    /// sequence at a moved base, so every register of the operation comes from
    /// that block. A part whose second bank neither has a described block nor is
    /// named by a control bit is refused here, before the operation's first
    /// access: serving it through the first bank's registers would erase or
    /// program the first bank while the caller believed the second one was being
    /// written, and would report success for it.
    ///
    /// `bank_start` is the boundary the caller resolved for this part, when it
    /// had the capacity to resolve one. The description's own number is a
    /// fallback for the callers that do not.
    fn registers_at(
        &self,
        address: u32,
        bank_start: Option<u32>,
    ) -> Result<FlashRegisters, SwdError> {
        let Some(bank) = self.second_bank else {
            return Ok(self.registers);
        };
        if address < bank_start.unwrap_or(bank.starts_at) {
            return Ok(self.registers);
        }
        if let Some(registers) = bank.registers {
            return Ok(registers);
        }
        if bank.named_by_control_bit {
            return Ok(self.registers);
        }
        Err(SwdError::new(
            "family",
            format!(
                "0x{address:08X} is in the part's second bank, and the description names \
                 neither a register block for that bank nor a control bit that selects it \
                 (missing regs_base_dual_offset)"
            ),
        ))
    }

    /// Refuse a run that starts in one bank and ends in the other.
    ///
    /// The bank is chosen once per operation, from the address the run starts
    /// at, because the operation is armed once: a run that crossed the boundary
    /// would have its first half programmed through one bank's registers and its
    /// second half, still armed on the first bank's control register, through the
    /// wrong block.
    fn ensure_one_bank(
        &self,
        address: u32,
        length: usize,
        bank_start: Option<u32>,
    ) -> Result<(), SwdError> {
        let Some(bank) = self.second_bank else {
            return Ok(());
        };
        let boundary = bank_start.unwrap_or(bank.starts_at);
        let length = u32::try_from(length).map_err(|_| {
            SwdError::new(
                "program",
                format!("a run of {length} bytes is not an address range"),
            )
        })?;
        let end = address.checked_add(length).ok_or_else(|| {
            SwdError::new(
                "program",
                format!("a run of {length} bytes at 0x{address:08X} does not end in an address"),
            )
        })?;
        if address < boundary && end > boundary {
            return Err(SwdError::new(
                "program",
                format!(
                    "a run from 0x{address:08X} to 0x{end:08X} crosses into the part's second \
                     bank at 0x{:08X}, which is armed through its own registers",
                    boundary
                ),
            ));
        }
        Ok(())
    }

    /// Tell the erase path what the family's bank arrangement changes.
    ///
    /// Without this the erase keeps its fixed page size and never names a bank,
    /// which is right for a family whose arrangement is a fixed property of the
    /// part and wrong for one that selects it with an option bit.
    pub fn set_erase_geometry(&mut self, geometry: Option<EraseGeometry>) {
        self.geometry = geometry;
    }

    /// Open the block, and the program memory above it where that is separate.
    ///
    /// The Lx block keeps two locks and two key registers: `PEKEYR` takes the
    /// two values that clear `PELOCK`, and `PRGKEYR` takes the two that clear
    /// `PRGLOCK` (``). A block without a second key register
    /// takes one pair at its key register. Either way the lock mask is read back
    /// from the control register, so a block that did not open is reported
    /// instead of written to.
    fn unlocked(&mut self, registers: FlashRegisters) -> Result<(), SwdError> {
        let control = self.port.read(registers.control)?;
        if control & registers.lock_bit == 0 {
            return Ok(());
        }
        match registers.program_key {
            Some(program_key) => {
                self.port.write(registers.key, LX_PE_KEY1)?;
                self.port.write(registers.key, LX_PE_KEY2)?;
                self.port.write(program_key, LX_PRG_KEY1)?;
                self.port.write(program_key, LX_PRG_KEY2)?;
            }
            None => {
                self.port.write(registers.key, KEY1)?;
                self.port.write(registers.key, KEY2)?;
            }
        }

        let control = self.port.read(registers.control)?;
        if control & registers.lock_bit != 0 {
            return Err(SwdError::new(
                "unlock",
                format!("still locked after both keys: control 0x{control:08X}"),
            ));
        }
        Ok(())
    }

    /// Clear the latched flags so the next operation starts from a clean state.
    ///
    /// This only writes the clear-to-acknowledge bits. Waiting for the controller
    /// is [`wait_end`](Self::wait_end)'s job, and an error latched by the previous
    /// operation is reported there rather than here.
    fn clear_flags(&mut self, registers: FlashRegisters) -> Result<(), SwdError> {
        let clear = registers.status_clear();
        self.port.write(registers.clear, clear)
    }

    /// Wait until an operation actually completes.
    ///
    /// Polling the busy flag alone is not enough: it is not set the instant the
    /// write lands, so a poll that runs too early sees an idle controller and
    /// returns while the operation is still pending. The end-of-operation flag is
    /// only set when the work is done, so that is what is waited for.
    ///
    /// A family that describes a busy mask brings its own completion signal,
    /// because the flag a finished operation sets is not at the same position on
    /// every controller, and on two of them the position the older block uses
    /// belongs to a programming error: the operation is over once the bits it
    /// reported have cleared again. They have to have been seen first, or the
    /// same early poll would read an idle register as a finished operation.
    ///
    /// The completion flag is checked at the position the description names and
    /// not at all when it names none, which is the F2 block: it reports a
    /// finished operation by clearing its busy flag and latches no flag of its
    /// own, so a fixed position here would read the programming alignment error
    /// at bit 5 as a completed erase.
    fn wait_end(&mut self, registers: FlashRegisters) -> Result<(), SwdError> {
        let mut busy_seen = false;
        for _ in 0..POLL_LIMIT {
            let status = self.port.read(registers.status)?;
            if status & registers.error_mask != 0 {
                return Err(SwdError::new(
                    "flash operation",
                    format!("status 0x{status:08X} reports an error"),
                ));
            }
            if registers.completion_bit != 0 && status & registers.completion_bit != 0 {
                return Ok(());
            }
            if registers.busy_mask != 0 {
                if status & registers.busy_mask != 0 {
                    busy_seen = true;
                } else if busy_seen {
                    return Ok(());
                }
            }
        }
        Err(SwdError::new(
            "flash operation",
            "the operation never completed".to_string(),
        ))
    }

    /// Wait until the controller reports no operation in progress.
    ///
    /// The Lx erase arms its control register, waits for the busy flag to clear,
    /// and only then writes the page's first word (``). That
    /// first wait is not a completion wait: nothing has started yet, so the
    /// completion flag is not set and [`wait_end`](Self::wait_end) would poll
    /// for something that never arrives. A block that names no busy flag is
    /// already idle by definition.
    fn wait_idle(&mut self, registers: FlashRegisters) -> Result<(), SwdError> {
        if registers.busy_mask == 0 {
            return Ok(());
        }
        for _ in 0..POLL_LIMIT {
            let status = self.port.read(registers.status)?;
            if status & registers.error_mask != 0 {
                return Err(SwdError::new(
                    "flash operation",
                    format!("status 0x{status:08X} reports an error"),
                ));
            }
            if status & registers.busy_mask == 0 {
                return Ok(());
            }
        }
        Err(SwdError::new(
            "flash operation",
            "the controller never went idle".to_string(),
        ))
    }

    /// The map this part's arrangement gives, and where its second bank starts.
    ///
    /// Read once per erase because the answer is the part's, not the caller's: a
    /// description that names an option bit makes the erase unit depend on what
    /// the part reports there, and on the capacity it reports in its size
    /// register. A description that names none keeps the fixed page size this
    /// path was written with.
    ///
    /// A zero page is refused here rather than divided by: the value arrives
    /// from a caller that is free to pass anything, and a division by zero
    /// panics and takes whichever process hosts this code down with it.
    fn erase_layout(&mut self) -> Result<EraseLayout, SwdError> {
        let Some(geometry) = self.geometry else {
            if self.page_size == 0 {
                return Err(SwdError::new(
                    "erase",
                    "a page size of zero cannot describe a page".to_string(),
                ));
            }
            return Ok(EraseLayout {
                sectors: BankSectors::Uniform {
                    unit: self.page_size as u32,
                },
                bank_bytes: 0,
                bank_sectors: 0,
                bank_select: 0,
                blocks_apart: false,
            });
        };

        // Read before the arrangement is decided rather than after: which option
        // bit applies is a question about the part's capacity on the families
        // that have two, and the second bank's numbering starts at half of it.
        // One read answers both, and a part that reports no usable capacity is
        // refused before anything is written.
        let capacity_kb = self.read_capacity(geometry.size_reg, geometry.max_capacity_kb)?;
        let two_banks = match geometry.bank_option {
            None => false,
            Some(option) => {
                let bit = option.bit_for(capacity_kb == geometry.max_capacity_kb);
                if bit >= 32 {
                    return Err(SwdError::new(
                        "family",
                        format!("option bit {bit} is not a bit of a 32 bit register"),
                    ));
                }
                let word = self.port.read(option.register)?;
                let set = word & (1u32 << bit) != 0;
                // A family whose word names the one-bank arrangement answers the
                // other way round, and one whose largest capacity is always
                // two-bank answers the same way whatever the bit says.
                let from_word = if option.dual_bit_clear { !set } else { set };
                let forced = option.dual_above_kb != 0 && capacity_kb > option.dual_above_kb;
                from_word || forced
            }
        };
        geometry.layout(capacity_kb, two_banks)
    }

    /// Read the capacity the part reports, in KiB.
    ///
    /// The part answers with one halfword at the address the family table names,
    /// and the value is a count of KiB rather than of bytes: the L4 driver reads
    /// it with a sixteen bit access and divides it by a page size given in KiB
    /// (``, `:2099`, `:2126`), and the F2 driver does the same
    /// (``, `:1134`).
    ///
    /// This transport reads words, so the halfword is taken out of the word that
    /// contains it. The address is aligned down first rather than passed as it
    /// stands: an unaligned read is not a place this layer can ask for, and the
    /// halfword within the word is the one the address selects.
    ///
    /// Zero and a value above the family's largest capacity are refused by name.
    /// Both are what a part with an unprogrammed or nonsensical register
    /// answers, and the reference drivers treat them as "not a size" too
    /// (``, ``); here the answer is a refusal
    /// rather than the family's largest part, because a page size taken from a
    /// capacity nobody reported erases pages the part does not have.
    fn read_capacity(&mut self, register: u32, max_capacity_kb: u32) -> Result<u32, SwdError> {
        if register & 1 != 0 {
            return Err(SwdError::new(
                "erase",
                format!(
                    "the size register 0x{register:08X} is not on a halfword boundary, so \
                     the capacity cannot be read from it"
                ),
            ));
        }
        let word = self.port.read(register & !3)?;
        let reported = if register & 2 == 0 {
            word & 0xFFFF
        } else {
            word >> 16
        };
        if reported == 0 || reported > max_capacity_kb {
            return Err(SwdError::new(
                "erase",
                format!(
                    "the size register 0x{register:08X} reports {reported} KiB, which is not a \
                     capacity of a part whose family reaches {max_capacity_kb} KiB \
                     (capacity_kb)"
                ),
            ));
        }
        Ok(reported)
    }

    /// Tell the driver how many bytes the part takes per programming step.
    ///
    /// A step of two or four bytes is one store the core can make. A wider step
    /// is recorded as it stands and delivered in word stores, and nothing here
    /// narrows it to a halfword on the way. The width is checked when a run is
    /// programmed, so an unknown one is refused there by name.
    pub fn set_program_width(&mut self, width: usize) {
        self.program_width = width;
    }

    /// Erase the page that a flash-internal address falls in.
    pub fn erase_page(&mut self, address: u32) -> Result<(), SwdError> {
        // The layout comes first because it carries the part's own bank
        // boundary: a part smaller than its family's largest divides at half of
        // *its* flash, not at half of the largest part's, and the block that
        // serves the address depends on which side it falls. The capacity read
        // that answers this is the only bus access before the refusal; nothing
        // is written until both the block and the address register are settled.
        let layout = self.erase_layout()?;
        let bank_start = if layout.bank_bytes > 0 {
            Some(FLASH_BASE + layout.bank_bytes)
        } else {
            // A family whose erase unit is fixed carries no map, but its parts
            // still divide at half of their own flash: the boundary comes from
            // the capacity register instead of from the layout.
            self.bank_start_for_operation()?
        };
        let registers = self.registers_at(address, bank_start)?;
        let address_register = if registers.page_in_control || registers.erase_by_first_word {
            None
        } else {
            Some(registers.address_register()?)
        };
        self.unlocked(registers)?;
        self.clear_flags(registers)?;
        if registers.erase_by_first_word {
            // The page is named by the address of its first word, so the
            // address the caller gave is rounded down to one. The control
            // register only selects the operation: the write of zero to that
            // word is what erases the page (``). The value
            // is a whole word write, not a halfword one (`:1236`).
            let sector = layout.sector_at(flash_offset(address)?)?;
            self.port.write(registers.control, registers.page_erase)?;
            self.wait_idle(registers)?;
            self.port.write(sector.address, 0)?;
            self.wait_end(registers)?;
            self.port.write(registers.control, 0)?;
            return Ok(());
        }
        let control = if registers.page_in_control {
            // The sector number counts from the part's flash base rather than
            // from the bottom of the address space, and the second bank's
            // numbering restarts at its own first sector. The bank itself is
            // named by a control bit of its own: writing the whole-space number
            // without that bit erases the same sector of the first bank instead,
            // which is the failure that leaves half an image behind. Both halves
            // of the word come from the map this part reports: on a stepped map
            // the number is the sector's own index, not the address divided by
            // one size (``).
            let sector = layout.sector_at(flash_offset(address)?)?;
            let bank = if sector.second_bank {
                layout.bank_select
            } else {
                0
            };
            // The number's position, and the parallelism field, come from the
            // register description: the blocks this driver was written for put
            // the number at bit 3 and have no parallelism field, while an H7
            // part's encoder decides both (``, `:227`). A shift
            // that does not fit the word would drop the number silently, so it
            // is refused rather than masked.
            let page = sector
                .number
                .checked_shl(registers.page_shift)
                .ok_or_else(|| {
                    SwdError::new(
                        "erase",
                        format!(
                        "sector {} does not fit a control word that starts its number at bit {}",
                        sector.number, registers.page_shift
                    ),
                    )
                })?;
            registers.page_erase | registers.psize | page | bank
        } else {
            registers.page_erase | registers.psize
        };
        self.port.write(registers.control, control)?;
        if let Some(register) = address_register {
            self.port.write(register, address)?;
        }
        let control = control | registers.start_bit;
        self.port.write(registers.control, control)?;
        self.wait_end(registers)?;
        self.port.write(registers.control, 0)?;
        Ok(())
    }

    /// Program a run of halfwords starting at a flash-internal address.
    ///
    /// The controller programs one halfword per write and the address counts on
    /// by itself, so the run is written in order. Halfwords rather than words:
    /// these parts work in sixteen bit units.
    pub fn program(&mut self, address: u32, data: &[u8]) -> Result<(), SwdError> {
        if data.is_empty() {
            return Ok(());
        }
        // A halfword is two bytes, so an odd length cannot be programmed.
        ensure_whole_halfwords("program", data)?;

        // The bank the run starts in decides which block serves it, and one
        // block serves the whole run: the operation is armed once.
        let bank_start = self.bank_start_for_operation()?;
        let registers = self.registers_at(address, bank_start)?;
        self.ensure_one_bank(address, data.len(), bank_start)?;

        self.unlocked(registers)?;
        self.clear_flags(registers)?;
        // A block that names a program select is armed with it; one that takes
        // the store directly is already open after the unlock.
        if registers.program_select != 0 {
            self.port
                .write(registers.control, registers.program_select)?;
        }

        let mut offset = 0usize;
        while offset < data.len() {
            let at = address + offset as u32;
            let value = u32::from(u16::from_le_bytes([data[offset], data[offset + 1]]));
            self.port.write_halfword(at, value as u16)?;
            self.wait_end(registers)?;
            // The end-of-operation flag has to be cleared before the next
            // halfword is accepted, or every other write is dropped.
            self.clear_flags(registers)?;
            offset += 2;
        }

        if registers.program_select != 0 {
            self.port.write(registers.control, 0)?;
        }
        Ok(())
    }

    /// The step this part's width asks for, or a refusal naming the widths there
    /// are.
    ///
    /// Refusing an unknown width is the point. A controller that takes four bytes
    /// rejects a halfword, and one that takes a group of word stores rejects a
    /// single one, so serving a width with a store of another size would report a
    /// run as programmed while nothing landed.
    fn step(&self) -> Result<ProgramStep, SwdError> {
        let width = self.program_width;
        ProgramStep::for_width(width).ok_or_else(|| {
            SwdError::new(
                "program",
                format!(
                    "a {width} byte step is not a width this path writes: a step is 2, 4, \
                     8, 16 or 32 bytes"
                ),
            )
        })
    }

    /// Program a run of bytes by letting the part's own core do the writing.
    ///
    /// The debugger cannot make the narrow writes these controllers want,
    /// because the access port truncates every address to a word boundary. The
    /// core can, so a two instruction routine is placed in memory the part is
    /// not using and told to store one step at a time: the halfword store for a
    /// part that takes two bytes, the word store for one that takes four, and
    /// that same word store for a part whose step is wider than one word.
    ///
    /// Arming the controller, waiting for a step and clearing its flags all
    /// happen here, so the routine stays small enough to check by eye. The wait
    /// and the flag clear belong to the step rather than to each store of it,
    /// because the controller counts the whole group as one operation.
    pub fn program_via_core(
        &mut self,
        address: u32,
        data: &[u8],
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<(), SwdError> {
        self.program_via_core_until(address, data, &mut |done, total| {
            progress(done, total);
            true
        })
    }

    /// `program_via_core` that can be stopped between programming steps.
    ///
    /// The callback returns whether to go on. A caller that answers `false` gets
    /// a `cancelled` error after the step that just finished, so the part is
    /// never left between two stores of one step.
    pub fn program_via_core_until(
        &mut self,
        address: u32,
        data: &[u8],
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<(), SwdError> {
        if data.is_empty() {
            return Ok(());
        }
        let step = self.step()?;
        // The same rule the debugger-side path applies, for the width at hand.
        ensure_whole_steps("program", &step.step_name(), step.bytes, data)?;
        // A wider step's stores put a whole word at one address, so a start that
        // is not on the step's own boundary would move the bytes rather than
        // write them where they belong, and the part would take each store at the
        // aligned address below it. One check on the step covers every store in
        // it: a step is a whole number of words, so a start that is a multiple of
        // the width puts each word of the group on a word boundary.
        if step.bytes > 2 && !address.is_multiple_of(step.bytes as u32) {
            return Err(SwdError::new(
                "program",
                format!(
                    "a {} byte step cannot start at 0x{address:08X}, which is not on its \
                     boundary",
                    step.bytes
                ),
            ));
        }

        // The bank the run starts in decides which block serves it, resolved
        // before the routine is placed: a part whose second bank nothing names
        // is refused without a bus access rather than driven through the first
        // bank's registers.
        let bank_start = self.bank_start_for_operation()?;
        let registers = self.registers_at(address, bank_start)?;
        self.ensure_one_bank(address, data.len(), bank_start)?;

        // The routine normally sits below the initial stack pointer, which the
        // part reports in the first word of its flash: the stack grows down from
        // there, so a routine this short placed below it is never reached.
        //
        // An erased part reports 0xFFFFFFFF there, and programming an erased
        // part is the ordinary case rather than an edge one. With no vector
        // table there is no stack to stay clear of either, so fall back to the
        // bottom of SRAM instead of refusing the write.
        let initial_sp = self.port.read(0x0800_0000)?;
        let routine_at = if (SRAM_BASE..SRAM_BASE + 0x1_0000).contains(&initial_sp) {
            initial_sp.wrapping_sub(64) & !3
        } else {
            ROUTINE_WITHOUT_VECTORS
        };

        self.port.write(routine_at, step.routine)?;

        self.unlocked(registers)?;
        if registers.program_select != 0 {
            self.port
                .write(registers.control, registers.program_select)?;
        }

        let mut offset = 0usize;
        while offset < data.len() {
            // One step is one store or a group of them. Every store ends with the
            // core halted on its breakpoint, and the caller waits for that halt
            // before it hands over the next one, so the hand-over itself is the
            // synchronisation point: the stores of a group are ordered against
            // each other without a barrier instruction of their own, and the next
            // one is not placed while the last is still in flight.
            //
            // The completion check runs once, after the last store of the group,
            // because the controller treats the whole group as one operation.
            // That is the same order a loader keeps when it writes a group and
            // only then polls the completion flag.
            for store in 0..step.stores() {
                let store_offset = offset + store * step.store_bytes();
                let value = step_value(data, store_offset, step.store_bytes());

                // The whole hand-over travels as one burst: clear the completion
                // flag, give the core its two arguments and the routine's
                // address, then let it go. The register transfers in between take
                // a couple of core cycles while the packet's own clocking is some
                // two orders of magnitude slower, so nothing is still in flight
                // when the next write lands. Sending these one call at a time is
                // what made a flash write take minutes.
                //
                // Only the first store of a step clears the flags. The flag the
                // store would acknowledge belongs to the operation, and the
                // operation is the whole step: acknowledging it between stores
                // would clear a completion the group has not reached yet, and the
                // same clear would drop an error the group had already latched.
                let mut pairs = [(0u32, 0u32); 8];
                let mut count = 0usize;
                if store == 0 {
                    pairs[count] = (registers.clear, registers.status_clear());
                    count += 1;
                }
                for pair in [
                    (DCRDR, address + store_offset as u32),
                    (DCRSR, DCRSR_WRITE | u32::from(CORE_R0)),
                    (DCRDR, value),
                    (DCRSR, DCRSR_WRITE | u32::from(CORE_R1)),
                    (DCRDR, routine_at),
                    (DCRSR, DCRSR_WRITE | u32::from(CORE_PC)),
                    (DHCSR, DHCSR_KEY | DHCSR_ENABLE),
                ] {
                    pairs[count] = pair;
                    count += 1;
                }
                self.port.write_pairs(&pairs[..count])?;

                let mut stopped = false;
                for _ in 0..2000 {
                    if self.port.core_halted()? {
                        stopped = true;
                        break;
                    }
                }
                if !stopped {
                    return Err(SwdError::new(
                        "routine",
                        format!(
                            "the core did not stop after {} {store_offset}",
                            step.store_name()
                        ),
                    ));
                }
            }

            self.wait_end(registers)?;
            offset += step.bytes;
            if !progress(offset, data.len()) {
                return Err(SwdError::new(
                    "cancelled",
                    format!("programming stopped after {offset} of {} bytes", data.len()),
                ));
            }
        }

        // Something has to confirm the part actually ran the routine. Releasing a
        // core that never left halt leaves the status looking settled, and the
        // step is then silently lost; its first store is read back as proof.
        //
        // The read is a word, the narrowest access the port has, so the store's
        // own bytes are picked out of it: a halfword by its position in the word,
        // a whole word as it stands. A step wider than a word is checked by its
        // first store, which is a word.
        let probe = step.store_bytes();
        let first = step_value(data, 0, probe);
        let observed = self.port.read(address & !3)?;
        let landed = if probe == 4 {
            observed
        } else if address & 2 == 0 {
            observed & 0xFFFF
        } else {
            observed >> 16
        };
        if landed != first {
            return Err(SwdError::new(
                "routine",
                format!(
                    "{} not written: wanted 0x{first:0digits$X}, read 0x{landed:0digits$X}",
                    step.store_name(),
                    digits = probe * 2,
                ),
            ));
        }

        if registers.program_select != 0 {
            self.port.write(registers.control, 0)?;
        }
        Ok(())
    }

    /// Erase every erase unit covered by a run of bytes, reporting progress.
    pub fn erase_range(
        &mut self,
        address: u32,
        length: usize,
        progress: &mut dyn FnMut(usize, usize),
    ) -> Result<(), SwdError> {
        self.erase_range_until(address, length, &mut |done, total| {
            progress(done, total);
            true
        })
    }

    /// `erase_range` that can be stopped between erase units.
    ///
    /// The callback returns whether to go on. A caller that answers `false` gets
    /// a `cancelled` error after the unit that just finished, so the part is
    /// never left with a half-programmed controller.
    pub fn erase_range_until(
        &mut self,
        address: u32,
        length: usize,
        progress: &mut dyn FnMut(usize, usize) -> bool,
    ) -> Result<(), SwdError> {
        // The step is the erase unit the run is in, which the arrangement
        // decides twice over: a two-bank part erases in half the bytes, and a
        // stepped part's sectors are not one size, so stepping by a single
        // number would erase one sector twice and leave the next one behind.
        let layout = self.erase_layout()?;
        let mut offset = 0usize;
        while offset < length {
            let current = address + offset as u32;
            let step = layout.step_from(current)?;
            self.erase_page(current)?;
            offset += step;
            if !progress(offset.min(length), length) {
                return Err(SwdError::new(
                    "cancelled",
                    format!("the erase stopped after 0x{current:08X}"),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A memory that records every access and can report busy or an error on
    /// the status register.
    #[derive(Clone, Default)]
    pub(crate) struct FakePort {
        writes: Rc<RefCell<Vec<(u32, u32)>>>,
        reads: Rc<RefCell<Vec<u32>>>,
        /// How many status reads report busy before clearing.
        busy_polls: Rc<RefCell<u32>>,
        /// Whether the status register latches an error.
        error: Rc<RefCell<bool>>,
        /// Whether the unlock keys are accepted.
        lock_clears: Rc<RefCell<bool>>,
        locked: Rc<RefCell<bool>>,
        /// What the vector table's first word reports. An erased part answers
        /// `0xFFFFFFFF`; a programmed one answers its initial stack pointer.
        initial_sp: Rc<RefCell<u32>>,
        /// What the routine's store has put into flash.
        memory: Rc<RefCell<std::collections::HashMap<u32, u32>>>,
        /// When set, letting the core go does not run the routine.
        core_stuck: Rc<RefCell<bool>>,
        /// Status values handed out one per read before the fake's own idle and
        /// error values, so a test can present specific bits to the wait path.
        status_script: Rc<RefCell<std::collections::VecDeque<u32>>>,
    }

    impl FakePort {
        pub(crate) fn run<T>(
            &self,
            script: impl FnOnce(&mut InternalFlash<'_>) -> T,
        ) -> (T, Vec<(u32, u32)>) {
            self.run_with(FlashRegisters::f1(), 1024, script)
        }

        /// Run a script against a register description other than the F1 one.
        ///
        /// A layout is a value, so a controller whose registers sit elsewhere can
        /// be exercised without a part: the fake answers at whichever addresses
        /// the description names.
        pub(crate) fn run_with<T>(
            &self,
            registers: FlashRegisters,
            page_size: usize,
            script: impl FnOnce(&mut InternalFlash<'_>) -> T,
        ) -> (T, Vec<(u32, u32)>) {
            self.run_with_bank(registers, None, page_size, script)
        }

        /// Run a script against a part whose banks have a block each.
        ///
        /// The description and the fake have to agree on both blocks: the flash
        /// is told which block serves the second bank, and the fake answers at
        /// the addresses that block names. `None` leaves the part with one block,
        /// which is the arrangement every other test runs.
        pub(crate) fn run_with_bank<T>(
            &self,
            registers: FlashRegisters,
            second: Option<SecondBank>,
            page_size: usize,
            script: impl FnOnce(&mut InternalFlash<'_>) -> T,
        ) -> (T, Vec<(u32, u32)>) {
            let writes = Rc::clone(&self.writes);
            let reads = Rc::clone(&self.reads);
            let busy = Rc::clone(&self.busy_polls);
            let error = Rc::clone(&self.error);
            let lock_clears = Rc::clone(&self.lock_clears);
            let locked = Rc::clone(&self.locked);
            let initial_sp = Rc::clone(&self.initial_sp);
            let memory = Rc::clone(&self.memory);
            let core_stuck = Rc::clone(&self.core_stuck);
            let status_script = Rc::clone(&self.status_script);

            let mut port = FakeAccess {
                writes: Rc::clone(&writes),
                reads,
                busy_polls: busy,
                error,
                lock_clears,
                locked,
                initial_sp,
                memory,
                core_stuck,
                status_script,
                pending: 0,
                arg_address: 0,
                arg_value: 0,
                routine_at: 0,
                registers,
                second,
                running: 0,
            };
            let mut flash = InternalFlash::new(&mut port, registers, page_size);
            flash.set_second_bank(second);
            let outcome = script(&mut flash);
            let logged = self.writes.borrow().clone();
            (outcome, logged)
        }

        /// What the routine's store has left in the part's memory.
        ///
        /// The write log shows what was asked for; this shows what the fake core
        /// actually did with it, which is the only way to tell a store that ran
        /// from one that was never placed.
        pub(crate) fn stored(&self, address: u32) -> Option<u32> {
            self.memory.borrow().get(&address).copied()
        }

        /// Every address the part was read at, in order.
        pub(crate) fn reads(&self) -> Vec<u32> {
            self.reads.borrow().clone()
        }

        /// Queue status values for the next reads, one per read, before the
        /// fake's own busy, error and idle answers.
        pub(crate) fn script_status(&self, values: &[u32]) {
            *self.status_script.borrow_mut() = values.iter().copied().collect();
        }

        /// Present the controller as locked, with the unlock keys accepted, so
        /// the two key writes are part of the log a test compares.
        pub(crate) fn start_locked(&self) {
            *self.locked.borrow_mut() = true;
            *self.lock_clears.borrow_mut() = true;
        }

        /// What the part answers at an address that is not the controller's.
        ///
        /// The option register is read this way: it is part of the part, not of
        /// the register block the description names.
        pub(crate) fn set_word(&self, address: u32, value: u32) {
            self.memory.borrow_mut().insert(address, value);
        }
    }

    struct FakeAccess {
        writes: Rc<RefCell<Vec<(u32, u32)>>>,
        reads: Rc<RefCell<Vec<u32>>>,
        busy_polls: Rc<RefCell<u32>>,
        error: Rc<RefCell<bool>>,
        lock_clears: Rc<RefCell<bool>>,
        locked: Rc<RefCell<bool>>,
        initial_sp: Rc<RefCell<u32>>,
        memory: Rc<RefCell<std::collections::HashMap<u32, u32>>>,
        core_stuck: Rc<RefCell<bool>>,
        pending: u32,
        arg_address: u32,
        arg_value: u32,
        /// Where the routine was placed, remembered when the core is handed its
        /// program counter, so the fake can run what it was handed.
        routine_at: u32,
        registers: FlashRegisters,
        /// The second block the description named, when the part has one.
        second: Option<SecondBank>,
        /// Status reads still to be answered with the block's busy flag, so an
        /// operation is seen running before it is seen finishing. A block that
        /// names no completion flag of its own reports a finished operation by
        /// clearing this flag, so a fake that never set it would leave the wait
        /// with nothing to observe.
        running: u32,
        status_script: Rc<RefCell<std::collections::VecDeque<u32>>>,
    }

    impl FakeAccess {
        /// The block whose status, control or key register is at `address`.
        ///
        /// A part whose banks have a block each answers at two of them, so the
        /// fake has to know both: a test that drives the second bank checks that
        /// the operation really moved there, and the fake has to answer at the
        /// addresses the second block names rather than at the first one's.
        fn registers_here(&self, address: u32) -> Option<FlashRegisters> {
            let blocks = [
                Some(self.registers),
                self.second.and_then(|bank| bank.registers),
            ];
            blocks.into_iter().flatten().find(|block| {
                address == block.status
                    || address == block.control
                    || address == block.key
                    || block.program_key == Some(address)
            })
        }
    }

    impl TargetAccess for FakeAccess {
        fn read(&mut self, address: u32) -> Result<u32, SwdError> {
            self.reads.borrow_mut().push(address);
            if let Some(block) = self.registers_here(address) {
                if address == block.status {
                    if let Some(status) = self.status_script.borrow_mut().pop_front() {
                        return Ok(status);
                    }
                    if self.running > 0 {
                        self.running -= 1;
                        return Ok(block.busy_mask & !block.completion_bit);
                    }
                    let mut left = self.busy_polls.borrow_mut();
                    if *left > 0 {
                        *left -= 1;
                        return Ok(STATUS_BUSY);
                    }
                    if *self.error.borrow() {
                        return Ok(STATUS_BUSY | STATUS_ERRORS);
                    }
                    // An idle controller that has finished reports the
                    // completion flag its block keeps, which is what the wait
                    // polls for; a block that keeps none reports it by having
                    // cleared the busy flag above.
                    return Ok(block.completion_bit);
                }
                if address == block.control {
                    let locked = self.locked.borrow();
                    return Ok(if *locked { block.lock_bit } else { 0 });
                }
            }
            if let Some(word) = self.memory.borrow().get(&address) {
                return Ok(*word);
            }
            if address == 0x0800_0000 {
                return Ok(*self.initial_sp.borrow());
            }
            Ok(0)
        }

        fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError> {
            self.writes.borrow_mut().push((address, value));
            let keyed = self.registers_here(address);
            if *self.lock_clears.borrow() {
                if let Some(block) = keyed {
                    // The second key of the pair that opens the block is what
                    // unlocks it. A block with a key register of its own for the
                    // program memory opens only after that pair, which is the
                    // position the Lx block reports as `PRGLOCK`.
                    if Some(address) == block.program_key {
                        if value == LX_PRG_KEY2 {
                            *self.locked.borrow_mut() = false;
                        }
                    } else if address == block.key && value == KEY2 {
                        *self.locked.borrow_mut() = false;
                    }
                }
            }
            // A control word that selects an operation starts one, so the block
            // reports itself busy for the next status read. Only a block that
            // carries a busy mask can say that; the one that names none reports
            // completion with a flag instead.
            if let Some(block) = self.registers_here(address) {
                if address == block.control
                    && block.busy_mask != 0
                    && value & (block.start_bit | CONTROL_PROGRAM) != 0
                {
                    self.running = 1;
                }
            }
            // The routine the core is handed is one store followed by a
            // breakpoint. What lands in SRAM is kept so the store can be decoded
            // and run when the core is let go, which lets a test tell "the
            // routine ran" from "it never did" — and which store it was.
            if (SRAM_BASE..SRAM_BASE + 0x1_0000).contains(&address) {
                self.memory.borrow_mut().insert(address, value);
            }
            if address == DCRDR {
                self.pending = value;
            } else if address == DCRSR {
                if value == DCRSR_WRITE | u32::from(CORE_R0) {
                    self.arg_address = self.pending;
                } else if value == DCRSR_WRITE | u32::from(CORE_R1) {
                    self.arg_value = self.pending;
                } else if value == DCRSR_WRITE | u32::from(CORE_PC) {
                    self.routine_at = self.pending;
                }
            } else if address == DHCSR
                && value & crate::target::DHCSR_HALT == 0
                && !*self.core_stuck.borrow()
            {
                // Run the routine: its first halfword says how wide the store
                // is, so a routine that is not one of the two stores lands
                // nothing and the read-back that follows reports it.
                let at = self.arg_address & !3;
                let instruction = self
                    .memory
                    .borrow()
                    .get(&self.routine_at)
                    .copied()
                    .unwrap_or(0) as u16;
                let mut memory = self.memory.borrow_mut();
                let word = *memory.get(&at).unwrap_or(&0xFFFF_FFFF);
                let word = match instruction >> 12 {
                    // `STR R1,[R0]`: a whole word, one register wide.
                    0x6 => self.arg_value,
                    // `STRH R1,[R0]`: a halfword, in the half the address picks.
                    0x8 => {
                        if self.arg_address & 2 == 0 {
                            (word & 0xFFFF_0000) | (self.arg_value & 0xFFFF)
                        } else {
                            (word & 0x0000_FFFF) | ((self.arg_value & 0xFFFF) << 16)
                        }
                    }
                    _ => word,
                };
                memory.insert(at, word);
            }
            Ok(())
        }

        // The routine ends in a breakpoint, so the core is at rest after every
        // hand-over. The real transport reads DHCSR for this; without it the
        // core path cannot be exercised at all.
        fn core_halted(&mut self) -> Result<bool, SwdError> {
            Ok(true)
        }
    }

    #[test]
    fn a_blank_part_gets_a_routine_where_no_stack_would_be() {
        let port = FakePort::default();
        // An erased part: the first word of flash is all ones.
        *port.initial_sp.borrow_mut() = 0xFFFF_FFFF;
        let (outcome, writes) = port.run(|flash| {
            flash.program_via_core(0x0800_0000, &[0x11, 0x22, 0x33, 0x44], &mut |_, _| {})
        });
        assert!(
            outcome.is_ok(),
            "programming an erased part is the ordinary case: {outcome:?}"
        );
        assert_eq!(routine_address(&writes), Some(ROUTINE_WITHOUT_VECTORS));
    }

    #[test]
    fn the_routine_sits_below_the_stack_pointer_when_the_part_reports_one() {
        let port = FakePort::default();
        *port.initial_sp.borrow_mut() = 0x2000_0748;
        let (outcome, writes) =
            port.run(|flash| flash.program_via_core(0x0800_0000, &[0x11, 0x22], &mut |_, _| {}));
        assert!(outcome.is_ok(), "{outcome:?}");
        // 0x2000_0748 - 64, rounded down to a word.
        assert_eq!(routine_address(&writes), Some(0x2000_0708));
    }

    /// The routine's address is the value handed to the core just before its
    /// program counter is set.
    fn routine_address(writes: &[(u32, u32)]) -> Option<u32> {
        writes
            .windows(2)
            .find(|pair| pair[1].0 == DCRSR && pair[1].1 == DCRSR_WRITE | u32::from(CORE_PC))
            .map(|pair| pair[0].1)
    }

    #[test]
    fn a_core_that_never_runs_is_reported_instead_of_losing_the_write() {
        let port = FakePort::default();
        // An erased part, and a core that does not leave halt when it is let go.
        *port.initial_sp.borrow_mut() = 0xFFFF_FFFF;
        *port.core_stuck.borrow_mut() = true;
        let (outcome, _) =
            port.run(|flash| flash.program_via_core(0x0800_0000, &[0x11, 0x22], &mut |_, _| {}));
        let error = outcome.expect_err("a halfword that never landed must be reported");
        assert!(error.detail.contains("halfword not written"), "{error}");
    }

    #[test]
    fn unlocking_writes_both_keys_in_order_and_refuses_to_repeat() {
        let port = FakePort::default();
        *port.locked.borrow_mut() = true;
        *port.lock_clears.borrow_mut() = true;
        let (outcome, writes) = port.run(|flash| flash.erase_page(0));
        assert!(outcome.is_ok());

        let keys: Vec<u32> = writes
            .iter()
            .filter(|(at, _)| *at == FlashRegisters::f1().key)
            .map(|(_, value)| *value)
            .collect();
        assert_eq!(keys, vec![KEY1, KEY2]);
    }

    #[test]
    fn a_controller_that_stays_locked_is_reported_rather_than_used() {
        let port = FakePort::default();
        *port.locked.borrow_mut() = true;
        *port.lock_clears.borrow_mut() = false;
        let (outcome, _) = port.run(|flash| flash.erase_page(0));
        assert!(outcome.is_err());
    }

    #[test]
    fn an_erase_selects_the_page_then_starts_it() {
        let port = FakePort::default();
        *port.lock_clears.borrow_mut() = true;
        // Page 4 with a 1024 byte page is address 0x1000.
        let (outcome, writes) = port.run(|flash| flash.erase_page(0x1000));
        assert!(outcome.is_ok());

        let control = FlashRegisters::f1().control;
        let programmed: Vec<u32> = writes
            .iter()
            .filter(|(at, _)| *at == control)
            .map(|(_, value)| *value)
            .collect();
        // Select the operation, then the same value with the start bit. This
        // layout has no page number in the control register: the page is named
        // by the address written to the address register instead.
        assert_eq!(programmed[0], CONTROL_PAGE_ERASE);
        assert_eq!(programmed[1], CONTROL_PAGE_ERASE | CONTROL_START);
        // And the control register is cleared afterwards.
        assert_eq!(*programmed.last().unwrap(), 0);
    }

    #[test]
    fn the_lx_erase_writes_zero_to_the_pages_first_word_after_arming_it() {
        // The Lx block has no start bit and no address register: the operation
        // is armed with PROG|ERASE and then carried out by a whole word write
        // of zero to the page's first word (``). Every value
        // and its position is pinned, because a write of zero to any other word
        // would program that word instead of erasing the page.
        let port = FakePort::default();
        port.start_locked();
        let registers = FlashRegisters::from_numbers(
            Stm32Controller::Lx,
            0x4002_3C00,
            0x0000_0001,
            0x0000_0F00,
            0x0000_0208,
        );
        // The caller names a word inside the second page, not its first one.
        let (outcome, writes) =
            port.run_with(registers, 256, |flash| flash.erase_page(0x0800_01F0));
        assert!(outcome.is_ok(), "{outcome:?}");

        let key = 0x4002_3C0C;
        let program_key = 0x4002_3C10;
        let control = 0x4002_3C04;
        let status = 0x4002_3C18;
        assert_eq!(
            writes,
            vec![
                // PELOCK is cleared by the block's pair, PRGLOCK by the program
                // memory's pair (``).
                (key, 0x89AB_CDEF),
                (key, 0x0203_0405),
                (program_key, 0x8C9D_AEBF),
                (program_key, 0x1314_1516),
                // The latched flags are acknowledged before the operation.
                (status, 0x0000_0F02),
                // PROG|ERASE: the family's own select (``).
                (control, 0x0000_0208),
                // The page's first word, as a whole word, after the busy flag
                // was seen to clear (``).
                (0x0800_0100, 0x0000_0000),
                (control, 0),
            ]
        );
        // One status read after arming the control register and one after the
        // word write: the two waits the sequence makes.
        let status_reads = port.reads().iter().filter(|at| **at == status).count();
        assert_eq!(status_reads, 2, "{:08X?}", port.reads());
    }

    #[test]
    fn a_program_writes_halfwords_and_waits_after_each() {
        let port = FakePort::default();
        *port.lock_clears.borrow_mut() = true;
        let (outcome, writes) =
            port.run(|flash| flash.program(0x0800_0000, &[0x34, 0x12, 0x78, 0x56]));
        assert!(outcome.is_ok());

        // Only the writes into the flash itself, not the controller registers,
        // which sit higher in the address space.
        let data: Vec<(u32, u32)> = writes
            .iter()
            .filter(|(at, _)| (0x0800_0000..0x4000_0000).contains(at))
            .cloned()
            .collect();
        assert_eq!(
            data,
            vec![(0x0800_0000, 0x0000_1234), (0x0800_0002, 0x0000_5678)]
        );
    }

    #[test]
    fn an_odd_length_is_refused_before_anything_is_written() {
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| flash.program(0x0800_0000, &[1, 2, 3]));
        assert!(outcome.is_err());
        assert!(writes.is_empty());
    }

    #[test]
    fn the_core_routine_refuses_an_odd_length_before_touching_the_part() {
        let port = FakePort::default();
        let (outcome, writes) =
            port.run(|flash| flash.program_via_core(0x0800_0000, &[1, 2, 3], &mut |_, _| {}));
        let error = outcome.expect_err("three bytes must be refused");
        assert!(
            error.detail.contains("not a whole number of halfwords"),
            "{error}"
        );
        // The routine reads the initial stack pointer from 0x0800_0000 before
        // it does anything else, so an empty read log is the proof that the
        // length check returned first and no register was touched.
        assert!(writes.is_empty());
        assert!(port.reads.borrow().is_empty());
    }

    #[test]
    fn the_core_routine_refuses_a_single_byte() {
        let port = FakePort::default();
        let (outcome, writes) =
            port.run(|flash| flash.program_via_core(0x0800_0000, &[1], &mut |_, _| {}));
        let error = outcome.expect_err("a single byte must be refused");
        assert!(
            error.detail.contains("1 bytes is not a whole number"),
            "{error}"
        );
        assert!(writes.is_empty());
        assert!(port.reads.borrow().is_empty());
    }

    #[test]
    fn a_latched_error_stops_the_operation() {
        let port = FakePort::default();
        *port.lock_clears.borrow_mut() = true;
        *port.error.borrow_mut() = true;
        let (outcome, _) = port.run(|flash| flash.erase_page(0));
        assert!(outcome.is_err());
    }

    #[test]
    fn erasing_a_range_covers_every_page_it_touches() {
        let port = FakePort::default();
        *port.lock_clears.borrow_mut() = true;
        // Starting midway through a page, 3000 bytes spans three pages of 1024.
        let (outcome, writes) = port.run(|flash| flash.erase_range(0x1000, 3000, &mut |_, _| {}));
        assert!(outcome.is_ok());
        let control = FlashRegisters::f1().control;
        let selects = writes
            .iter()
            .filter(|(at, value)| *at == control && *value != 0 && *value & CONTROL_START == 0)
            .count();
        assert_eq!(selects, 3);
    }

    #[test]
    fn an_erase_stops_between_units_when_the_caller_says_so() {
        // Progress is also the only place a long operation can be stopped
        // without leaving the controller armed, so the callback's answer is
        // what turns into the `cancelled` error a deadline reports.
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.erase_range_until(0x0800_0000, 4096, &mut |done, total| {
                assert!(done > 0 && done <= total, "{done} of {total}");
                false
            })
        });
        let error = outcome.expect_err("the caller stopped the erase");
        assert_eq!(error.operation, "cancelled", "{error}");
        assert!(!writes.is_empty(), "one unit ran before the stop");
    }

    #[test]
    fn a_page_size_of_zero_is_refused_instead_of_dividing_by_it() {
        // The page size arrives from a caller, and the erase arithmetic divides
        // by it. A zero used to reach the division, which panics and takes the
        // sidecar process down with it.
        let state = FakePort::default();
        let registers = FlashRegisters::f1();
        let mut port = FakeAccess {
            writes: Rc::clone(&state.writes),
            reads: Rc::clone(&state.reads),
            busy_polls: Rc::clone(&state.busy_polls),
            error: Rc::clone(&state.error),
            lock_clears: Rc::clone(&state.lock_clears),
            locked: Rc::clone(&state.locked),
            initial_sp: Rc::clone(&state.initial_sp),
            memory: Rc::clone(&state.memory),
            core_stuck: Rc::clone(&state.core_stuck),
            status_script: Rc::clone(&state.status_script),
            pending: 0,
            arg_address: 0,
            arg_value: 0,
            routine_at: 0,
            registers,
            second: None,
            running: 0,
        };
        let mut flash = InternalFlash::new(&mut port, registers, 0);

        let error = flash
            .erase_range(0x0800_0000, 2048, &mut |_, _| {})
            .expect_err("a page size of zero must be refused");
        assert!(error.detail.contains("page size of zero"), "{error}");

        // Refused at the edge: nothing reaches the controller, and no poll
        // touches the part.
        assert!(state.writes.borrow().is_empty());
        assert!(state.reads.borrow().is_empty());
    }

    #[test]
    fn a_layout_without_an_address_register_is_refused_before_the_erase_starts() {
        // A controller that names the page in its control register has no
        // address register. An erase still asks for one when the description says
        // the page goes by address, and the answer has to be a refusal: a
        // stand-in address starts the erase at whatever that address names.
        let port = FakePort::default();
        *port.lock_clears.borrow_mut() = true;
        let registers = FlashRegisters {
            address: None,
            ..FlashRegisters::f1()
        };
        let (outcome, writes) = port.run_with(registers, 1024, |flash| flash.erase_page(0x1000));

        let error = outcome.expect_err("an erase with nowhere to put the page address");
        assert!(error.detail.contains("no address register"), "{error}");
        assert!(error.detail.contains("control register"), "{error}");
        // Refused before the block was touched at all, so it cannot have started
        // an erase on the way to reporting the problem.
        assert!(writes.is_empty());
        assert!(port.reads().is_empty());
    }

    #[test]
    fn every_controller_names_the_page_it_erases_one_way_or_another() {
        // A block that neither takes a page number in its control register, nor
        // has an address register, nor starts the erase with the page's first
        // word cannot be told which page to erase. The five descriptions have to
        // cover one of the three, and the Lx block is the only one that takes
        // the third way.
        let mut by_first_word = 0;
        for controller in [
            Stm32Controller::F1,
            Stm32Controller::F2,
            Stm32Controller::Lx,
            Stm32Controller::L4,
            Stm32Controller::H7,
        ] {
            let registers = FlashRegisters::from_numbers(
                controller,
                0x4002_0000,
                0,
                STATUS_ERRORS,
                CONTROL_PAGE_ERASE,
            );
            let names_a_page = registers.page_in_control
                || registers.address.is_some()
                || registers.erase_by_first_word;
            assert!(names_a_page, "{controller:?} cannot name a page");
            if registers.erase_by_first_word {
                by_first_word += 1;
                // The two ways are exclusive: a block that writes the page's
                // first word has neither a start bit nor an address register.
                assert!(registers.address.is_none(), "{controller:?}");
                assert_eq!(registers.start_bit, 0, "{controller:?}");
            }
        }
        assert_eq!(
            by_first_word, 1,
            "one block erases by the page's first word"
        );
    }

    /// A register description whose page number lives in the control register.
    ///
    /// One error bit and no busy mask, so the wait finishes on the completion
    /// flag this block keeps at bit 0 rather than on a busy flag: what these
    /// tests ask about is the page size and the bank bit, and the block's own
    /// completion position is the one the wait has to find.
    fn l4_registers() -> FlashRegisters {
        FlashRegisters::from_numbers(
            Stm32Controller::L4,
            0x4002_2000,
            0x0000_0000,
            0x0000_0002,
            0x0000_0002,
        )
    }

    /// Where the option word of a part in the L4 block is read.
    const OPTR: u32 = 0x4002_2020;

    /// Where a part of that family reports its capacity, in KiB.
    const SIZE_REG: u32 = 0x1FFF_75E0;

    /// The arrangement a family with one selecting bit describes.
    fn one_bit_geometry(page_single: u32, page_dual: u32) -> EraseGeometry {
        EraseGeometry {
            page_single,
            page_dual,
            bank_option: Some(BankOption {
                register: OPTR,
                dual_bit: 22,
                small_bit: 0,
                dual_bit_clear: false,
                dual_above_kb: 0,
            }),
            bank_select: 0x0000_0800,
            size_reg: SIZE_REG,
            max_capacity_kb: 2048,
            sector_map: SectorMap::Uniform,
            banks: 2,
            blocks_apart: false,
        }
    }

    /// Where a part with the stepped map reports its capacity, in KiB.
    ///
    /// The register the family table names for the F42x/43x and F469/479 parts,
    /// as the entry in `swd.toml` carries it (``).
    const STEPPED_SIZE_REG: u32 = 0x1FFF_7A22;
    /// Where that part's option word is read (``, `:1142`).
    const STEPPED_OPTR: u32 = 0x4002_3C14;

    /// The family entry the table writes for the parts whose sectors step.
    ///
    /// The map numbers are the ones `swd.toml` carries for `stm32_419`: 16 KiB
    /// smallest sector, 2048 KiB largest part, OPTCR bit 30 selecting the
    /// arrangement, two banks above 1024 KiB, and the second bank named by
    /// control bit 7 (``, `:1147`, `:633`, `:149`). The SR masks
    /// are the family's own: this block reports a finished operation by clearing
    /// its busy flag rather than with a flag of its own, so the wait needs the
    /// busy bit the record carries.
    fn stepped_family() -> FlashFamily {
        FlashFamily::from_numbers(
            Some(1),
            Some(0x4002_3C00),
            Some(2),
            Some(0x0001_0000),
            Some(0x0000_00F2),
            Some(0x0000_0002),
        )
        .expect("the F2 block")
        .with_banks(FamilyBanks {
            page_single: 16_384,
            page_dual: 16_384,
            banks: 2,
            regs_base_dual_offset: 0,
            size_reg: STEPPED_SIZE_REG,
            max_capacity_kb: 2048,
            option: Some(BankOption {
                register: STEPPED_OPTR,
                dual_bit: 30,
                small_bit: 0,
                dual_bit_clear: false,
                dual_above_kb: 1024,
            }),
            bank_select: 0x0000_0080,
            sector_uniform: false,
        })
        .expect("the entry is complete")
    }

    /// Where the parts of the widest stepped map report their capacity, in KiB,
    /// and where their option word is read.
    ///
    /// The addresses `swd.toml` carries for `stm32_451`, which are the ones the
    /// reference driver reads for this block (``, `:984`).
    const F451_SIZE_REG: u32 = 0x1FF0_F442;
    const F451_OPTR: u32 = 0x4002_3C14;

    /// The family entry the table writes for `stm32_451`.
    ///
    /// The map numbers are the ones `swd.toml` carries for that family: a 32 KiB
    /// smallest sector, so the rule makes the largest 256 KiB, 2048 KiB as the
    /// largest part, the single-bank arrangement named by a set bit 29 of the
    /// option word, and the second bank named by control bit 7. The SR masks are
    /// the family's own, for the same reason `stepped_family` carries them: the
    /// operation finishes by clearing the busy flag.
    fn f451_family() -> FlashFamily {
        FlashFamily::from_numbers(
            Some(1),
            Some(0x4002_3C00),
            Some(2),
            Some(0x0001_0000),
            Some(0x0000_00F2),
            Some(0x0000_0002),
        )
        .expect("the F2 block")
        .with_banks(FamilyBanks {
            page_single: 32_768,
            page_dual: 16_384,
            banks: 2,
            regs_base_dual_offset: 0,
            size_reg: F451_SIZE_REG,
            max_capacity_kb: 2048,
            option: Some(BankOption {
                register: F451_OPTR,
                dual_bit: 29,
                small_bit: 0,
                dual_bit_clear: true,
                dual_above_kb: 0,
            }),
            bank_select: 0x0000_0080,
            sector_uniform: false,
        })
        .expect("the entry is complete")
    }

    /// Key the part's reported capacity into the fake's memory, in KiB.
    fn report_capacity(port: &FakePort, kb: u16) {
        port.set_word(SIZE_REG & !3, u32::from(kb));
    }

    /// Key the capacity of a part whose size register is the stepped one.
    ///
    /// That register is the top halfword of a word, so the capacity sits in the
    /// top half of what this transport reads.
    fn report_stepped_capacity(port: &FakePort, kb: u16) {
        port.set_word(STEPPED_SIZE_REG & !3, u32::from(kb) << 16);
    }

    /// The control values an erase wrote, in order.
    fn control_writes(writes: &[(u32, u32)], control: u32) -> Vec<u32> {
        writes
            .iter()
            .filter(|(at, _)| *at == control)
            .map(|(_, value)| *value)
            .collect()
    }

    #[test]
    fn a_two_bank_part_names_the_second_bank_and_restarts_its_page_number() {
        // Same address, same part, two option words. Bit 22 set means the part
        // is in two-bank mode: its erase unit halves, the page number restarts
        // at the second bank, and the bank itself is named by its own bit. The
        // single-bank value here is the whole-space page 128 of 4096 byte pages;
        // the two-bank one is page 0 of the second bank of 2048 byte pages.
        let dual = FakePort::default();
        dual.set_word(OPTR, 1 << 22);
        report_capacity(&dual, 1024);
        let registers = l4_registers();
        let (outcome, writes) = dual.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(one_bit_geometry(4096, 2048)));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let dual_writes = control_writes(&writes, registers.control);
        assert_eq!(
            dual_writes[0],
            0x0000_0002 | 0x0000_0800,
            "{dual_writes:X?}"
        );

        let single = FakePort::default();
        single.set_word(OPTR, 0);
        report_capacity(&single, 1024);
        let (outcome, writes) = single.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(one_bit_geometry(4096, 2048)));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let single_writes = control_writes(&writes, registers.control);
        assert_eq!(
            single_writes[0],
            0x0000_0002 | (128 << 3),
            "{single_writes:X?}"
        );

        // And the two arrangements do not write the same word, which is the
        // whole point: one of them would have erased the other bank's page.
        assert_ne!(dual_writes[0], single_writes[0]);
    }

    #[test]
    fn the_erase_unit_follows_the_arrangement_the_part_reports() {
        // A run of 4096 bytes is one page in single-bank mode and two in
        // two-bank mode. The count is taken from the control writes rather than
        // from the caller's page size, which is what used to decide it.
        let registers = l4_registers();
        for (word, pages) in [(0u32, 1usize), (1 << 22, 2)] {
            let port = FakePort::default();
            port.set_word(OPTR, word);
            report_capacity(&port, 1024);
            let (outcome, writes) = port.run_with(registers, 4096, |flash| {
                flash.set_erase_geometry(Some(one_bit_geometry(4096, 2048)));
                flash.erase_range(0x0800_0000, 4096, &mut |_, _| {})
            });
            assert!(outcome.is_ok(), "{outcome:?}");
            let selects = control_writes(&writes, registers.control)
                .into_iter()
                .filter(|value| *value != 0 && value & (1 << 16) == 0)
                .count();
            assert_eq!(selects, pages, "option word 0x{word:08X}");
        }
    }

    #[test]
    fn a_capacity_of_zero_is_refused_by_name_before_anything_is_written() {
        // The register answers with a halfword; an erased or unprogrammed one
        // reads as zero, which is not a capacity. Half the capacity is where the
        // second bank's numbering starts, so a guess here erases the wrong page
        // of the wrong bank.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 22);
        // No capacity keyed in at all: the fake answers zero for any address it
        // does not know.
        let registers = l4_registers();
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(one_bit_geometry(4096, 2048)));
            flash.erase_page(0x0808_0000)
        });
        let error = outcome.expect_err("a part that reports no capacity must be refused");
        assert!(error.detail.contains("capacity_kb"), "{error}");
        assert!(error.detail.contains("reports 0 KiB"), "{error}");
        assert!(writes.is_empty());
        // Only the capacity word was read: the option word was never reached.
        assert_eq!(port.reads(), vec![SIZE_REG & !3]);
    }

    #[test]
    fn a_capacity_above_the_family_is_refused_by_name_before_anything_is_written() {
        // 4096 KiB is beyond the largest part of this family. Reading it as a
        // capacity would put the bank boundary above where the part's flash ends.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 22);
        report_capacity(&port, 4096);
        let registers = l4_registers();
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(one_bit_geometry(4096, 2048)));
            flash.erase_page(0x0808_0000)
        });
        let error = outcome.expect_err("a capacity beyond the family must be refused");
        assert!(error.detail.contains("reports 4096 KiB"), "{error}");
        assert!(writes.is_empty());
        assert_eq!(port.reads(), vec![SIZE_REG & !3]);
    }

    #[test]
    fn a_two_bank_part_without_a_bank_select_bit_is_refused_by_name() {
        // Writing the second bank's page number without the bit that names the
        // bank erases that page of the first bank instead.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 22);
        report_capacity(&port, 1024);
        let registers = l4_registers();
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            let mut geometry = one_bit_geometry(4096, 2048);
            geometry.bank_select = 0;
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0808_0000)
        });
        let error = outcome.expect_err("a two-bank part without a bank bit must be refused");
        assert!(error.detail.contains("bank_select"), "{error}");
        assert!(writes.is_empty());
    }

    #[test]
    fn the_capacity_side_chooses_the_page_size_and_the_bank_count() {
        // Two selecting bits, one for the family's largest capacity and one for
        // the parts below it. The capacity read from the part decides which one
        // applies, and with it the page size and whether a second bank exists at
        // all: 2048 KiB is two banks of 2048 byte pages, 1024 KiB is too when
        // bit 21 says so, and 512 KiB with the bit clear is one bank of 4096.
        let registers = l4_registers();
        let geometry = || {
            let mut geometry = one_bit_geometry(4096, 2048);
            if let Some(option) = geometry.bank_option.as_mut() {
                option.small_bit = 21;
            }
            geometry
        };

        // Largest part, its own bit set: two banks of 2048, boundary at 1 MiB.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 22);
        report_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry()));
            flash.erase_page(0x0810_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let largest = control_writes(&writes, registers.control)[0];
        assert_eq!(largest, 0x0000_0002 | 0x0000_0800, "{largest:08X}");

        // Half the family's capacity, its own bit set: two banks of 2048, and
        // the boundary is now at 512 KiB, so the same address is one bank along.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 21);
        report_capacity(&port, 1024);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry()));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let smaller = control_writes(&writes, registers.control)[0];
        assert_eq!(smaller, 0x0000_0002 | 0x0000_0800, "{smaller:08X}");

        // Below the top capacity with its own bit clear: one bank of 4096 byte
        // pages, so 256 KiB into the part is page 64 of the only bank.
        let port = FakePort::default();
        port.set_word(OPTR, 0);
        report_capacity(&port, 512);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry()));
            flash.erase_page(0x0804_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let single = control_writes(&writes, registers.control)[0];
        assert_eq!(single, 0x0000_0002 | (64 << 3), "{single:08X}");
        assert_ne!(single, largest);
    }

    #[test]
    fn the_largest_parts_bit_is_not_read_on_a_smaller_part() {
        // A 1 MiB part of a 2 MiB family describes its arrangement with bit 21.
        // Bit 22 is that part's largest sibling's bit, and reading it here would
        // answer the other arrangement: the test sets only bit 22, so a reader
        // that took the family's first bit would report two banks.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 22);
        report_capacity(&port, 1024);
        let registers = l4_registers();
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            let mut geometry = one_bit_geometry(8192, 4096);
            if let Some(option) = geometry.bank_option.as_mut() {
                option.small_bit = 21;
            }
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0800_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let writes = control_writes(&writes, registers.control);
        assert_eq!(writes[0], 0x0000_0002, "{writes:X?}");
    }

    #[test]
    fn the_smaller_of_two_selecting_bits_is_read_when_the_part_is_not_the_largest() {
        // A 1 MiB part of a 2 MiB family selects the arrangement with bit 21. It
        // has to be read there rather than at the largest part's bit, or the
        // answer is the other arrangement.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 21);
        report_capacity(&port, 1024);
        let registers = l4_registers();
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            let mut geometry = one_bit_geometry(8192, 4096);
            if let Some(option) = geometry.bank_option.as_mut() {
                option.small_bit = 21;
            }
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        // 1024 KiB in two banks of 4096 byte pages is 256 pages, so address
        // 0x0808_0000 is the first page of the second bank: page 0 with the bank
        // bit set.
        let writes = control_writes(&writes, registers.control);
        assert_eq!(writes[0], 0x0000_0002 | 0x0000_0800, "{writes:X?}");
    }

    #[test]
    fn a_part_whose_word_names_the_one_bank_arrangement_is_read_the_other_way() {
        // One family writes its choice the other way round: the bit set names
        // the single-bank arrangement. A description that only knows "set means
        // two banks" reads that part's default as two banks and halves its page
        // size.
        let registers = l4_registers();
        let mut geometry = one_bit_geometry(4096, 2048);
        if let Some(option) = geometry.bank_option.as_mut() {
            option.dual_bit = 29;
            option.dual_bit_clear = true;
        }

        // Bit clear is the two-bank arrangement: page 0 of the second bank.
        let port = FakePort::default();
        port.set_word(OPTR, 0);
        report_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let writes = control_writes(&writes, registers.control);
        assert_eq!(writes[0], 0x0000_0002 | 0x0000_0800, "{writes:X?}");

        // Bit set is the single-bank arrangement: page 128 of 4096 byte pages.
        let port = FakePort::default();
        port.set_word(OPTR, 1 << 29);
        report_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let writes = control_writes(&writes, registers.control);
        assert_eq!(writes[0], 0x0000_0002 | (128 << 3), "{writes:X?}");
    }

    #[test]
    fn a_capacity_above_the_threshold_is_two_banks_whether_the_bit_is_set_or_not() {
        // The largest parts of one family are two-bank whatever their word says,
        // because the choice that word carries only exists below that capacity.
        // Reading the bit alone would call such a part single-bank and erase the
        // first bank's page twice.
        let registers = l4_registers();
        let mut geometry = one_bit_geometry(4096, 2048);
        if let Some(option) = geometry.bank_option.as_mut() {
            option.dual_above_kb = 1024;
        }

        let port = FakePort::default();
        // The bit is clear, which below 1024 KiB would mean one bank.
        port.set_word(OPTR, 0);
        report_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 8192, |flash| {
            flash.set_erase_geometry(Some(geometry));
            flash.erase_page(0x0810_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let writes = control_writes(&writes, registers.control);
        assert_eq!(writes[0], 0x0000_0002 | 0x0000_0800, "{writes:X?}");
    }

    #[test]
    fn a_stepped_part_counts_its_sectors_by_the_rule_its_map_follows() {
        // The 2 MiB part is two banks of 4 × 16, 1 × 64 and 7 × 128 KiB; the
        // 1 MiB part is two banks of 4 × 16, 1 × 64 and 3 × 128 KiB. One rule,
        // two capacities, so the count and the boundary both move
        let family = stepped_family();
        let geometry = family
            .erase_geometry()
            .expect("the family describes its map")
            .expect("the family names an option bit");
        assert_eq!(geometry.sector_map, SectorMap::Stepped);

        let largest = geometry.sectors(2048, true).expect("the map");
        assert_eq!(largest.len(), 24, "{largest:?}");
        assert_eq!(
            largest[0],
            Sector {
                address: 0x0800_0000,
                size: 16 * 1024,
                number: 0,
                second_bank: false
            }
        );
        assert_eq!(
            largest[4],
            Sector {
                address: 0x0801_0000,
                size: 64 * 1024,
                number: 4,
                second_bank: false
            }
        );
        assert_eq!(
            largest[5],
            Sector {
                address: 0x0802_0000,
                size: 128 * 1024,
                number: 5,
                second_bank: false
            }
        );
        assert_eq!(
            largest[11],
            Sector {
                address: 0x080E_0000,
                size: 128 * 1024,
                number: 11,
                second_bank: false
            }
        );
        assert_eq!(
            largest[12],
            Sector {
                address: 0x0810_0000,
                size: 16 * 1024,
                number: 0,
                second_bank: true
            }
        );

        let smaller = geometry.sectors(1024, true).expect("the map");
        assert_eq!(smaller.len(), 16, "{smaller:?}");
        assert_eq!(
            smaller[7],
            Sector {
                address: 0x0806_0000,
                size: 128 * 1024,
                number: 7,
                second_bank: false
            }
        );
        assert_eq!(
            smaller[8],
            Sector {
                address: 0x0808_0000,
                size: 16 * 1024,
                number: 0,
                second_bank: true
            }
        );
        assert_eq!(
            smaller[12],
            Sector {
                address: 0x0809_0000,
                size: 64 * 1024,
                number: 4,
                second_bank: true
            }
        );
        // The same index is a different sector on the two parts, which is why the
        // map has to be built from the capacity the part reports.
        assert_ne!(smaller[12].address, largest[12].address);
    }

    #[test]
    fn a_single_bank_451_part_lays_out_twelve_sectors_by_the_rule() {
        // The family whose largest sector is 256 KiB, reporting its largest
        // capacity in one bank: four sectors of an eighth of 256 KiB, one of its
        // half, then seven of it, which is 4 × 32 + 128 + 7 × 256 = 2048 KiB and
        // twelve sectors.
        let family = f451_family();
        let geometry = family
            .erase_geometry()
            .expect("the family describes its map")
            .expect("the family names an option bit");
        assert_eq!(geometry.sector_map, SectorMap::Stepped);

        let sectors = geometry.sectors(2048, false).expect("the map");
        assert_eq!(sectors.len(), 12, "{sectors:?}");

        let sizes: Vec<u32> = sectors.iter().map(|sector| sector.size).collect();
        assert_eq!(
            sizes,
            vec![
                32 * 1024,
                32 * 1024,
                32 * 1024,
                32 * 1024,
                128 * 1024,
                256 * 1024,
                256 * 1024,
                256 * 1024,
                256 * 1024,
                256 * 1024,
                256 * 1024,
                256 * 1024,
            ],
            "{sizes:?}"
        );

        let addresses: Vec<u32> = sectors.iter().map(|sector| sector.address).collect();
        assert_eq!(
            addresses,
            vec![
                0x0800_0000,
                0x0800_8000,
                0x0801_0000,
                0x0801_8000,
                0x0802_0000,
                0x0804_0000,
                0x0808_0000,
                0x080C_0000,
                0x0810_0000,
                0x0814_0000,
                0x0818_0000,
                0x081C_0000,
            ],
            "{addresses:X?}"
        );

        // One bank of one part: the numbers run from the bank's first sector
        // with no restart, nothing carries the bit that names the other bank,
        // and the last sector ends exactly where 2048 KiB ends
        let numbers: Vec<u32> = sectors.iter().map(|sector| sector.number).collect();
        assert_eq!(numbers, (0..12u32).collect::<Vec<_>>(), "{numbers:?}");
        assert!(
            sectors.iter().all(|sector| !sector.second_bank),
            "{sectors:?}"
        );
        assert_eq!(
            sectors.last().map(|sector| sector.address + sector.size),
            Some(0x0820_0000)
        );
    }

    #[test]
    fn a_stepped_part_numbers_the_second_bank_from_its_own_first_sector() {
        // 2 MiB is two banks whatever the option word says, so
        // the capacity alone puts the boundary at 1 MiB. Sector 5 of the first
        // bank starts at 128 KiB, and the second bank's first sector is number 0
        // with the bank bit: the number is the map's own index, while the
        // address divided by 16 KiB would name 8 there.
        let family = stepped_family();
        let registers = family.registers();
        let geometry = family
            .erase_geometry()
            .expect("the family describes its map")
            .expect("the family names an option bit");

        for (address, expected) in [
            (0x0800_0000u32, 0x0000_0002u32),
            (0x0802_0000, 0x0000_0002 | (5 << 3)),
            (0x0810_0000, 0x0000_0002 | 0x0000_0080),
            (0x0812_0000, 0x0000_0002 | (5 << 3) | 0x0000_0080),
        ] {
            let port = FakePort::default();
            report_stepped_capacity(&port, 2048);
            let (outcome, writes) = port.run_with(registers, 16 * 1024, |flash| {
                flash.set_erase_geometry(Some(geometry));
                flash.erase_page(address)
            });
            assert!(outcome.is_ok(), "0x{address:08X}: {outcome:?}");
            assert_eq!(
                control_writes(&writes, registers.control)[0],
                expected,
                "0x{address:08X}"
            );
        }
    }

    #[test]
    fn a_stepped_range_selects_each_sector_it_touches_once() {
        // 160 KiB from the bottom covers the four 16 KiB sectors, the 64 KiB one
        // and the first 32 KiB of the 128 KiB one: six sectors numbered 0 to 5
        // by the map rather than by a fixed page size.
        let family = stepped_family();
        let registers = family.registers();
        let geometry = family
            .erase_geometry()
            .expect("the family describes its map")
            .expect("the family names an option bit");
        let options = [
            2,
            2 | (1 << 3),
            2 | (2 << 3),
            2 | (3 << 3),
            2 | (4 << 3),
            2 | (5 << 3),
        ];

        let port = FakePort::default();
        report_stepped_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 16 * 1024, |flash| {
            flash.set_erase_geometry(Some(geometry));
            flash.erase_range(0x0800_0000, 160 * 1024, &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let control = control_writes(&writes, registers.control);
        let selects: Vec<u32> = control
            .iter()
            .copied()
            .filter(|value| *value != 0 && value & (1 << 16) == 0)
            .collect();
        assert_eq!(selects, options, "{selects:X?}");
        // The shape of each erase is the one this path has always written: the
        // sector select, the same word with the start bit, then the register
        // cleared. Only the number in the first word comes from the map.
        assert_eq!(control.len(), 3 * options.len(), "{control:X?}");
        assert_eq!(
            &control[..3],
            &[0x0000_0002, 0x0001_0002, 0x0000_0000],
            "{control:X?}"
        );

        // A run that starts inside the last sector of the first bank and crosses
        // the boundary: the next select names the second bank and restarts at its
        // first sector.
        let port = FakePort::default();
        report_stepped_capacity(&port, 2048);
        let (outcome, writes) = port.run_with(registers, 16 * 1024, |flash| {
            flash.set_erase_geometry(Some(geometry));
            flash.erase_range(0x080F_0000, 0x2_0000, &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        let selects: Vec<u32> = control_writes(&writes, registers.control)
            .into_iter()
            .filter(|value| *value != 0 && value & (1 << 16) == 0)
            .collect();
        assert_eq!(
            selects,
            vec![
                0x0000_0002 | (11 << 3),
                0x0000_0002 | 0x0000_0080,
                0x0000_0002 | (1 << 3) | 0x0000_0080,
                0x0000_0002 | (2 << 3) | 0x0000_0080,
                0x0000_0002 | (3 << 3) | 0x0000_0080,
            ],
            "{selects:X?}"
        );
    }
}

#[cfg(test)]
mod family_tests {
    use super::*;

    fn params(controller: Stm32Controller, regs_base: u32) -> FamilyParams {
        FamilyParams {
            controller,
            regs_base,
            page_single: 2048,
            page_dual: 2048,
            size_reg: 0x1FFF_75E0,
            block: if controller == Stm32Controller::H7 {
                32
            } else {
                2
            },
        }
    }

    /// The four addresses one controller's row places, read at one base.
    fn placed(controller: Stm32Controller, base: u32) -> (u32, u32, u32, Option<u32>) {
        let registers = FlashRegisters::from_family(&params(controller, base));
        (
            registers.key,
            registers.status,
            registers.control,
            registers.address,
        )
    }

    #[test]
    fn the_f1_block_is_the_one_that_keeps_an_address_register() {
        // KEYR, :34 SR, :35 CR, :36 AR, as offsets from the
        // block's base. Getting any of them wrong writes the unlock values into
        // an unrelated register.
        let base = 0x4002_2000;
        assert_eq!(
            placed(Stm32Controller::F1, base),
            (base + 0x04, base + 0x0C, base + 0x10, Some(base + 0x14))
        );
        // And the row describes the block that was compiled in, register for
        // register: an operation that names a family and one that names none
        // have to address the same part.
        let from_row = FlashRegisters::from_family(&params(Stm32Controller::F1, base));
        let built_in = FlashRegisters::f1();
        assert_eq!(from_row.key, built_in.key);
        assert_eq!(from_row.status, built_in.status);
        assert_eq!(from_row.control, built_in.control);
        assert_eq!(from_row.address, built_in.address);
        assert_eq!(from_row.start_bit, built_in.start_bit);
        assert_eq!(from_row.error_mask, built_in.error_mask);
        assert_eq!(from_row.page_erase, built_in.page_erase);
    }

    #[test]
    fn the_f2_block_has_no_address_register_to_erase_through() {
        // KEYR, :132 SR, :133 CR. The register at +0x14 is the
        // option word (:134), not an address, and the sector number goes into
        // the control register instead (:149, :638).
        let base = 0x4002_3C00;
        assert_eq!(
            placed(Stm32Controller::F2, base),
            (base + 0x04, base + 0x0C, base + 0x10, None)
        );
        assert!(FlashRegisters::from_family(&params(Stm32Controller::F2, base)).page_in_control);
    }

    #[test]
    fn the_lx_block_keeps_its_control_register_where_the_f1_block_keeps_its_key() {
        // PECR, :31 PEKEYR, :34 SR. The control register is the
        // one at +0x04, the two unlock values go to the key at +0x0C, the
        // status is the one at +0x18, and no register takes a page address.
        let base = 0x4002_3C00;
        assert_eq!(
            placed(Stm32Controller::Lx, base),
            (base + 0x0C, base + 0x18, base + 0x04, None)
        );
    }

    #[test]
    fn the_f1_layout_is_the_block_that_was_checked_against_the_reference() {
        // Written out as the addresses themselves, not as a base plus an offset:
        // the whole point of describing each register separately is that these
        // four numbers stay exactly what they were.
        let registers = FlashRegisters::f1();
        assert_eq!(registers.key, 0x4002_2004);
        assert_eq!(registers.status, 0x4002_200C);
        assert_eq!(registers.control, 0x4002_2010);
        assert_eq!(registers.address, Some(0x4002_2014));
        assert!(!registers.page_in_control);
    }

    #[test]
    fn the_h7_controller_puts_the_status_register_above_the_control_register() {
        // The block that a single shared offset table gets wrong: status is at
        // +0x10 and control at +0x0C, the reverse of the F1 order, and there is
        // no address register because the page address goes into the control
        // register.
        let base = 0x5200_2000;
        let registers = FlashRegisters::from_family(&params(Stm32Controller::H7, base));
        assert_eq!(registers.key, base + 0x04);
        assert_eq!(registers.status, base + 0x10);
        assert_eq!(registers.control, base + 0x0C);
        assert!(registers.address.is_none());
        // And the polled status register is not the control register, which is
        // the failure a shared table produces: the wait would read the operation
        // selects and never see the end-of-operation flag.
        assert_ne!(registers.status, registers.control);
    }

    #[test]
    fn the_l4_block_moves_the_key_and_the_status_above_the_f1_block() {
        // KEYR 0x008, :189 SR 0x010, :190 CR 0x014, and no
        // register at all for a page address: the sector number goes into the
        // control register (:1462). The key sits one word above the F1 one and
        // the status and control registers follow it up.
        let base = 0x4002_2000;
        assert_eq!(
            placed(Stm32Controller::L4, base),
            (base + 0x08, base + 0x10, base + 0x14, None)
        );
    }

    #[test]
    fn the_start_bit_is_not_the_same_on_every_controller() {
        assert_eq!(Stm32Controller::F1.start_bit(), 1 << 6);
        // Lx starts the erase with the write of zero to the page's first word
        // (``), not with a control bit.
        assert_eq!(Stm32Controller::Lx.start_bit(), 0);
        assert!(Stm32Controller::Lx.erases_by_first_word());
        assert_eq!(Stm32Controller::F2.start_bit(), 1 << 16);
        assert_eq!(Stm32Controller::L4.start_bit(), 1 << 16);
        // H7 encodes the whole control word per part; a fixed bit here would be
        // an invention.
        assert_eq!(Stm32Controller::H7.start_bit(), 0);
        assert!(Stm32Controller::H7.encodes_control_per_part());
        // Only the Lx block starts an erase with the page word.
        for controller in [
            Stm32Controller::F1,
            Stm32Controller::F2,
            Stm32Controller::L4,
            Stm32Controller::H7,
        ] {
            assert!(!controller.erases_by_first_word(), "{controller:?}");
        }
    }

    #[test]
    fn the_page_is_named_by_address_only_on_the_older_controllers() {
        assert!(!Stm32Controller::F1.page_in_control());
        assert!(!Stm32Controller::Lx.page_in_control());
        assert!(Stm32Controller::F2.page_in_control());
        assert!(Stm32Controller::L4.page_in_control());
        assert!(Stm32Controller::H7.page_in_control());
    }

    #[test]
    fn the_completion_flag_sits_where_its_own_block_puts_it() {
        // EOP bit 5 EOP bit 0 EOP
        // bit 1. The F2 block names no flag of its own: a
        // finished operation there is one whose busy flag has cleared (:289).
        //
        // The H7 controller names none either, and for the same reason: its
        // parts report a finished operation by clearing the queue-busy bit
        //. The one H7 family that does
        // latch a flag is the H7R/S one, EOPF at bit 16 (:100), and that bit is
        // its own rather than the controller's: it is carried by the family.
        assert_eq!(Stm32Controller::F1.completion_bit(), 1 << 5);
        assert_eq!(Stm32Controller::F2.completion_bit(), 0);
        assert_eq!(Stm32Controller::Lx.completion_bit(), 1 << 1);
        assert_eq!(Stm32Controller::L4.completion_bit(), 1 << 0);
        assert_eq!(Stm32Controller::H7.completion_bit(), 0);
    }

    #[test]
    fn no_block_reports_completion_with_a_bit_its_families_call_an_error() {
        // The failure this pairing keeps out: an erase that finished reported
        // 0x20, and the F2 and L4 masks read that as a programming alignment
        // error, so the path called a completed
        // erase a failed one.
        for (controller, error_mask) in [
            (Stm32Controller::F2, 0x0000_00F2u32),
            (Stm32Controller::L4, 0x0000_00FA),
        ] {
            let completion = controller.completion_bit();
            assert_eq!(completion & error_mask, 0, "{controller:?}");
        }
    }

    #[test]
    fn the_lock_bit_is_not_the_same_on_every_controller() {
        // LOCK bit 7 and bit 31,
        // bit 0. The Lx block has two locks, PELOCK at bit 0 and
        // PRGLOCK at bit 1: the program memory opens only when
        // both are clear (:1108, :1128). Bit 7 is part of a sector number on the
        // blocks that take one in the control register, so a fixed position
        // there would read a locked part as unlocked.
        assert_eq!(Stm32Controller::F1.lock_bit(), 1 << 7);
        assert_eq!(Stm32Controller::F2.lock_bit(), 1 << 31);
        assert_eq!(Stm32Controller::Lx.lock_bit(), (1 << 0) | (1 << 1));
        assert_eq!(Stm32Controller::L4.lock_bit(), 1 << 31);
        assert_eq!(Stm32Controller::H7.lock_bit(), 1 << 0);
    }

    #[test]
    fn a_family_with_a_missing_field_is_refused_by_name() {
        let error = family_params(
            Some(Stm32Controller::L4),
            Some(0x4002_2000),
            Some(2048),
            Some(2048),
            None,
            Some(8),
        )
        .expect_err("size_reg is missing");
        assert!(error.detail.contains("size_reg"), "{error}");
        let error = family_params(
            None,
            Some(0x4002_2000),
            Some(2048),
            Some(2048),
            Some(0x1FFF_75E0),
            Some(2),
        )
        .expect_err("controller is missing");
        assert!(error.detail.contains("controller"), "{error}");
    }
}

#[cfg(test)]
mod mechanism_tests {
    use super::tests::FakePort;
    use super::*;

    fn params(controller: Stm32Controller, block: u32) -> FamilyParams {
        FamilyParams {
            controller,
            regs_base: 0x4002_2000,
            page_single: 2048,
            page_dual: 2048,
            size_reg: 0x1FFF_75E0,
            block,
        }
    }

    #[test]
    fn the_start_bit_used_by_an_erase_comes_from_the_controller() {
        // The register description is what the erase path reads, so this is the
        // value that actually decides where the erase starts.
        let f1 = FlashRegisters::from_family(&params(Stm32Controller::F1, 2));
        let f2 = FlashRegisters::from_family(&params(Stm32Controller::F2, 2));
        assert_eq!(f1.start_bit, 1 << 6);
        assert_eq!(f2.start_bit, 1 << 16);
        assert_ne!(f1.start_bit, f2.start_bit);
    }

    #[test]
    fn a_halfword_step_hands_the_core_the_same_words_as_before() {
        // The whole write log for two halfwords, pinned rather than sampled: the
        // routine, the program select, one eight word burst per halfword, then
        // the select cleared. A change to the hand-over shows up here instead of
        // on a part.
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.program_via_core(0x0800_0000, &[0x11, 0x22, 0x33, 0x44], &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        let registers = FlashRegisters::f1();
        let mut expected = vec![
            (ROUTINE_WITHOUT_VECTORS, ROUTINE_HALFWORD),
            (registers.control, CONTROL_PROGRAM),
        ];
        for (at, value) in [
            (0x0800_0000u32, 0x0000_2211u32),
            (0x0800_0002u32, 0x0000_4433u32),
        ] {
            expected.extend([
                (registers.status, STATUS_CLEAR),
                (DCRDR, at),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_R0)),
                (DCRDR, value),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_R1)),
                (DCRDR, ROUTINE_WITHOUT_VECTORS),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_PC)),
                (DHCSR, DHCSR_KEY | DHCSR_ENABLE),
            ]);
        }
        expected.push((registers.control, 0));
        assert_eq!(writes, expected);
    }

    #[test]
    fn a_word_step_hands_over_a_whole_word() {
        // Four bytes a step is one `STR R1,[R0]`, so the value handed to the core
        // has to be the whole word rather than one half of it.
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(4);
            flash.program_via_core(
                0x0800_0000,
                &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
                &mut |_, _| {},
            )
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        assert_eq!(
            writes
                .iter()
                .find(|(at, _)| *at == ROUTINE_WITHOUT_VECTORS)
                .map(|(_, value)| *value),
            Some(ROUTINE_WORD),
            "the routine placed is the word store"
        );

        let handed: Vec<u32> = writes
            .iter()
            .filter(|(at, _)| *at == DCRDR)
            .map(|(_, value)| *value)
            .collect();
        assert!(handed.contains(&0x4433_2211), "the first word: {handed:X?}");
        assert!(
            handed.contains(&0x8877_6655),
            "the second word: {handed:X?}"
        );
        assert!(
            !handed.contains(&0x0000_2211),
            "nothing was narrowed to a halfword: {handed:X?}"
        );

        // And the fake core ran the store it was handed, so the read-back that
        // confirms the routine ran compared the word it should have.
        assert_eq!(port.stored(0x0800_0000), Some(0x4433_2211));
        assert_eq!(port.stored(0x0800_0004), Some(0x8877_6655));
    }

    /// The (address, value) pairs the core was handed, in order.
    ///
    /// Each hand-over puts the address in the data register and then selects R0,
    /// and the value the same way for R1, so the logged writes say exactly what
    /// the core was asked to store and where.
    fn handed_words(writes: &[(u32, u32)]) -> Vec<(u32, u32)> {
        let mut handed = Vec::new();
        let mut data = 0u32;
        let mut address = None;
        for (at, value) in writes {
            if *at == DCRDR {
                data = *value;
            } else if *at == DCRSR && *value == DCRSR_WRITE | u32::from(CORE_R0) {
                address = Some(data);
            } else if *at == DCRSR && *value == DCRSR_WRITE | u32::from(CORE_R1) {
                if let Some(at) = address.take() {
                    handed.push((at, data));
                }
            }
        }
        handed
    }

    #[test]
    fn a_sixteen_byte_step_is_four_word_stores_and_one_wait() {
        // A part whose step is sixteen bytes takes the group as one operation:
        // four word stores, the flags cleared once before the first of them, and
        // the completion check once after the last. Waiting or clearing between
        // the stores would acknowledge a completion the group has not reached.
        let port = FakePort::default();
        let data: Vec<u8> = (0..16u8).map(|byte| byte + 1).collect();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(16);
            flash.program_via_core(0x0800_0000, &data, &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        let registers = FlashRegisters::f1();
        // The store the core is given is the word one, four times over.
        assert_eq!(
            writes
                .iter()
                .find(|(at, _)| *at == ROUTINE_WITHOUT_VECTORS)
                .map(|(_, value)| *value),
            Some(ROUTINE_WORD),
            "a group is delivered in word stores"
        );
        assert_eq!(
            handed_words(&writes),
            vec![
                (0x0800_0000, 0x0403_0201),
                (0x0800_0004, 0x0807_0605),
                (0x0800_0008, 0x0c0b_0a09),
                (0x0800_000c, 0x100f_0e0d),
            ],
            "four word stores, in order, one word each"
        );

        let clears = writes
            .iter()
            .filter(|(at, value)| *at == registers.status && *value == STATUS_CLEAR)
            .count();
        assert_eq!(clears, 1, "the flags are cleared once per step");
        let clear_at = writes
            .iter()
            .position(|(at, value)| *at == registers.status && *value == STATUS_CLEAR)
            .expect("the step clears the flags");
        let first_store = writes
            .iter()
            .position(|(at, _)| *at == DCRDR)
            .expect("the step hands something over");
        assert!(
            clear_at < first_store,
            "the clear comes at the head of the step"
        );

        // One status read for four stores: the completion check ran once, after
        // the group, rather than once per store.
        assert_eq!(
            port.reads()
                .iter()
                .filter(|at| **at == registers.status)
                .count(),
            1,
            "four stores, one completion check"
        );

        // And the fake core ran every store it was handed.
        assert_eq!(port.stored(0x0800_0000), Some(0x0403_0201));
        assert_eq!(port.stored(0x0800_0004), Some(0x0807_0605));
        assert_eq!(port.stored(0x0800_0008), Some(0x0c0b_0a09));
        assert_eq!(port.stored(0x0800_000c), Some(0x100f_0e0d));
    }

    #[test]
    fn an_eight_byte_step_is_two_word_stores_and_one_wait() {
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(8);
            flash.program_via_core(
                0x0800_0000,
                &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
                &mut |_, _| {},
            )
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        let registers = FlashRegisters::f1();
        assert_eq!(
            handed_words(&writes),
            vec![(0x0800_0000, 0x4433_2211), (0x0800_0004, 0x8877_6655)],
            "two word stores, in order"
        );
        assert_eq!(
            writes
                .iter()
                .filter(|(at, value)| *at == registers.status && *value == STATUS_CLEAR)
                .count(),
            1,
            "one clear for the step"
        );
        assert_eq!(
            port.reads()
                .iter()
                .filter(|at| **at == registers.status)
                .count(),
            1,
            "two stores, one completion check"
        );
    }

    #[test]
    fn a_wide_step_refuses_a_run_that_is_not_whole_steps() {
        // Twelve bytes is one step of eight and four over, so the run is refused
        // by the name of the step it does not divide into.
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(8);
            flash.program_via_core(0x0800_0000, &[0u8; 12], &mut |_, _| {})
        });
        let error = outcome.expect_err("twelve bytes is not a whole number of steps");
        assert!(
            error
                .detail
                .contains("12 bytes is not a whole number of 8 byte steps"),
            "{error}"
        );
        // Refused before the part is touched at all.
        assert!(writes.is_empty());
        assert!(port.reads().is_empty());
    }

    #[test]
    fn a_width_that_is_not_a_step_is_refused_by_name() {
        for width in [1usize, 6, 64] {
            let port = FakePort::default();
            let (outcome, writes) = port.run(|flash| {
                flash.set_program_width(width);
                flash.program_via_core(0x0800_0000, &[0u8; 64], &mut |_, _| {})
            });
            let error = outcome.expect_err("a width no store covers must be refused");
            assert!(
                error.detail.contains(&format!(
                    "a {width} byte step is not a width this path writes"
                )),
                "{error}"
            );
            assert!(writes.is_empty(), "{width} wrote a register");
            assert!(port.reads().is_empty(), "{width} read the part");
        }
    }

    #[test]
    fn a_word_step_refuses_a_run_that_is_not_whole_words() {
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(4);
            flash.program_via_core(
                0x0800_0000,
                &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66],
                &mut |_, _| {},
            )
        });
        let error = outcome.expect_err("six bytes is not a whole number of words");
        assert!(
            error
                .detail
                .contains("6 bytes is not a whole number of words"),
            "{error}"
        );
        assert!(writes.is_empty());
    }

    #[test]
    fn a_word_step_off_its_boundary_is_refused() {
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.set_program_width(4);
            flash.program_via_core(0x0800_0002, &[0x11, 0x22, 0x33, 0x44], &mut |_, _| {})
        });
        let error = outcome.expect_err("a word step off a word boundary must be refused");
        assert!(error.detail.contains("not on its boundary"), "{error}");
        assert!(writes.is_empty());
    }
}

#[cfg(test)]
mod family_parameter_tests {
    use super::tests::FakePort;
    use super::*;

    /// A complete description for the default layout, with the two masks under
    /// test.
    fn description(error_mask: u32, page_erase: u32) -> FlashFamily {
        FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(1),
            Some(error_mask),
            Some(page_erase),
        )
        .expect("a complete description")
    }

    #[test]
    fn the_error_mask_decides_which_status_bits_fail_an_operation() {
        // Bit 4 in the status the fake hands back. One description calls it an
        // error, so the operation must stop; another does not, so the same value
        // is passed over for the completion that follows.
        let port = FakePort::default();
        port.script_status(&[1 << 4]);
        let (outcome, _) = port.run_with(
            description(1 << 4, CONTROL_PAGE_ERASE).registers(),
            1024,
            |flash| flash.erase_page(0),
        );
        let error = outcome.expect_err("bit 4 is an error under this mask");
        assert!(error.detail.contains("reports an error"), "{error}");

        let port = FakePort::default();
        port.script_status(&[1 << 4]);
        let (outcome, _) = port.run_with(
            description(1 << 2, CONTROL_PAGE_ERASE).registers(),
            1024,
            |flash| flash.erase_page(0),
        );
        assert!(
            outcome.is_ok(),
            "bit 4 is not an error under the other mask: {outcome:?}"
        );
    }

    #[test]
    fn the_page_erase_bits_written_come_from_the_family() {
        // A select that is not the compiled-in one: the control register has to
        // receive the family's bits, while the start bit still comes from the
        // controller.
        let registers = description(1 << 2, 1 << 2).registers();
        let port = FakePort::default();
        let (outcome, writes) = port.run_with(registers, 1024, |flash| flash.erase_page(0x1000));
        assert!(outcome.is_ok(), "{outcome:?}");

        let written: Vec<u32> = writes
            .iter()
            .filter(|(at, _)| *at == registers.control)
            .map(|(_, value)| *value)
            .collect();
        assert_eq!(written[0], 1 << 2, "the select is the family's");
        assert_eq!(
            written[1],
            (1 << 2) | registers.start_bit,
            "the start bit is the controller's"
        );
        assert_ne!(written[0], CONTROL_PAGE_ERASE, "not the compiled-in select");
        assert_eq!(
            *written.last().unwrap(),
            0,
            "the control register is cleared"
        );
    }

    #[test]
    fn an_operation_without_a_family_keeps_the_pinned_write_log() {
        // The same log the halfword test pins. An operation that names no family
        // keeps the default description, so it has to produce byte for byte the
        // same traffic as before the optional description existed.
        let port = FakePort::default();
        let (outcome, writes) = port.run(|flash| {
            flash.program_via_core(0x0800_0000, &[0x11, 0x22, 0x33, 0x44], &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        let registers = FlashRegisters::f1();
        let mut expected = vec![
            (ROUTINE_WITHOUT_VECTORS, ROUTINE_HALFWORD),
            (registers.control, CONTROL_PROGRAM),
        ];
        for (at, value) in [
            (0x0800_0000u32, 0x0000_2211u32),
            (0x0800_0002u32, 0x0000_4433u32),
        ] {
            expected.extend([
                (registers.status, STATUS_CLEAR),
                (DCRDR, at),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_R0)),
                (DCRDR, value),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_R1)),
                (DCRDR, ROUTINE_WITHOUT_VECTORS),
                (DCRSR, DCRSR_WRITE | u32::from(CORE_PC)),
                (DHCSR, DHCSR_KEY | DHCSR_ENABLE),
            ]);
        }
        expected.push((registers.control, 0));
        assert_eq!(writes, expected);
    }

    #[test]
    fn a_family_with_a_zero_or_missing_mask_is_refused_by_name() {
        let error = FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(1),
            Some(0),
            Some(2),
        )
        .expect_err("a zero error mask is not a description");
        assert!(error.detail.contains("sr_error_mask"), "{error}");

        let error =
            FlashFamily::from_numbers(Some(0), Some(0x4002_2000), Some(2), Some(1), None, Some(2))
                .expect_err("a missing error mask is not a description");
        assert!(error.detail.contains("sr_error_mask"), "{error}");

        let error = FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(1),
            Some(2),
            Some(0),
        )
        .expect_err("a zero page erase mask is not a description");
        assert!(error.detail.contains("cr_page_erase"), "{error}");

        let error = FlashFamily::from_numbers(
            Some(0xff),
            Some(0x4002_2000),
            Some(2),
            Some(1),
            Some(2),
            Some(2),
        )
        .expect_err("an unknown controller is not a layout");
        assert!(error.detail.contains("controller"), "{error}");
    }

    #[test]
    fn a_complete_family_places_the_registers_and_keeps_its_masks() {
        let registers = description(0x14, 0x4).registers();
        assert_eq!(registers.key, 0x4002_2004);
        assert_eq!(registers.status, 0x4002_200C);
        assert_eq!(registers.control, 0x4002_2010);
        assert_eq!(registers.address, Some(0x4002_2014));
        assert_eq!(registers.busy_mask, 1);
        assert_eq!(registers.error_mask, 0x14);
        assert_eq!(registers.page_erase, 0x4);
        assert_eq!(registers.start_bit, CONTROL_START);
    }
}

#[cfg(test)]
mod record_equivalence_tests {
    use super::tests::FakePort;
    use super::*;

    /// The record the family table writes for the F1 controller.
    ///
    /// These are the numbers that used to exist only as the compiled-in block,
    /// as the table carries them: no page of its own, no busy bit, and the
    /// controller's own error and page erase bits.
    fn f1_record() -> upt_chipdb::FamilyRecord {
        upt_chipdb::FamilyRecord {
            device_id: "410".into(),
            controller: 0,
            flags: 8,
            page: 0,
            page_dual: 0,
            regs_base: 0x4002_2000,
            regs_base_dual_offset: 0,
            size_reg: 0x1FFF_F7E0,
            block: 2,
            sr_bsy_mask: 0,
            sr_error_mask: 0x14,
            cr_page_erase: 0x02,
            cr_mass_erase: 0x04,
            optr_reg: 0,
            optr_dual_bit: 0,
            optr_dual_bit_small: 0,
            cr_bker: 0,
            max_flash_kb: 0,
            optr_dual_bit_clear: false,
            dual_above_kb: 0,
            sector_uniform: true,
            control_encoded: false,
            cr_start_bit: 0,
            cr_page_shift: 0,
            cr_completion_bit: 0,
            cr_psize: 0,
            cr_program: 0,
            regs_key: 0,
            regs_status: 0,
            regs_control: 0,
            regs_clear: 0,
        }
    }

    /// The register description an operation carries, built from a record the
    /// way the layer that read the library builds it.
    fn registers_of(record: &upt_chipdb::FamilyRecord) -> FlashRegisters {
        FlashFamily::from_numbers(
            Some(record.controller),
            Some(record.regs_base),
            Some(u32::from(record.block)),
            Some(record.sr_bsy_mask),
            Some(record.sr_error_mask),
            Some(record.cr_page_erase),
        )
        .expect("the record describes the controller")
        .registers()
    }

    /// Everything one erase and one two halfword program asked the part to do.
    fn write_log(registers: FlashRegisters) -> Vec<(u32, u32)> {
        let port = FakePort::default();
        let (outcome, writes) = port.run_with(registers, 1024, |flash| {
            flash.erase_page(0x0800_0000)?;
            flash.program_via_core(0x0800_0000, &[0x11, 0x22, 0x33, 0x44], &mut |_, _| {})
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        writes
    }

    #[test]
    fn a_record_described_operation_writes_the_same_log_as_the_default_block() {
        // The first family to travel as data has to be indistinguishable from
        // the block that was compiled in: an operation that carries the record
        // and one that carries nothing must put the same bytes on the wire,
        // down to the order of the accesses.
        let with_record = write_log(registers_of(&f1_record()));
        let without = write_log(FlashRegisters::f1());
        assert!(!with_record.is_empty(), "the log is the evidence");
        assert_eq!(with_record, without);
    }
}

#[cfg(test)]
mod store_encoding_tests {
    use super::*;

    #[test]
    fn the_halfword_routine_still_writes_one_register() {
        // STRH moves a single halfword from R1, which is the store a part that
        // takes two bytes at a time accepts.
        let halfword = ROUTINE_HALFWORD;
        let first = (halfword & 0xFFFF) as u16;
        assert_eq!(first & 0xF800, 0x8000, "STRH opcode");
        assert_ne!(first & 0xF800, 0xC000, "not a store-multiple of a list");
    }

    #[test]
    fn the_word_routine_is_one_word_store_then_a_breakpoint() {
        // Decoded rather than restated: `0110 0 imm5 Rn Rt` with bit 11 clear is
        // the store form, imm5 = 0 takes the address from R0 and Rt = R1 carries
        // the value, so the first halfword has to be exactly 0x6001. The second
        // is `1011 1110 imm8` with imm8 = 0, which stops the core so the caller
        // can see the result.
        let first = (ROUTINE_WORD & 0xFFFF) as u16;
        let second = (ROUTINE_WORD >> 16) as u16;
        assert_eq!(first, 0x6001, "STR R1,[R0]");
        assert_eq!((first >> 12) & 0xF, 0x6, "immediate-offset store");
        assert_eq!((first >> 11) & 1, 0, "store rather than load");
        assert_eq!((first >> 6) & 0x1F, 0, "no offset in the instruction");
        assert_eq!((first >> 3) & 0x7, 0, "base register R0");
        assert_eq!(first & 0x7, 1, "value register R1");
        assert_eq!(second, 0xBE00, "BKPT 0");
    }
}

#[cfg(test)]
mod second_bank_tests {
    use super::tests::FakePort;
    use super::*;

    /// The numbers the family table carries for the XL part: one register base,
    /// `0x40` between that base and the second bank's block, two banks, and a
    /// largest capacity of 1024 KiB (``, `:926-930`).
    fn xl_family() -> FlashFamily {
        FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(0),
            Some(STATUS_ERRORS),
            Some(CONTROL_PAGE_ERASE),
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
        .expect("the entry is complete")
    }

    /// The same family with the second block left out: a part that presents two
    /// banks and describes neither a block nor a bit for the second one.
    fn two_banks_without_a_second_block() -> FlashFamily {
        FlashFamily::from_numbers(
            Some(0),
            Some(0x4002_2000),
            Some(2),
            Some(0),
            Some(STATUS_ERRORS),
            Some(CONTROL_PAGE_ERASE),
        )
        .expect("the F1 block")
        .with_banks(FamilyBanks {
            page_single: 2048,
            page_dual: 2048,
            banks: 2,
            regs_base_dual_offset: 0,
            size_reg: 0x1FFF_F7E0,
            max_capacity_kb: 1024,
            option: None,
            bank_select: 0,
            sector_uniform: true,
        })
        .expect("a two-bank entry that names no second block is still a description")
    }

    /// A part whose controller starts locked, so the unlock writes happen.
    fn locked_port() -> FakePort {
        let port = FakePort::default();
        port.start_locked();
        port
    }

    #[test]
    fn the_second_bank_starts_at_half_of_the_familys_largest_part() {
        let family = xl_family();
        let bank = family
            .second_bank()
            .expect("the family describes its second bank")
            .expect("the part presents two banks");
        // This is the boundary the *description* gives: half of the 1024 KiB
        // family. The erase path prefers the part's own half when the part can
        // report a capacity, so this number is the fallback rather than the rule
        // (see `a_part_below_the_family_maximum_switches_blocks_at_its_own_half`).
        assert_eq!(bank.starts_at, 0x0808_0000);
        assert!(!bank.named_by_control_bit, "the bank is named by its block");
        let second = bank.registers.expect("the second block is described");
        // The whole block moves by the offset: the four registers the operation
        // writes are the first block's offsets above 0x40022040 (``).
        assert_eq!(second.key, 0x4002_2044);
        assert_eq!(second.status, 0x4002_204C);
        assert_eq!(second.control, 0x4002_2050);
        assert_eq!(second.address, Some(0x4002_2054));
        // And the masks come from the same family, not from the moved address.
        let first = family.registers();
        assert_eq!(second.error_mask, first.error_mask);
        assert_eq!(second.page_erase, first.page_erase);
        assert_eq!(second.start_bit, first.start_bit);
    }

    #[test]
    fn a_page_in_the_second_bank_is_erased_through_that_banks_registers() {
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");
        let first = family.registers();
        let second = bank.registers.expect("a block of its own");

        let port = locked_port();
        let (outcome, writes) = port.run_with_bank(first, Some(bank), 2048, |flash| {
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        // Both unlock values, in order, at the second block's key register.
        assert_eq!(
            writes
                .iter()
                .filter(|(at, _)| *at == second.key)
                .copied()
                .collect::<Vec<_>>(),
            vec![(second.key, KEY1), (second.key, KEY2)]
        );
        // The page erase and its start bit, at the second block's control
        // register, and the page address at its address register.
        assert!(
            writes.contains(&(second.control, second.page_erase | second.start_bit)),
            "{writes:X?}"
        );
        assert!(
            writes.contains(&(second.address.expect("the F1 block"), 0x0808_0000)),
            "{writes:X?}"
        );
        // Nothing went to the first bank's block, which is the failure this
        // test exists to catch: same sequence, wrong bank.
        assert!(
            writes
                .iter()
                .all(|(at, _)| *at != first.key && *at != first.control),
            "{writes:X?}"
        );
    }

    #[test]
    fn halfwords_in_the_second_bank_are_programmed_through_that_banks_registers() {
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");
        let first = family.registers();
        let second = bank.registers.expect("a block of its own");

        let port = locked_port();
        let (outcome, writes) = port.run_with_bank(first, Some(bank), 2048, |flash| {
            flash.program(0x0808_0004, &[0x11, 0x22, 0x33, 0x44])
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        assert!(
            writes.contains(&(second.control, CONTROL_PROGRAM)),
            "{writes:X?}"
        );
        // The halfwords go to the flash itself, and the status the path waits on
        // is the second bank's own.
        assert!(writes.contains(&(0x0808_0004, 0x2211)), "{writes:X?}");
        assert!(writes.contains(&(0x0808_0006, 0x4433)), "{writes:X?}");
        assert!(port.reads().contains(&second.status), "{:X?}", port.reads());
        assert!(
            writes
                .iter()
                .all(|(at, _)| *at != first.key && *at != first.control),
            "{writes:X?}"
        );
    }

    #[test]
    fn the_first_bank_of_a_two_bank_part_writes_what_it_wrote_before() {
        // The same address, the same registers, with and without a described
        // second bank: naming one must not move a single access of the first
        // bank's erase.
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");

        let single = locked_port();
        let (outcome, without) = single.run_with(family.registers(), 2048, |flash| {
            flash.erase_page(0x0800_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        let dual = locked_port();
        let (outcome, with) = dual.run_with_bank(family.registers(), Some(bank), 2048, |flash| {
            flash.erase_page(0x0800_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        assert!(!without.is_empty(), "the log is the evidence");
        assert_eq!(with, without);
    }

    #[test]
    fn a_second_bank_that_names_no_block_is_refused_before_the_first_access() {
        let family = two_banks_without_a_second_block();
        let bank = family
            .second_bank()
            .expect("the boundary is a number")
            .expect("two banks");
        assert!(bank.registers.is_none(), "no block was described");
        assert!(!bank.named_by_control_bit, "no bit was described either");

        let port = locked_port();
        let (outcome, writes) = port.run_with_bank(family.registers(), Some(bank), 2048, |flash| {
            flash.erase_page(0x0808_0000)
        });
        let error = outcome.expect_err("the second bank is not described");
        assert!(
            error.detail.contains("regs_base_dual_offset"),
            "the missing field is named: {error}"
        );
        assert!(writes.is_empty(), "no write reached the part: {writes:X?}");
        assert!(
            port.reads().is_empty(),
            "no read either: {:X?}",
            port.reads()
        );

        // The first bank is still served by the first block: refusing the whole
        // family would take a part's bank 0 down with its bank 1.
        let port = locked_port();
        let (outcome, writes) = port.run_with_bank(family.registers(), Some(bank), 2048, |flash| {
            flash.erase_page(0x0800_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(!writes.is_empty());
    }

    #[test]
    fn a_run_that_crosses_into_the_second_bank_is_refused_by_name() {
        // One operation is armed once, on one bank's control register, so a run
        // that started in the first bank and ended in the second would have its
        // tail programmed through the wrong block.
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");
        let port = locked_port();
        let (outcome, writes) = port.run_with_bank(family.registers(), Some(bank), 2048, |flash| {
            flash.program(
                0x0807_FFFC,
                &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
            )
        });
        let error = outcome.expect_err("the run ends in the other bank");
        assert!(error.detail.contains("crosses"), "{error}");
        assert!(writes.is_empty(), "no write reached the part: {writes:X?}");
    }

    /// The description's boundary is half of the family's *largest* part. A part
    /// below that maximum divides at half of its own flash, so the block that
    /// serves its second bank has to come from the capacity it reports.
    ///
    /// The family reaches 1024 KiB; this part reports 768, which puts its second
    /// bank at 0x0806_0000. Erasing 0x0807_0000 is therefore in the second bank,
    /// and must be armed on the second block — the number the description alone
    /// would give (0x0808_0000) calls that address first-bank flash.
    #[test]
    fn a_part_below_the_family_maximum_switches_blocks_at_its_own_half() {
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");
        let first = family.registers();
        let second = bank.registers.expect("a block of its own");

        let port = locked_port();
        port.set_word(0x1FFF_F7E0, 768);
        let (outcome, writes) = port.run_with_bank(first, Some(bank), 2048, |flash| {
            // The F1 XL family's erase unit is fixed, so it carries no map; the
            // capacity register is what its bank boundary is read from.
            flash.set_capacity_register(0x1FFF_F7E0, 1024);
            flash.erase_page(0x0807_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");

        assert!(
            writes.contains(&(second.address.expect("the F1 block"), 0x0807_0000)),
            "the second block's address register takes the page: {writes:X?}"
        );
        assert!(
            writes
                .iter()
                .all(|(at, _)| *at != first.key && *at != first.control),
            "the first bank's block took nothing: {writes:X?}"
        );
    }

    /// The same part at the family's largest capacity: the part's half and the
    /// description's half are the same number, so the boundary change must not
    /// move a single access.
    #[test]
    fn a_part_at_the_family_maximum_switches_blocks_where_it_always_did() {
        let family = xl_family();
        let bank = family.second_bank().expect("described").expect("two banks");
        let first = family.registers();
        let second = bank.registers.expect("a block of its own");

        let port = locked_port();
        port.set_word(0x1FFF_F7E0, 1024);
        let (outcome, writes) = port.run_with_bank(first, Some(bank), 2048, |flash| {
            flash.set_capacity_register(0x1FFF_F7E0, 1024);
            flash.erase_page(0x0808_0000)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        assert!(
            writes.contains(&(second.address.expect("the F1 block"), 0x0808_0000)),
            "{writes:X?}"
        );
        assert!(
            writes
                .iter()
                .all(|(at, _)| *at != first.key && *at != first.control),
            "{writes:X?}"
        );
    }
}

#[cfg(test)]
mod control_word_tests {
    use super::tests::FakePort;
    use super::*;

    /// The numbers a part whose encoder leaves the parallelism field and the
    /// start bit where the driver put them carries: the sector number is the
    /// only thing that moves, to bit 8 (``).
    fn keeps_the_parallelism_field() -> FamilyControl {
        FamilyControl {
            start_bit: 7,
            page_shift: 8,
            psize: 0x30,
            completion_bit: 0,
            program: 0x32,
            key: 0x04,
            status: 0x10,
            control: 0x0C,
            clear: 0x14,
        }
    }

    /// The numbers a part whose encoder masks the parallelism field out and
    /// shifts the start bit down with it carries: the number starts at bit 6
    /// (``). Its block reports through `ISR` at `0x24` and
    /// acknowledges its flags at `0x28` (`:71`, `:74`), and it is the part that
    /// latches an end-of-operation flag, `EOPF` at bit 16 (`:100`).
    fn drops_the_parallelism_field() -> FamilyControl {
        FamilyControl {
            start_bit: 5,
            page_shift: 6,
            psize: 0,
            completion_bit: 16,
            program: 0x02,
            key: 0x04,
            status: 0x24,
            control: 0x10,
            clear: 0x28,
        }
    }

    /// A family of the controller that computes its word, as the table carries
    /// one: one bank of 128 KiB sectors for the first part, and the numbers the
    /// part needs.
    fn family(control: FamilyControl, banks: u32, offset: u32, page: u32) -> FlashFamily {
        // The part's own error set: the blocks that report through ISR name a
        // wider one, and the mask an acknowledge writes
        // back is built from it.
        let error = if control.completion_bit == 0 {
            0x07EE_0000
        } else {
            0x1F3E_0000
        };
        FlashFamily::from_numbers(
            Some(4),
            Some(0x5200_2000),
            Some(32),
            Some(0x04),
            Some(error),
            Some(0x04),
        )
        .expect("the H7 controller")
        .with_banks(FamilyBanks {
            page_single: page,
            page_dual: page,
            banks,
            regs_base_dual_offset: offset,
            size_reg: 0x1FF1_E880,
            max_capacity_kb: 2048,
            option: None,
            bank_select: 0,
            sector_uniform: true,
        })
        .expect("the entry is complete")
        .with_control(control)
    }

    /// The control words one erase wrote, in order.
    fn control_words(writes: &[(u32, u32)], at: u32) -> Vec<u32> {
        writes
            .iter()
            .filter(|(address, _)| *address == at)
            .map(|(_, value)| *value)
            .collect()
    }

    #[test]
    fn the_part_that_keeps_the_field_writes_sector_and_start_at_bit_eight_and_seven() {
        // The whole word, not its shape: SER|PSIZE_64 with the sector number at
        // bit 8 for the select, and the same word plus STRT at bit 7 for the
        // start (``, built by `:214-217`).
        let family = family(keeps_the_parallelism_field(), 1, 0, 131_072);
        let port = FakePort::default();
        port.start_locked();
        let (outcome, writes) = port.run_with(family.registers(), 131_072, |flash| {
            flash.erase_page(0x0800_0000 + 5 * 131_072)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        assert_eq!(
            control_words(&writes, 0x5200_200C),
            vec![0x0000_0534, 0x0000_05B4, 0]
        );
        // The flags are acknowledged at the block's clear register, and the wait
        // polls the status register: the two are not the same register on this
        // controller (``, `:56`).
        assert!(writes.contains(&(0x5200_2014, 0x07EE_0000)), "{writes:X?}");
        assert_eq!(
            writes.iter().filter(|(at, _)| *at == 0x5200_2010).count(),
            0,
            "the classic status register is not written: {writes:X?}"
        );
        assert!(
            port.reads().contains(&0x5200_2010),
            "the wait reads the status register: {:X?}",
            port.reads()
        );
    }

    #[test]
    fn the_part_that_drops_the_field_writes_sector_and_start_at_bit_six_and_five() {
        // The other encoder: the same request, a different word. PSIZE_64 is
        // masked out of it and STRT comes down to bit 5, which puts the sector
        // number at bit 6 (``).
        let family = family(drops_the_parallelism_field(), 1, 0, 8192);
        let port = FakePort::default();
        port.start_locked();
        let (outcome, writes) = port.run_with(family.registers(), 8192, |flash| {
            flash.erase_page(0x0800_0000 + 5 * 8192)
        });
        assert!(outcome.is_ok(), "{outcome:?}");
        // SER | 5 << 6, then the same word plus STRT at bit 5.
        assert_eq!(
            control_words(&writes, 0x5200_2010),
            vec![0x0000_0144, 0x0000_0164, 0]
        );
        // This block acknowledges its flags at 0x28, and the mask it acknowledges
        // includes EOPF: complete and error are both written back there
        // (``, `:414`).
        assert_eq!(
            control_words(&writes, 0x5200_2028),
            vec![0x1F3F_0000],
            "{writes:X?}"
        );
        // The wait polls `ISR` at 0x24, not the register the classic block uses.
        // That register is this part's control register here, so it is read once
        // to see whether the block is locked and not polled.
        assert!(port.reads().contains(&0x5200_2024), "{:X?}", port.reads());
        assert_eq!(
            port.reads().iter().filter(|at| **at == 0x5200_2010).count(),
            2,
            "the control register is read twice, for the two unlock checks: {:X?}",
            port.reads()
        );
    }

    #[test]
    fn the_part_that_latches_completion_is_waited_on_at_its_own_bit() {
        // The two parts differ in how the wait ends: one latches EOPF at bit 16
        // (``), the other reports a finished operation by clearing
        // its queue-busy flag (`:394`).
        let latched = family(drops_the_parallelism_field(), 1, 0, 8192).registers();
        assert_eq!(latched.completion_bit, 1 << 16);
        assert_eq!(latched.status_clear(), 0x1F3F_0000);

        let cleared = family(keeps_the_parallelism_field(), 1, 0, 131_072).registers();
        assert_eq!(cleared.completion_bit, 0);
        assert_eq!(cleared.busy_mask, 0x04);
    }

    #[test]
    fn a_part_whose_banks_have_a_block_each_numbers_from_that_banks_first_sector() {
        // The second bank is selected by the block the operation is armed on
        // (``, `:906-909`), and its sector number counts from
        // that bank's first sector (`:1001`), so the word written there is the
        // first sector's, not the ninth one's.
        let family = family(keeps_the_parallelism_field(), 2, 0x100, 131_072);
        let bank = family
            .second_bank()
            .expect("the family describes its second bank")
            .expect("the part presents two banks");
        let geometry = family
            .erase_geometry()
            .expect("the description is complete")
            .expect("a two bank part whose blocks are apart is a described erase");

        let port = FakePort::default();
        port.start_locked();
        // The part reports its capacity, which is where the erase unit comes
        // from on a description that carries a geometry.
        port.set_word(family.size_reg & !3, 2048);
        let (outcome, writes) =
            port.run_with_bank(family.registers(), Some(bank), 131_072, |flash| {
                flash.set_erase_geometry(Some(geometry));
                flash.erase_page(0x0810_0000)
            });
        assert!(outcome.is_ok(), "{outcome:?}");
        // The second block's control register, with the number of the sector in
        // that bank rather than of the sector in the part.
        assert_eq!(
            control_words(&writes, 0x5200_210C),
            vec![0x0000_0034, 0x0000_00B4, 0]
        );
        assert!(
            port.reads().contains(&0x5200_2110),
            "the wait reads the second block's status: {:X?}",
            port.reads()
        );
    }

    #[test]
    fn the_control_word_of_a_family_reaches_the_registers_the_operation_uses() {
        // The numbers only matter if the erase path sees them, so this is the
        // description built from a family rather than the numbers on their own.
        let registers = family(drops_the_parallelism_field(), 1, 0, 8192).registers();
        assert_eq!(registers.start_bit, 1 << 5);
        assert_eq!(registers.page_shift, 6);
        assert_eq!(registers.psize, 0);
        assert_eq!(registers.program_select, 0x02);
        assert_eq!(registers.key, 0x5200_2004);
        assert_eq!(registers.status, 0x5200_2024);
        assert_eq!(registers.control, 0x5200_2010);
        assert_eq!(registers.clear, 0x5200_2028);
        // The page is named in the control register, and there is no address
        // register, which is what the erase path acts on.
        assert!(registers.page_in_control);
        assert!(registers.address.is_none());
    }
}
