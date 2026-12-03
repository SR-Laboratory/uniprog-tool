//! Serial Wire Debug over the CH347F, without the vendor DLL.
//!
//! The adapter exposes a vendor driver interface that takes a command packet of
//! the shape `command: u32, length: u32, payload: [u8]`, fed through a single
//! device control call. Two packet kinds matter here: one hands a payload to the
//! chip, the other reads back what the chip produced.
//!
//! Everything above that is the SWD wire protocol:
//!
//! * a debug port transfer is one nested `write register` or `read register`
//!   command carrying a request byte and, for writes, the value and its parity
//! * an access port transfer is the same, but with the lane bit set in the
//!   request byte
//! * several operations can travel in one packet, which is how a burst read
//!   keeps the round trip count down
//!
//! Two address space versions appear in practice. ADIv5 places the memory access
//! registers at offsets 0x00, 0x04 and 0x0C and selects an access port in the
//! top byte of the select register. ADIv6 moves those registers to 0xD00 and
//! upwards and puts the port number in the low bits of the same register. Parts
//! also differ in the sequence that wakes the port, so that is a parameter.
//!
//! Reading a result is not immediate. An access port read hands back the result
//! of the previous transfer and prepares the next one, so a value is collected by
//! reading the port's data register and then the debug port's buffer register.
//!
//! This module only talks to the hardware. Which registers to touch for a given
//! part is the caller's business.

#![cfg(windows)]

use std::mem::size_of;

use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

/// Device interface exposed by the CH341/CH347 parallel driver.
///
/// Opening it directly is what removes the user-mode library from the picture.
const CH341PAR_INTERFACE: windows::core::GUID =
    windows::core::GUID::from_u128(0x5446f048_98b4_4ef0_96e8_27994bac0d00);

/// The one control code that carries every packet, both directions.
const CH341_IOCTL_TRANSFER: u32 = 0x0022_3CD0;

/// Output buffer size.
///
/// The driver is allowed to write past the announced length, so the backing
/// buffer is always allocated at this size whatever a caller asks for.
const IOCTL_OUTPUT_CAPACITY: usize = 520;

const CMD_WRITE: u32 = 0x07;
const CMD_READ: u32 = 0x06;
const CMD_SET_TIMEOUT: u32 = 0x09;

const CH347_CMD_JTAG_INIT: u8 = 0xD0;
const CH347_CMD_SWD_INIT: u8 = 0xE5;
const CH347_CMD_PIN_SET: u8 = 0xE2;
const CH347_CMD_SWD: u8 = 0xE8;

/// Nested commands carried inside a SWD packet.
const SWD_OP_REG_WRITE: u8 = 0xA0;
const SWD_OP_SEQ_WRITE: u8 = 0xA1;
const SWD_OP_REG_READ: u8 = 0xA2;

const ACK_OK: u8 = 0x01;

/// Debug port registers. Only the low two address bits exist on the wire, so
/// anything larger has to be reached through a bank selector.
const DP_IDCODE: u8 = 0x00;
const DP_ABORT: u8 = 0x00;
const DP_CTRL_STAT: u8 = 0x04;
const DP_SELECT: u8 = 0x08;
const DP_RDBUFF: u8 = 0x0C;

/// Memory access register offsets, per address space version.
const ADIV5_CSW: u32 = 0x00;
const ADIV5_TAR: u32 = 0x04;
const ADIV5_DRW: u32 = 0x0C;
const ADIV6_CSW: u32 = 0xD00;
const ADIV6_TAR: u32 = 0xD04;
const ADIV6_DRW: u32 = 0xD0C;

/// Control and status bits that bring both power domains up.
const CTRL_STAT_REQUEST: u32 = 0x5000_0022;
const CTRL_STAT_HOLD: u32 = 0x5000_0000;
/// Clears the four latched error flags.
const ABORT_CLEAR_ERRORS: u32 = 0x1E;

/// Access size of 32 bits with a single address increment, at the privilege
/// level the debug port expects.
const CSW_32BIT: u32 = 0x2300_0052;

/// The same settings with a 16 bit access size.
///
/// Some parts only accept halfword writes to their flash and treat anything
/// wider as an error.
const CSW_16BIT: u32 = 0x2300_0051;

/// Words read before the address register has to be rewritten.
///
/// The register counts on by itself while words are read, but only for so far.
const BLOCK_WORDS: usize = 512;

/// Largest number of reads that may travel in one packet.
///
/// Each read replies with seven bytes, so a batch of this size produces a reply
/// of about 450 bytes, which is what the receive buffer comfortably holds.
/// Raising it further would need the reply collected across several reads.
const MAX_BATCH_WORDS: usize = 64;

// -- core control --------------------------------------------------------
//
// Reading and writing memory is not always enough. A part whose flash refuses
// the narrow writes a debugger can make has to program itself, which means
// running code on it: stop the core, place a routine in its memory, point it at
// the routine and let it go, then wait for it to stop again.
//
// The addresses and register numbers themselves live in `target`, because they
// are the same on every part of this kind rather than properties of this
// transport. They are re-exported so a caller that already reaches for the
// transport does not need a second import.

pub use crate::target::{
    CoreState, AIRCR, AIRCR_RESET, CORE_LR, CORE_PC, CORE_R0, CORE_R1, CORE_R2, CORE_R3, CORE_R4,
    CORE_R5, CORE_SP, CORE_XPSR, DCRDR, DCRSR, DCRSR_READ, DCRSR_WRITE, DHCSR, DHCSR_ENABLE,
    DHCSR_HALT, DHCSR_KEY, DHCSR_STATUS_HALTED, DHCSR_STATUS_LOCKUP,
};

/// Most payload bytes to ask for in one read.
///
/// Eight header bytes go in front of the payload and the receive buffer is 520
/// bytes, so this leaves room to spare. A larger request is not the size limit
/// it looks like: batching up to the figure above was verified end to end at
/// this setting.
const MAX_PAYLOAD_PER_READ: usize = 480;

/// A sequence of clocks and data bits pushed out before a transfer.
pub type WakeSequence = &'static [u8];

/// Wakes a port that powers up in JTAG mode.
pub const WAKE_JTAG_TO_SWD: &[u8] = &[
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x9E, 0xE7, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0x00,
];

/// Wakes a port that powers up dormant, which is what the RP2350 does.
pub const WAKE_JTAG_TO_DORMANT_TO_SWD: &[u8] = &[
    0xFF, 0x75, 0x77, 0x77, 0x67, //
    0xFF, 0x92, 0xF3, 0x09, 0x62, 0x95, 0x2D, 0x85, 0x86, 0xE9, 0xAF, 0xDD, 0xE3, 0xA2, 0x0E, 0xBC,
    0x19, 0xA0, 0xF1, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
];

/// Whether this is [`WAKE_JTAG_TO_SWD`], the plain switch sequence.
///
/// Compared by content, because a `const` slice is not guaranteed to keep one
/// address across uses: `std::ptr::eq` can report a different address for two
/// uses of the same constant, which made the retry in
/// [`Ch347Swd::identify_trying_both`] repeat the sequence that had just failed
/// instead of trying the other one. The two sequences differ in length and in
/// all but two bytes, so content tells them apart.
pub fn is_plain_switch(wake: &[u8]) -> bool {
    wake == WAKE_JTAG_TO_SWD
}

/// Which address space version the part speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressSpace {
    Adiv5,
    Adiv6,
}

impl AddressSpace {
    fn csw(self) -> u32 {
        match self {
            AddressSpace::Adiv5 => ADIV5_CSW,
            AddressSpace::Adiv6 => ADIV6_CSW,
        }
    }

    fn tar(self) -> u32 {
        match self {
            AddressSpace::Adiv5 => ADIV5_TAR,
            AddressSpace::Adiv6 => ADIV6_TAR,
        }
    }

    fn drw(self) -> u32 {
        match self {
            AddressSpace::Adiv5 => ADIV5_DRW,
            AddressSpace::Adiv6 => ADIV6_DRW,
        }
    }

    /// Build the select register value for one access port register.
    ///
    /// ADIv5 keeps the port number in the top byte; ADIv6 keeps the whole
    /// register address in the low bits and the port number alongside it.
    fn select(self, ap_number: u32, register: u32) -> u32 {
        match self {
            AddressSpace::Adiv5 => (ap_number << 24) | (register & 0x00F0),
            AddressSpace::Adiv6 => ap_number | (register & 0x0FF0),
        }
    }
}

/// Everything needed to talk to one part's debug port.
#[derive(Debug, Clone, Copy)]
pub struct PortShape {
    pub address_space: AddressSpace,
    pub ap_number: u32,
    pub wake: WakeSequence,
    /// Some parts latch an error flag on every access port transfer and refuse
    /// the next one until it is cleared.
    pub clear_errors_each_transfer: bool,
}

impl PortShape {
    /// The common case: ADIv5, port zero, plain switch sequence.
    pub const fn adiv5() -> Self {
        PortShape {
            address_space: AddressSpace::Adiv5,
            ap_number: 0,
            wake: WAKE_JTAG_TO_SWD,
            clear_errors_each_transfer: false,
        }
    }

    /// ADIv6 with a plain switch sequence, as on the MSPM0.
    pub const fn adiv6() -> Self {
        PortShape {
            address_space: AddressSpace::Adiv6,
            ap_number: 0,
            wake: WAKE_JTAG_TO_SWD,
            clear_errors_each_transfer: true,
        }
    }

    /// ADIv6 with a dormant wake and a non-zero port number, as on the RP2350.
    pub const fn adiv6_dormant(ap_number: u32) -> Self {
        PortShape {
            address_space: AddressSpace::Adiv6,
            ap_number,
            wake: WAKE_JTAG_TO_DORMANT_TO_SWD,
            clear_errors_each_transfer: false,
        }
    }

    /// Any combination, for parts that do not match one of the presets.
    ///
    /// The RP2350 answers the plain switch once awake, so the wake sequence and
    /// the address space have to be selectable separately.
    pub const fn custom(
        address_space: AddressSpace,
        ap_number: u32,
        wake: WakeSequence,
        clear_errors_each_transfer: bool,
    ) -> Self {
        PortShape {
            address_space,
            ap_number,
            wake,
            clear_errors_each_transfer,
        }
    }
}

// The error type lives in the neutral seam so a flash strategy can report a
// failed transaction without naming this transport. Re-exported here because
// this is where callers have always found it.
pub use crate::target::SwdError;

type SwdResult<T> = Result<T, SwdError>;

/// The adapter handle and the packets that go through it.
pub struct Ch347Swd {
    handle: HANDLE,
    /// The access-port setup that was last sent out.
    ///
    /// Every transfer needs the port pointed at the right register bank with
    /// the right access size, but that setup does not change between transfers
    /// to the same port, and on the older address layout the control, address
    /// and data registers all live in the same bank. Re-sending it for every
    /// single word costs more than the transfer itself: it is three select
    /// writes plus a control write, against one address write and one data
    /// transfer.
    ///
    /// Empty means nothing has been sent yet, or the port was reset since.
    prepared: std::cell::Cell<Option<(AddressSpace, u32, u32)>>,
}

impl Drop for Ch347Swd {
    fn drop(&mut self) {
        if self.handle != INVALID_HANDLE_VALUE && !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

impl Ch347Swd {
    /// Open the first present interface of the parallel driver.
    pub fn open_first() -> Result<Self, String> {
        Self::open_index(0)
    }

    /// Open the interface at `index` in [`enumerate_interfaces`] order.
    pub fn open_index(index: usize) -> Result<Self, String> {
        let paths = enumerate_interfaces()?;
        let path = paths
            .get(index)
            .ok_or_else(|| format!("no CH341/CH347 interface at index {index}"))?;
        Self::open_path(path)
    }

    /// Open a specific interface path, as returned by [`enumerate_interfaces`].
    pub fn open_path(path: &str) -> Result<Self, String> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0x8000_0000 | 0x4000_0000, // generic read | generic write
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|error| format!("CreateFileW({path}) failed: {error}"))?;

        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return Err(format!("CreateFileW({path}) returned an invalid handle"));
        }

        Ok(Ch347Swd {
            handle,
            prepared: std::cell::Cell::new(None),
        })
    }

    /// One control transfer carrying a command and its payload.
    fn ioctl(&self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
        // The driver is allowed to write past the announced length, so the
        // backing buffer always has room for a full packet whatever is asked
        // for. The announced length is what limits the transfer.
        let mut output = vec![0u8; IOCTL_OUTPUT_CAPACITY];
        let mut returned = 0u32;

        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                CH341_IOCTL_TRANSFER,
                Some(input.as_ptr().cast()),
                input.len() as u32,
                Some(output.as_mut_ptr().cast()),
                output_len as u32,
                Some(&mut returned),
                None,
            )
        };

        if ok.is_err() {
            return Err(format!(
                "DeviceIoControl failed: {}",
                windows::core::Error::from_win32()
            ));
        }

        let take = (returned as usize).min(output.len());
        output.truncate(take);
        Ok(output)
    }

    /// Hand a payload to the chip through the debug adapter.
    fn write_payload(&self, payload: &[u8]) -> Result<(), String> {
        let mut packet = Vec::with_capacity(8 + payload.len());
        packet.extend_from_slice(&CMD_WRITE.to_le_bytes());
        packet.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        packet.extend_from_slice(payload);
        self.ioctl(&packet, 8).map(|_| ())
    }

    /// Read back whatever the chip has produced.
    ///
    /// The driver answers with the command and length echoed in front of the
    /// payload, so the first eight bytes are dropped.
    fn read_payload(&self, count: usize) -> Result<Vec<u8>, String> {
        let mut packet = Vec::with_capacity(8);
        packet.extend_from_slice(&CMD_READ.to_le_bytes());
        packet.extend_from_slice(&(count as u32).to_le_bytes());
        let raw = self.ioctl(&packet, 8 + count)?;
        if raw.len() <= 8 {
            return Ok(Vec::new());
        }
        Ok(raw[8..].to_vec())
    }

    /// Absolute timeouts for a command, in milliseconds.
    pub fn set_timeout(&self, write_ms: u32, read_ms: u32) -> Result<(), String> {
        let mut payload = Vec::with_capacity(8);
        payload.extend_from_slice(&write_ms.to_le_bytes());
        payload.extend_from_slice(&read_ms.to_le_bytes());
        let mut packet = Vec::with_capacity(16);
        packet.extend_from_slice(&CMD_SET_TIMEOUT.to_le_bytes());
        packet.extend_from_slice(&8u32.to_le_bytes());
        packet.extend_from_slice(&payload);
        self.ioctl(&packet, 8).map(|_| ())
    }

    /// Put the chip into SWD mode at the given clock divider.
    ///
    /// The divider is the number of base clocks per SWD clock, so 0 selects the
    /// fastest setting the chip offers and 1 selects 1 MHz. Both payloads are
    /// fixed byte sequences.
    pub fn enter_swd(&self, divider: u16) -> Result<(), String> {
        // A fresh session starts with the port in whatever state the previous
        // one left it, so nothing about the access-port setup can be assumed.
        self.prepared.set(None);
        // JTAG interface reset. The trailing bytes are the pin drive levels.
        self.write_payload(&[
            CH347_CMD_JTAG_INIT,
            0x06,
            0x00,
            0x00,
            0x09,
            0x62,
            0x62,
            0x62,
            0x62,
        ])?;
        // Each of these commands answers with four bytes, and all four have to
        // be taken. Leaving any behind puts the next reply out of step.
        let _ = self.read_payload(4);

        // The engine is started twice: first at one megahertz, then with the
        // requested divider. The pin assignment sits between them and the order
        // matters.
        let first = [
            CH347_CMD_SWD_INIT,
            0x08,
            0x00,
            0x40,
            0x42,
            0x0F,
            0x00,
            0x01,
            0x00,
            0x00,
            0x00,
        ];
        self.write_payload(&first)?;
        let _ = self.read_payload(4);

        let pins = [
            CH347_CMD_PIN_SET,
            0x08,
            0x00,
            0x00,
            0x81,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
            0x00,
        ];
        self.write_payload(&pins)?;
        let _ = self.read_payload(4);

        // One megahertz is the base clock; the fifth byte scales it down. A
        // divider of zero asks for the fastest setting the engine offers.
        let scaled = u8::try_from(divider).unwrap_or(u8::MAX);
        let second = [
            CH347_CMD_SWD_INIT,
            0x08,
            0x00,
            0x40,
            0x42,
            0x0F,
            0x00,
            scaled,
            0x00,
            0x00,
            0x00,
        ];
        self.write_payload(&second)?;
        let _ = self.read_payload(4);

        Ok(())
    }

    /// Push a clock and data sequence with no response expected.
    fn push_sequence(&self, bits: usize, data: &[u8]) -> Vec<u8> {
        let mut out = vec![SWD_OP_SEQ_WRITE];
        out.extend_from_slice(&(bits as u16).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    /// Send one group and return the reply body from a fixed offset, for use
    /// where the reply shape is known to be regular.
    #[allow(dead_code)]
    fn run_group_plain(&self, operations: &[u8], expect: usize) -> SwdResult<Vec<u8>> {
        let mut body = operations.to_vec();
        body.extend_from_slice(&self.push_sequence(8, &[0x00]));

        let mut packet = vec![CH347_CMD_SWD];
        packet.extend_from_slice(&(body.len() as u16).to_le_bytes());
        packet.extend_from_slice(&body);

        if std::env::var_os("UPT_SWD_TRACE").is_some() {
            eprintln!("  send {packet:02X?}");
        }
        self.write_payload(&packet)
            .map_err(|error| SwdError::new("group write", error))?;
        let reply = self
            .read_payload(expect + 32)
            .map_err(|error| SwdError::new("group read", error))?;
        if std::env::var_os("UPT_SWD_TRACE").is_some() {
            eprintln!("  recv {reply:02X?}");
        }

        if reply.is_empty() || reply[0] != CH347_CMD_SWD {
            return Err(SwdError::new(
                "group reply",
                format!("unexpected header {reply:02X?}"),
            ));
        }
        if reply.len() < 4 {
            return Err(SwdError::new(
                "group reply",
                format!("short reply {reply:02X?}"),
            ));
        }
        Ok(reply[3..].to_vec())
    }

    /// Read a group reply, tolerating a reply that arrives in pieces or starts
    /// part way into the buffer.
    ///
    /// Two things go wrong on this interface. A read can return before the whole
    /// reply has arrived, so the reply has to be collected across several reads
    /// until its own declared length is satisfied. And a reply that ran past the
    /// requested length leaves its tail behind, so the start is located by shape
    /// rather than assumed to be the first byte, and anything past the declared
    /// body is cleared so it cannot poison the next exchange.
    fn run_group(&self, operations: &[u8], expect: usize) -> SwdResult<Vec<u8>> {
        let mut body = operations.to_vec();
        body.extend_from_slice(&self.push_sequence(8, &[0x00]));

        let mut packet = vec![CH347_CMD_SWD];
        packet.extend_from_slice(&(body.len() as u16).to_le_bytes());
        packet.extend_from_slice(&body);

        if std::env::var_os("UPT_SWD_TRACE").is_some() {
            eprintln!("  send {packet:02X?}");
        }
        self.write_payload(&packet)
            .map_err(|error| SwdError::new("group write", error))?;

        let mut collected: Vec<u8> = Vec::new();
        let mut found: Option<GroupStart> = None;

        // Collect until the reply accounts for itself.
        //
        // The size is asked for in full on the first read, capped so that the
        // whole transfer stays inside one packet. Asking for less and coming
        // back for the rest does not work: a second read without an intervening
        // command is answered with a device failure. That places a real ceiling
        // on how large a reply can be, and therefore on how many reads can share
        // a packet.
        let mut wanted = (3 + expect + 4).clamp(32, MAX_PAYLOAD_PER_READ);
        for attempt in 0..32 {
            let chunk = self
                .read_payload(wanted)
                .map_err(|error| SwdError::new("group read", error))?;
            if std::env::var_os("UPT_SWD_TRACE").is_some() {
                eprintln!("  recv {chunk:02X?}");
            }
            if chunk.is_empty() && attempt > 0 {
                break;
            }
            collected.extend_from_slice(&chunk);

            if found.is_none() {
                found = locate_group(&collected);
            }

            if let Some(start) = &found {
                let total = start.at + start.header + start.body;
                if collected.len() >= total {
                    let body = collected[start.at + start.header..total].to_vec();
                    // Anything past the end of this reply is left over from an
                    // earlier one; clear it before the next exchange.
                    if collected.len() > total {
                        self.drain();
                    }
                    return Ok(body);
                }
                wanted = (total - collected.len() + 32).clamp(32, MAX_PAYLOAD_PER_READ);
            } else {
                wanted = MAX_PAYLOAD_PER_READ;
            }
        }

        Err(SwdError::new(
            "group reply",
            format!("incomplete reply {collected:02X?}"),
        ))
    }

    /// Discard anything the adapter still holds from an earlier exchange.
    ///
    /// The adapter keeps whatever the chip produced until it is read, so a reply
    /// that was not consumed to the last byte leaves the rest behind for the next
    /// caller. Draining keeps that residue from being taken for a later reply.
    pub fn drain(&self) {
        for _ in 0..32 {
            // One transfer's worth at a time, for the same reason reads are
            // capped elsewhere.
            match self.read_payload(MAX_PAYLOAD_PER_READ) {
                Ok(bytes) if bytes.is_empty() => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    /// Build the request byte for one debug or access port transfer.
    ///
    /// The parity bit covers the four meaningful bits of the request and is set
    /// when the number of ones among them is odd.
    fn request_byte(ap: bool, read: bool, register: u8) -> u8 {
        // Request layout, least significant bit first:
        //   0 start, 1 access port, 2 read, 3 address bit 2, 4 address bit 3,
        //   5 parity, 6 stop, 7 park
        let lanes = (u8::from(ap) << 1) | (u8::from(read) << 2);
        let address = (register & 0x0C) << 1;
        let payload = lanes | address;
        // Parity covers only those four bits, and is set for an odd count.
        let parity = if payload.count_ones() % 2 == 1 {
            0x20
        } else {
            0
        };
        0x01 | 0x80 | parity | payload
    }

    fn read_raw(&self, ap: bool, register: u8) -> SwdResult<(u8, u32)> {
        let request = Self::request_byte(ap, true, register);
        let mut operations = vec![SWD_OP_REG_READ];
        operations.extend_from_slice(&0x0022u16.to_le_bytes());
        operations.push(request);

        let body = self.run_group(&operations, 8)?;
        if body.len() < 8 {
            return Err(SwdError::new(
                "read reply",
                format!("short body {body:02X?}"),
            ));
        }
        if body[0] != SWD_OP_REG_READ {
            return Err(SwdError::new(
                "read reply",
                format!("wrong tag {body:02X?}"),
            ));
        }
        let ack = body[1] & 0x07;
        let value = u32::from_le_bytes([body[2], body[3], body[4], body[5]]);
        Ok((ack, value))
    }

    fn write_raw(&self, ap: bool, register: u8, value: u32) -> SwdResult<u8> {
        let request = Self::request_byte(ap, false, register);
        let parity = (value.count_ones() % 2) as u8;
        let mut operations = vec![SWD_OP_REG_WRITE];
        operations.extend_from_slice(&0x0029u16.to_le_bytes());
        operations.push(request);
        operations.extend_from_slice(&value.to_le_bytes());
        operations.push(parity);

        let body = self.run_group(&operations, 3)?;
        if body.len() < 2 || body[0] != SWD_OP_REG_WRITE {
            return Err(SwdError::new(
                "write reply",
                format!("unexpected {body:02X?}"),
            ));
        }
        Ok(body[1] & 0x07)
    }

    fn dp_read(&self, register: u8) -> SwdResult<u32> {
        let (ack, value) = self.read_raw(false, register)?;
        if ack != ACK_OK {
            return Err(SwdError::new("dp read", format!("ack {ack:#04X}")));
        }
        Ok(value)
    }

    fn dp_write(&self, register: u8, value: u32) -> SwdResult<()> {
        let ack = self.write_raw(false, register, value)?;
        if ack != ACK_OK {
            return Err(SwdError::new("dp write", format!("ack {ack:#04X}")));
        }
        Ok(())
    }

    /// Bring the port up far enough to read its identification register.
    ///
    /// The wake sequence and the read travel in the same packet, with the idle
    /// sequence closing it. Splitting them makes the target ignore the read: the
    /// switch has to still be in flight when the read is clocked out.
    pub fn identify(&self, shape: PortShape) -> SwdResult<u32> {
        let mut operations = self.push_sequence(shape.wake.len() * 8, shape.wake);
        operations.push(SWD_OP_REG_READ);
        operations.extend_from_slice(&0x0022u16.to_le_bytes());
        operations.push(Self::request_byte(false, true, DP_IDCODE));

        let body = self.run_group(&operations, 16)?;

        // The reply carries the sequence's own answer before the register read,
        // so the read is found by its tag rather than by a fixed offset.
        let at = body
            .iter()
            .position(|byte| *byte == SWD_OP_REG_READ)
            .ok_or_else(|| SwdError::new("identify", format!("no read reply in {body:02X?}")))?;
        if body.len() < at + 7 {
            return Err(SwdError::new(
                "identify",
                format!("short read reply {body:02X?}"),
            ));
        }
        let ack = body[at + 1] & 0x07;
        if ack != ACK_OK {
            return Err(SwdError::new("identify", format!("ack {ack:#04X}")));
        }
        Ok(u32::from_le_bytes([
            body[at + 2],
            body[at + 3],
            body[at + 4],
            body[at + 5],
        ]))
    }

    /// Identify the port, trying both wake sequences.
    ///
    /// Which sequence a part answers depends on how it came out of reset, and
    /// that is not something the caller can know: a port that has already been
    /// woken ignores the dormant sequence, while one that powers up dormant
    /// ignores the ordinary switch. Trying the requested sequence first and the
    /// other one after keeps this invisible.
    pub fn identify_trying_both(&self, shape: PortShape) -> SwdResult<(u32, WakeSequence)> {
        if let Ok(id) = self.identify(shape) {
            if id != 0xFFFF_FFFF {
                return Ok((id, shape.wake));
            }
        }

        let other = if is_plain_switch(shape.wake) {
            WAKE_JTAG_TO_DORMANT_TO_SWD
        } else {
            WAKE_JTAG_TO_SWD
        };
        let retry = PortShape {
            wake: other,
            ..shape
        };
        let id = self.identify(retry)?;
        Ok((id, other))
    }

    /// Confirm the access port answers the layout this shape describes.
    ///
    /// Identification reads the debug port's own register, which is the same
    /// transfer whatever the access-port layout is: a shape that is wrong for the
    /// part still answers it, so the first candidate offered always wins and the
    /// part is then addressed through a layout it does not have. The access
    /// port's identification register is the cheapest read that only answers when
    /// the layout is right.
    pub fn probe_access_port(&self, shape: PortShape) -> SwdResult<()> {
        const AP_IDR: u8 = 0xFC;
        const DP_RDBUFF: u8 = 0x0C;
        self.ensure_prepared(shape, CSW_32BIT)?;
        // An access-port read is answered on the transfer after it, so the body
        // of the read itself carries the previous result. Issue the read here and
        // fetch the value from the buffer; taking it from the read's own reply is
        // what made this probe reject every layout.
        let (ack, _) = self.read_raw(true, AP_IDR)?;
        if ack != ACK_OK {
            return Err(SwdError::new("access port", format!("ack {ack:#04X}")));
        }
        let idr = self.dp_read(DP_RDBUFF)?;
        if idr == 0 || idr == u32::MAX {
            return Err(SwdError::new(
                "access port",
                format!("no identification register at this layout (0x{idr:08X})"),
            ));
        }
        Ok(())
    }

    /// Power both domains and clear any latched error.
    pub fn power_up(&self) -> SwdResult<()> {
        // This writes the select register, so any cached access-port setup is
        // no longer what the part is holding.
        self.prepared.set(None);
        self.dp_write(DP_ABORT, ABORT_CLEAR_ERRORS)?;
        self.dp_write(DP_SELECT, 0)?;
        self.dp_write(DP_CTRL_STAT, CTRL_STAT_REQUEST)?;
        let _ = self.dp_read(DP_CTRL_STAT)?;
        self.dp_write(DP_CTRL_STAT, CTRL_STAT_HOLD)?;
        let _ = self.dp_read(DP_CTRL_STAT)?;
        Ok(())
    }

    /// Send the access-port setup, unless it is already in place.
    ///
    /// The control, address and data registers share one bank on both address
    /// layouts, so pointing the port at the data register covers all three.
    /// The setup is therefore sent once per port and access size rather than
    /// once per transfer.
    ///
    /// Parts that latch an error on every access are excluded from the cache:
    /// they refuse the next transfer until the flag is cleared, so their setup
    /// is re-sent every time along with the abort that clears it.
    fn ensure_prepared(&self, shape: PortShape, csw: u32) -> SwdResult<()> {
        let space = shape.address_space;
        let key = (space, shape.ap_number, csw);
        let cacheable = !shape.clear_errors_each_transfer;

        if cacheable && self.prepared.get() == Some(key) {
            return Ok(());
        }

        if shape.clear_errors_each_transfer {
            self.dp_write(DP_ABORT, ABORT_CLEAR_ERRORS)?;
        }
        // The control, address and data registers share one bank on both
        // layouts, so one select covers all three and the register is chosen by
        // the transfer itself. Checked here because the whole saving depends on
        // it: without this the setup would have to be re-sent per register.
        debug_assert_eq!(
            space.select(shape.ap_number, space.csw()),
            space.select(shape.ap_number, space.tar())
        );
        debug_assert_eq!(
            space.select(shape.ap_number, space.csw()),
            space.select(shape.ap_number, space.drw())
        );
        self.dp_write(DP_SELECT, space.select(shape.ap_number, space.csw()))?;
        let ack = self.write_raw(true, 0x00, csw)?;
        if ack != ACK_OK {
            return Err(SwdError::new("csw write", format!("ack {ack:#04X}")));
        }

        if cacheable {
            self.prepared.set(Some(key));
        }
        Ok(())
    }

    /// Point the access port at an address, as a packet of its own.
    fn prepare(&self, shape: PortShape, address: u32) -> SwdResult<()> {
        self.ensure_prepared(shape, CSW_32BIT)?;
        let ack = self.write_raw(true, 0x04, address)?;
        if ack != ACK_OK {
            return Err(SwdError::new("tar write", format!("ack {ack:#04X}")));
        }
        Ok(())
    }

    /// Append one register write to a packet.
    fn push_reg_write(operations: &mut Vec<u8>, ap: bool, register: u8, value: u32) {
        operations.push(SWD_OP_REG_WRITE);
        operations.extend_from_slice(&0x0029u16.to_le_bytes());
        operations.push(Self::request_byte(ap, false, register));
        operations.extend_from_slice(&value.to_le_bytes());
        operations.push((value.count_ones() % 2) as u8);
    }

    /// Append one register read to a packet.
    fn push_reg_read(operations: &mut Vec<u8>, ap: bool, register: u8) {
        operations.push(SWD_OP_REG_READ);
        operations.extend_from_slice(&0x0022u16.to_le_bytes());
        operations.push(Self::request_byte(ap, true, register));
    }

    /// Pull the values a packet of [address write, read, buffer read] produced.
    ///
    /// Each transfer replies with a tag, an acknowledge, four bytes and a parity
    /// byte. The buffer read is the one that carries the value: an access port
    /// read reports the previous transfer's result, and the buffer register
    /// holds the one it just made.
    fn take_buffered_reads(body: &[u8], count: usize) -> SwdResult<Vec<u32>> {
        Self::expect_write_acks(body, count)?;
        let mut values = Vec::with_capacity(count);
        for index in 0..count {
            // Two bytes of acknowledge for the address write, then one seven
            // byte read reply per value produced so far.
            let at = index * 14 + 2 + 7;
            if body.len() < at + 7 {
                return Err(SwdError::new(
                    "drw read",
                    format!("wanted {} bytes, got {}", at + 7, body.len()),
                ));
            }
            if body[at] != SWD_OP_REG_READ {
                return Err(SwdError::new("drw read", format!("tag {:02X}", body[at])));
            }
            let ack = body[at + 1] & 0x07;
            if ack != ACK_OK {
                return Err(SwdError::new("drw read", format!("ack {ack:#04X}")));
            }
            values.push(u32::from_le_bytes([
                body[at + 2],
                body[at + 3],
                body[at + 4],
                body[at + 5],
            ]));
        }
        Ok(values)
    }

    /// Check the acknowledge of every write in a reply.
    fn expect_write_acks(body: &[u8], count: usize) -> SwdResult<()> {
        for index in 0..count {
            let at = index * 2;
            if at + 1 >= body.len() {
                return Err(SwdError::new(
                    "write reply",
                    format!("wanted {count} acknowledges, got {body:02X?}"),
                ));
            }
            if body[at] != SWD_OP_REG_WRITE {
                return Err(SwdError::new(
                    "write reply",
                    format!("word {index}: tag {:02X}", body[at]),
                ));
            }
            let ack = body[at + 1] & 0x07;
            if ack != ACK_OK {
                return Err(SwdError::new(
                    "write reply",
                    format!("word {index}: ack {ack:#04X}"),
                ));
            }
        }
        Ok(())
    }

    /// Read one word of target memory.
    pub fn read_word(&self, shape: PortShape, address: u32) -> SwdResult<u32> {
        self.ensure_prepared(shape, CSW_32BIT)?;

        // The address, the read and the buffer fetch travel as one packet: the
        // operations in a group run in order, so by the time the buffer register
        // is read the access port has already filled it. Splitting them costs a
        // whole round trip for the second half.
        let mut operations = Vec::with_capacity(27);
        Self::push_reg_write(&mut operations, true, 0x04, address);
        Self::push_reg_read(&mut operations, true, 0x0C);
        Self::push_reg_read(&mut operations, false, DP_RDBUFF);
        let body = self.run_group(&operations, 17)?;

        Ok(Self::take_buffered_reads(&body, 1)?[0])
    }

    // -- core control ------------------------------------------------------

    /// Read the debug halt and status register.
    fn debug_status(&self, shape: PortShape) -> SwdResult<u32> {
        self.read_word(shape, DHCSR)
    }

    /// Stop the core, leaving it where it is.
    ///
    /// A halt request is answered at an instruction boundary, which assumes the
    /// core is executing something it can finish. A blank part has no vector
    /// table, so the moment it is let go it faults into lockup and never reaches
    /// a boundary. Holding the halt request across a reset stops it before the
    /// first instruction instead, which does not depend on the part's contents.
    ///
    /// Whatever the status register last said travels in the error: "did not
    /// stop" alone cannot tell a locked-up core from one whose status was never
    /// read at all.
    pub fn halt_core(&self, shape: PortShape) -> SwdResult<()> {
        self.write_word(shape, DHCSR, DHCSR_KEY | DHCSR_ENABLE | DHCSR_HALT)?;
        let mut last = 0u32;
        for _ in 0..1000 {
            last = self.debug_status(shape)?;
            if last & DHCSR_STATUS_HALTED != 0 {
                return Ok(());
            }
        }

        // Still running or locked up. Reset the part with the halt request
        // already asserted, then ask it again.
        self.write_word(shape, DHCSR, DHCSR_KEY | DHCSR_ENABLE | DHCSR_HALT)?;
        self.reset_core(shape)?;
        self.write_word(shape, DHCSR, DHCSR_KEY | DHCSR_ENABLE | DHCSR_HALT)?;
        for _ in 0..1000 {
            last = self.debug_status(shape)?;
            if last & DHCSR_STATUS_HALTED != 0 {
                return Ok(());
            }
        }

        Err(SwdError::new(
            "halt",
            format!("the core did not stop; DHCSR reads 0x{last:08X}"),
        ))
    }

    /// Let the core run again.
    pub fn resume_core(&self, shape: PortShape) -> SwdResult<()> {
        self.write_word(shape, DHCSR, DHCSR_KEY | DHCSR_ENABLE)?;
        Ok(())
    }

    /// Restart the part.
    ///
    /// Used when handing it back: a core left stopped part way through a routine
    /// has a program counter pointing into memory that no longer means anything.
    pub fn reset_core(&self, shape: PortShape) -> SwdResult<()> {
        // A reset clears the access port's control register along with
        // everything else, so the cached setup has to go.
        self.prepared.set(None);
        self.write_word(shape, AIRCR, AIRCR_RESET)
    }

    /// Whether the core is stopped, and if it is, whether that was a fault.
    pub fn core_state(&self, shape: PortShape) -> SwdResult<CoreState> {
        let status = self.debug_status(shape)?;
        Ok(CoreState {
            halted: status & DHCSR_STATUS_HALTED != 0,
            lockup: status & DHCSR_STATUS_LOCKUP != 0,
        })
    }

    /// Read one core register, which requires the core to be stopped.
    pub fn read_core_register(&self, shape: PortShape, register: u16) -> SwdResult<u32> {
        self.write_word(shape, DCRSR, DCRSR_READ | u32::from(register))?;
        // The transfer is not instant; the value is only there once the register
        // reports that it is no longer busy.
        for _ in 0..100 {
            let selector = self.read_word(shape, DCRSR)?;
            if selector & (1 << 16) == 0 {
                return self.read_word(shape, DCRDR);
            }
        }
        Err(SwdError::new(
            "read register",
            "the transfer never finished".to_string(),
        ))
    }

    /// Write one core register, which requires the core to be stopped.
    pub fn write_core_register(
        &self,
        shape: PortShape,
        register: u16,
        value: u32,
    ) -> SwdResult<()> {
        self.write_word(shape, DCRDR, value)?;
        self.write_word(shape, DCRSR, DCRSR_WRITE | u32::from(register))?;
        for _ in 0..100 {
            let selector = self.read_word(shape, DCRSR)?;
            if selector & (1 << 16) == 0 {
                return Ok(());
            }
        }
        Err(SwdError::new(
            "write register",
            "the transfer never finished".to_string(),
        ))
    }

    /// Write a run of words, which is how a routine is placed in target memory.
    pub fn write_words(&self, shape: PortShape, address: u32, words: &[u32]) -> SwdResult<()> {
        for (index, value) in words.iter().enumerate() {
            self.write_word(shape, address + (index as u32) * 4, *value)?;
        }
        Ok(())
    }

    ///
    /// One packet per word costs seven round trips to the adapter for every
    /// word, which is slow and fragile: each of those exchanges is a chance for
    /// a reply to arrive misaligned. Several reads travel in one packet instead,
    /// sharing a single round trip.
    ///
    /// The address register counts on by itself as words are read, but only so
    /// far, so it is rewritten at each block boundary. One read is issued and
    /// discarded first, because access port reads are posted and the value from
    /// the last one only comes back on the next transaction.
    ///
    /// `batch_words` is a parameter rather than a constant because the usable
    /// size depends on the adapter and has to be found by measurement.
    pub fn read_words(
        &self,
        shape: PortShape,
        address: u32,
        count: usize,
        batch_words: usize,
    ) -> SwdResult<Vec<u32>> {
        let batch = batch_words.clamp(1, MAX_BATCH_WORDS);
        let mut values = Vec::with_capacity(count);
        let mut done = 0usize;

        while done < count {
            let block = BLOCK_WORDS.min(count - done);
            self.prepare(shape, address.wrapping_add((done as u32) * 4))?;

            // Prime the pipeline so the batched replies line up with the
            // addresses that were asked for.
            let (ack, _) = self.read_raw(true, 0x0C)?;
            if ack != ACK_OK {
                return Err(SwdError::new("drw prime", format!("ack {ack:#04X}")));
            }

            let mut got = 0usize;
            while got < block {
                let take = batch.min(block - got);
                values.extend(self.read_drw_batch(take)?);
                got += take;
            }
            done += block;
        }

        Ok(values)
    }

    /// Read `count` consecutive words in one packet.
    fn read_drw_batch(&self, count: usize) -> SwdResult<Vec<u32>> {
        let request = Self::request_byte(true, true, 0x0C);
        let mut operations = Vec::with_capacity(count * 4);
        for _ in 0..count {
            operations.push(SWD_OP_REG_READ);
            operations.extend_from_slice(&0x0022u16.to_le_bytes());
            operations.push(request);
        }

        // Each read replies with a tag, an acknowledge, four bytes and a parity
        // byte, and the packet closes with the idle sequence.
        let body = self.run_group(&operations, count * 7 + 1)?;
        if body.len() < count * 7 {
            return Err(SwdError::new(
                "batch reply",
                format!("wanted {} bytes, got {}", count * 7, body.len()),
            ));
        }

        let mut values = Vec::with_capacity(count);
        for index in 0..count {
            let offset = index * 7;
            if body[offset] != SWD_OP_REG_READ {
                return Err(SwdError::new(
                    "batch reply",
                    format!("word {index}: tag {:02X}", body[offset]),
                ));
            }
            let ack = body[offset + 1] & 0x07;
            if ack != ACK_OK {
                return Err(SwdError::new(
                    "batch reply",
                    format!("word {index}: ack {ack:#04X}"),
                ));
            }
            values.push(u32::from_le_bytes([
                body[offset + 2],
                body[offset + 3],
                body[offset + 4],
                body[offset + 5],
            ]));
        }
        Ok(values)
    }

    /// Read one halfword of target memory.
    ///
    /// Used to check what address the access port actually uses: if it ignores
    /// the low address bit, a read at the next halfword returns the one before.
    pub fn read_halfword(&self, shape: PortShape, address: u32) -> SwdResult<u16> {
        self.ensure_prepared(shape, CSW_16BIT)?;

        let mut operations = Vec::with_capacity(27);
        Self::push_reg_write(&mut operations, true, 0x04, address);
        Self::push_reg_read(&mut operations, true, 0x0C);
        Self::push_reg_read(&mut operations, false, DP_RDBUFF);
        let body = self.run_group(&operations, 17)?;

        Ok(Self::take_buffered_reads(&body, 1)?[0] as u16)
    }

    /// Write one halfword of target memory.
    ///
    /// A part that only accepts halfword writes to its flash rejects anything
    /// wider, so the access size has to match what it expects.
    pub fn write_halfword(&self, shape: PortShape, address: u32, value: u16) -> SwdResult<()> {
        self.ensure_prepared(shape, CSW_16BIT)?;

        let mut operations = Vec::with_capacity(18);
        Self::push_reg_write(&mut operations, true, 0x04, address);
        Self::push_reg_write(&mut operations, true, 0x0C, u32::from(value));
        let body = self.run_group(&operations, 5)?;
        Self::expect_write_acks(&body, 2)
    }

    /// Write several words in one packet.
    ///
    /// Each pair is an address register write followed by a data register write,
    /// so a burst costs one round trip rather than one per word. The setup is
    /// already in place by then, which is the other half of why this is worth
    /// doing: a caller with eight writes to make should hand them over in one
    /// call rather than make eight.
    pub fn write_pairs(&self, shape: PortShape, writes: &[(u32, u32)]) -> SwdResult<()> {
        if writes.is_empty() {
            return Ok(());
        }
        self.ensure_prepared(shape, CSW_32BIT)?;

        let mut operations = Vec::with_capacity(writes.len() * 18);
        for (address, value) in writes {
            Self::push_reg_write(&mut operations, true, 0x04, *address);
            Self::push_reg_write(&mut operations, true, 0x0C, *value);
        }
        let body = self.run_group(&operations, writes.len() * 4 + 1)?;
        Self::expect_write_acks(&body, writes.len() * 2)
    }

    /// Write one word of target memory.
    pub fn write_word(&self, shape: PortShape, address: u32, value: u32) -> SwdResult<()> {
        self.write_pairs(shape, &[(address, value)])
    }

    /// Move bytes through the RP2350 QSPI passthrough.
    ///
    /// The part exposes a direct mode where each write to the transmit register
    /// clocks one byte out and each read of the receive register collects one
    /// byte, with chip select held low for the whole exchange. That turns the
    /// debug port into an SPI host, so the external flash can be erased and
    /// programmed with ordinary serial flash commands instead of a routine
    /// loaded into target RAM.
    ///
    /// Up to four bytes may be in flight, which keeps the exchange from
    /// stalling between every byte.
    pub fn rp2350_spi_transfer(
        &self,
        shape: PortShape,
        tx: &[u8],
        dummy_len: usize,
        rx_len: usize,
    ) -> SwdResult<Vec<u8>> {
        const CSR: u32 = 0x400d_0000;
        const TX: u32 = 0x400d_0004;
        const RX: u32 = 0x400d_0008;
        const CSR_ENABLE: u32 = 1 << 0;
        const CSR_CS0: u32 = 1 << 2;
        const TX_NOPUSH: u32 = 1 << 20;
        const TX_OUTPUT_ENABLE: u32 = 1 << 19;

        let mut control = self.read_word(shape, CSR)?;
        control |= CSR_ENABLE | CSR_CS0;
        self.write_word(shape, CSR, control)?;

        let total = tx.len() + dummy_len + rx_len;
        let mut received = Vec::with_capacity(rx_len);
        let mut sent = 0usize;
        let mut got = 0usize;

        let outcome = (|| -> SwdResult<()> {
            while sent < total || got < rx_len {
                let in_flight =
                    sent as isize - tx.len() as isize - dummy_len as isize - got as isize;
                if sent < total && in_flight < 4 {
                    let word = if sent < tx.len() {
                        u32::from(tx[sent]) | TX_NOPUSH | TX_OUTPUT_ENABLE
                    } else if sent < tx.len() + dummy_len {
                        TX_NOPUSH
                    } else {
                        0
                    };
                    self.write_word(shape, TX, word)?;
                    sent += 1;
                    continue;
                }
                if got < rx_len {
                    let value = self.read_word(shape, RX)?;
                    received.push(value as u8);
                    got += 1;
                }
            }
            Ok(())
        })();

        // Leave direct mode whichever way the exchange went, otherwise the part
        // stays off the bus and the next access looks like a dead target.
        control &= !(CSR_ENABLE | CSR_CS0);
        let released = self.write_word(shape, CSR, control);
        outcome?;
        released?;
        Ok(received)
    }
}

/// Find where a group reply starts.
///
/// The shape is a marker byte, a two byte body length, then the body, which
/// begins with one of the operation tags the protocol uses. Requiring all three
/// to agree keeps a chance marker inside the data from being taken for a start.
///
/// The adapter sometimes drops the marker itself and the reply then begins with
/// the length. That shape is accepted only after every marked candidate has been
/// ruled out, and only when the length accounts for exactly the bytes that
/// remain, so a complete marked reply is never passed over for a guess.
fn locate_group(reply: &[u8]) -> Option<GroupStart> {
    let looks_like_length = |at: usize| -> Option<usize> {
        // The reply arrives in whatever pieces the driver hands over, so a
        // byte stream that stops between the marker and its length is normal.
        // Reading the two length bytes out of range would panic here, which on
        // this path means the whole sidecar process.
        let length_bytes = reply.get(at..at.checked_add(2)?)?;
        let declared = u16::from_le_bytes([length_bytes[0], length_bytes[1]]) as usize;
        if declared < 2 || at + 2 + declared > reply.len() {
            return None;
        }
        let tag = reply[at + 2];
        if tag == SWD_OP_REG_WRITE || tag == SWD_OP_REG_READ || tag == SWD_OP_SEQ_WRITE {
            return Some(declared);
        }
        None
    };

    for (start, byte) in reply.iter().enumerate() {
        if *byte != CH347_CMD_SWD {
            continue;
        }
        if let Some(declared) = looks_like_length(start + 1) {
            return Some(GroupStart {
                at: start,
                header: 3,
                body: declared,
            });
        }
    }

    for start in 0..reply.len().saturating_sub(3) {
        if let Some(declared) = looks_like_length(start) {
            return Some(GroupStart {
                at: start,
                header: 2,
                body: declared,
            });
        }
    }

    None
}

/// Where a group reply begins and how much of it there is.
struct GroupStart {
    /// Offset of the marker, or of the length when the marker was lost.
    at: usize,
    /// Size of the header, three bytes with the marker and two without.
    header: usize,
    /// Declared size of the body that follows the header.
    body: usize,
}

/// Interface paths for every present CH341/CH347 parallel device.
pub fn enumerate_interfaces() -> Result<Vec<String>, String> {
    let mut paths = Vec::new();

    unsafe {
        let flags = DIGCF_PRESENT | DIGCF_DEVICEINTERFACE;
        let info = SetupDiGetClassDevsW(Some(&CH341PAR_INTERFACE), PCWSTR::null(), None, flags)
            .map_err(|error| format!("SetupDiGetClassDevsW failed: {error}"))?;
        if info == HDEVINFO::default() || info.is_invalid() {
            return Err("SetupDiGetClassDevsW returned no set".to_string());
        }

        let mut index = 0u32;
        loop {
            let mut data = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            let more =
                SetupDiEnumDeviceInterfaces(info, None, &CH341PAR_INTERFACE, index, &mut data);
            if more.is_err() {
                break;
            }

            let mut needed = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(info, &data, None, 0, Some(&mut needed), None);
            if needed == 0 {
                index += 1;
                continue;
            }

            let mut buffer = vec![0u8; needed as usize];
            let detail = buffer.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(info, &data, Some(detail), needed, None, None)
                .is_err()
            {
                index += 1;
                continue;
            }

            // The detail structure ends in a variable length path, so the
            // string is read straight out of the buffer rather than through the
            // single-element array the binding declares for it. The path starts
            // right after the size field.
            let base = buffer.as_ptr().add(std::mem::size_of::<u32>()) as *const u16;
            let mut length = 0usize;
            while *base.add(length) != 0 {
                length += 1;
            }
            if length > 0 {
                let raw = std::slice::from_raw_parts(base, length);
                if let Ok(path) = String::from_utf16(raw) {
                    paths.push(path);
                }
            }

            index += 1;
        }

        let _ = SetupDiDestroyDeviceInfoList(info);
    }

    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- request bytes ---------------------------------------------------
    //
    // A single misplaced bit here turns a read into an idle sequence and the
    // port silently stops answering, which is exactly the failure this was
    // written to pin down.

    #[test]
    fn read_of_the_identification_register_is_a_known_byte() {
        // Reading DPIDR: start, read, no address bits, parity set, park.
        assert_eq!(Ch347Swd::request_byte(false, true, 0x00), 0xA5);
    }

    #[test]
    fn access_port_data_read_is_a_known_byte() {
        // Reading the data register of an access port.
        assert_eq!(Ch347Swd::request_byte(true, true, 0x0C), 0x9F);
    }

    #[test]
    fn access_port_data_write_is_a_known_byte() {
        assert_eq!(Ch347Swd::request_byte(true, false, 0x0C), 0xBB);
    }

    #[test]
    fn access_port_control_write_is_a_known_byte() {
        assert_eq!(Ch347Swd::request_byte(true, false, 0x00), 0xA3);
    }

    #[test]
    fn parity_reflects_only_the_four_meaningful_bits() {
        // Every combination must carry a parity bit that matches the count of
        // ones in the two lane bits and the two address bits.
        for ap in [false, true] {
            for read in [false, true] {
                for register in 0u8..16 {
                    let byte = Ch347Swd::request_byte(ap, read, register);
                    let payload = byte & 0x1E;
                    let expected = if payload.count_ones() % 2 == 1 {
                        0x20
                    } else {
                        0
                    };
                    assert_eq!(
                        byte & 0x20,
                        expected,
                        "register {register} ap {ap} read {read}"
                    );
                    // Start and park are always set, stop always clear.
                    assert_eq!(byte & 0x81, 0x81);
                    assert_eq!(byte & 0x40, 0x00);
                }
            }
        }
    }

    // ---- reply location --------------------------------------------------

    #[test]
    fn a_complete_reply_starts_at_the_marker() {
        let reply = [0xE8, 0x03, 0x00, 0xA0, 0x01, 0xA1];
        let start = locate_group(&reply).expect("a marked reply must be found");
        assert_eq!(start.at, 0);
        assert_eq!(start.header, 3);
        assert_eq!(start.body, 3);
    }

    #[test]
    fn a_reply_whose_marker_was_lost_is_still_found() {
        // The marker is gone and a stray byte from an earlier reply trails the
        // body.
        let reply = [
            0x08, 0x00, 0xA2, 0x01, 0xF8, 0x27, 0x00, 0x10, 0x00, 0xA1, 0x77,
        ];
        let start = locate_group(&reply).expect("a markerless reply must be found");
        assert_eq!(start.at, 0);
        assert_eq!(start.header, 2);
        assert_eq!(start.body, 8);
    }

    #[test]
    fn leftover_bytes_before_the_marker_are_skipped() {
        let reply = [0x77, 0x34, 0xE8, 0x03, 0x00, 0xA0, 0x01, 0xA1];
        let start = locate_group(&reply).expect("the marker must be found past the leftovers");
        assert_eq!(start.at, 2);
        assert_eq!(start.header, 3);
    }

    #[test]
    fn a_reply_with_nothing_recognisable_is_rejected() {
        assert!(locate_group(&[]).is_none());
        assert!(locate_group(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]).is_none());
        // A marker followed by a length that cannot fit is not a start.
        assert!(locate_group(&[0xE8, 0xFF, 0xFF, 0xA2]).is_none());
    }

    #[test]
    fn a_reply_that_stops_after_the_marker_is_rejected_rather_than_read_past() {
        // The marker is also a legal byte inside a body, so a partial read can
        // end on one. That used to index past the end of the buffer and take
        // the process with it, which is a long way from "this reply is
        // incomplete".
        assert!(locate_group(&[0xE8]).is_none());
        assert!(locate_group(&[0x77, 0xE8]).is_none());
        assert!(locate_group(&[0xE8, 0x03]).is_none());
        // A complete reply that happens to end on a marker is still found.
        let reply = [0xE8, 0x02, 0x00, 0xA0, 0x01, 0xE8];
        let start = locate_group(&reply).expect("the leading reply must be found");
        assert_eq!(start.at, 0);
        assert_eq!(start.body, 2);
    }

    // ---- reply layout for a folded read ----------------------------------
    //
    // A read is one packet: the address write, the access, then the buffer
    // fetch. The reply is therefore three concatenated replies, and the value
    // lives in the third. The offsets below are the whole point of these tests.

    #[test]
    fn a_folded_read_takes_the_value_from_the_buffer_reply() {
        let body = [
            0xA0, 0x01, // address write acknowledged
            0xA2, 0x01, 0xDE, 0xAD, 0xBE, 0xEF, 0x00, // the access port's own reply
            0xA2, 0x01, 0x78, 0x56, 0x34, 0x12, 0x01, // the buffer, which holds the value
        ];
        let values = Ch347Swd::take_buffered_reads(&body, 1).expect("a complete reply must parse");
        assert_eq!(values, vec![0x1234_5678]);
    }

    #[test]
    fn a_folded_read_reports_an_unacknowledged_write() {
        // The access port replied with WAIT rather than OK.
        let body = [
            0xA0, 0x02, 0xA2, 0x01, 0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0xA2, 0x01, 0x78, 0x56, 0x34,
            0x12, 0x01,
        ];
        assert!(Ch347Swd::take_buffered_reads(&body, 1).is_err());
    }

    #[test]
    fn a_folded_read_reports_a_truncated_reply() {
        let body = [
            0xA0, 0x01, 0xA2, 0x01, 0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0xA2, 0x01,
        ];
        assert!(Ch347Swd::take_buffered_reads(&body, 1).is_err());
    }

    // ---- address port selection -----------------------------------------
    #[test]
    fn adiv5_puts_the_port_in_the_top_byte_and_keeps_the_register_low() {
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_CSW), 0x00);
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_TAR), 0x00);
        // The data register offset is 0x0C, whose low nibble survives.
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_DRW), 0x00);
        assert_eq!(AddressSpace::Adiv5.select(2, ADIV5_CSW), 0x0200_0000);
    }

    #[test]
    fn adiv6_selects_one_bank_for_the_whole_access_port_block() {
        // The select register carries the port number and the bank, and the
        // individual register within the bank is chosen by the address bits of
        // the transfer itself. The control, address and data registers all sit
        // in the same bank, so masking drops the bits that tell them apart --
        // which is the point, not a mistake.
        assert_eq!(AddressSpace::Adiv6.select(0, ADIV6_CSW), 0xD00);
        assert_eq!(AddressSpace::Adiv6.select(0, ADIV6_TAR), 0xD00);
        assert_eq!(AddressSpace::Adiv6.select(0, ADIV6_DRW), 0xD00);
        // The same holds with a port number set, which is what the RP2350 uses.
        assert_eq!(AddressSpace::Adiv6.select(0x2000, ADIV6_CSW), 0x2D00);
        assert_eq!(AddressSpace::Adiv6.select(0x2000, ADIV6_TAR), 0x2D00);
        assert_eq!(AddressSpace::Adiv6.select(0x2000, ADIV6_DRW), 0x2D00);
    }

    #[test]
    fn adiv5_selects_with_the_register_nibble_not_the_full_offset() {
        // The control, address and data registers differ only in bits two and
        // three, and those are carried by the transfer rather than by the
        // select register.
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_CSW), 0x00);
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_TAR), 0x00);
        assert_eq!(AddressSpace::Adiv5.select(0, ADIV5_DRW), 0x00);
        assert_eq!(AddressSpace::Adiv5.select(0x20, ADIV5_CSW), 0x2000_0000);
    }

    // ---- wake sequence selection -----------------------------------------
    //
    // Which sequence the retry uses is a content question, not an address one.

    #[test]
    fn the_two_wake_sequences_differ_in_content() {
        // Everything below leans on this: if the sequences compared equal, the
        // choice could not be made by content at all. They differ in length and,
        // in the common prefix, in all but two bytes.
        assert_ne!(WAKE_JTAG_TO_SWD.len(), WAKE_JTAG_TO_DORMANT_TO_SWD.len());
        assert_ne!(WAKE_JTAG_TO_SWD, WAKE_JTAG_TO_DORMANT_TO_SWD);
    }

    #[test]
    fn the_plain_switch_is_recognised_by_content_not_by_address() {
        // A separate allocation holding the same bytes sits at a different
        // address. Pointer equality calls that unrecognised; content equality
        // has to see it as the plain switch, because the caller's sequence may
        // be a copy of the constant rather than the constant itself.
        let copy = WAKE_JTAG_TO_SWD.to_vec();
        assert!(is_plain_switch(&copy));
        assert!(!is_plain_switch(WAKE_JTAG_TO_DORMANT_TO_SWD));
    }

    // ---- transfer size limit ---------------------------------------------
    //
    // These are properties of the constants above, so they are checked while
    // compiling rather than at run time.

    const _: () = assert!(8 + MAX_PAYLOAD_PER_READ <= 520);
    const _: () = assert!(MAX_PAYLOAD_PER_READ >= 32);
    // Each read replies with seven bytes, plus the three byte group header.
    const _: () = assert!(3 + MAX_BATCH_WORDS * 7 + 4 <= MAX_PAYLOAD_PER_READ);
}
