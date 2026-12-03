//! Reading and writing a target's memory and core.
//!
//! Everything that programs a part goes through here: an internal flash
//! controller, a serial flash sitting behind the part's own bridge, a routine
//! placed in the part's memory and run on its core. They differ in what they ask
//! for, not in how they ask.
//!
//! Keeping one interface is what makes the cost of a transfer payable once. A
//! strategy says which words it wants and in what order; the transport decides
//! how many packets that takes. A strategy that writes a thousand words one
//! call at a time cannot be rescued by a faster transport, and a transport that
//! batches cannot help a strategy that never asks it to.
//!
//! The addresses below are the Cortex-M debug block. They are the same on every
//! part of this kind, so they belong here rather than beside one transport.

// -- the error every transport and every strategy reports -------------------
//
// It lives here, not in the SWD module, because this module is the neutral seam:
// a strategy that drives a flash controller never names a transport, and this
// file must not need to either. The SWD module re-exports it so existing paths
// keep working.

/// A transaction that the part answered with something other than success.
#[derive(Debug, Clone)]
pub struct SwdError {
    pub operation: &'static str,
    pub detail: String,
}

impl std::fmt::Display for SwdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.operation, self.detail)
    }
}

impl std::error::Error for SwdError {}

impl SwdError {
    pub fn new(operation: &'static str, detail: impl Into<String>) -> Self {
        SwdError {
            operation,
            detail: detail.into(),
        }
    }
}

// -- core control ----------------------------------------------------------
//
// A part whose flash refuses the narrow writes a debugger can make has to
// program itself. That means driving its core: stop it, hand it arguments, let
// it run one routine, wait for it to stop again.

/// Debug halt and status. Writing the key alongside the request stops or starts
/// the core.
pub const DHCSR: u32 = 0xE000_EDF0;
/// Read or write one core register.
pub const DCRSR: u32 = 0xE000_EDF4;
/// Holds the value being transferred by the register access.
pub const DCRDR: u32 = 0xE000_EDF8;
/// Application interrupt and reset control.
pub const AIRCR: u32 = 0xE000_ED0C;

/// Direction half of a register access; anything else is ignored.
pub const DCRSR_READ: u32 = 0x0000_0000;
pub const DCRSR_WRITE: u32 = 0x0001_0000;

/// Status bits in the halt register.
pub const DHCSR_HALT: u32 = 1 << 1;
pub const DHCSR_ENABLE: u32 = 1 << 0;
pub const DHCSR_STATUS_LOCKUP: u32 = 1 << 19;
pub const DHCSR_STATUS_HALTED: u32 = 1 << 17;
/// Key that must accompany every halt or run request.
pub const DHCSR_KEY: u32 = 0xA05F_0000;

/// Writing the key with the reset request restarts the part, which is how it is
/// left after being used.
pub const AIRCR_RESET: u32 = 0x05FA_0004;

/// Core register numbers as the transfer register expects them.
pub const CORE_R0: u16 = 0;
pub const CORE_R1: u16 = 1;
pub const CORE_R2: u16 = 2;
pub const CORE_R3: u16 = 3;
pub const CORE_R4: u16 = 4;
pub const CORE_R5: u16 = 5;
pub const CORE_SP: u16 = 13;
pub const CORE_LR: u16 = 14;
pub const CORE_PC: u16 = 15;
pub const CORE_XPSR: u16 = 16;

/// What a core is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoreState {
    pub halted: bool,
    pub lockup: bool,
}

/// The largest single transfer this layer will carry out.
///
/// Lengths arrive from a caller — over IPC, over the sidecar protocol — and are
/// used to size an allocation and to compute a byte count. An unbounded value
/// therefore either overflows the arithmetic or asks for an allocation that
/// cannot be satisfied, and either way the failure lands far from the request
/// that caused it. Sixty-four megabytes is far more than any part this reaches
/// holds internally, and it is the same ceiling the sidecar protocol already
/// puts on a frame.
pub const MAX_TRANSFER_BYTES: usize = 64 * 1024 * 1024;

/// Everything that touches a target's memory or core.
///
/// Only the two word transfers are required. Everything else has a default that
/// is correct but slow, so a transport can be written before it is fast: a
/// transport that cannot batch is still usable, and one that can says so by
/// overriding [`TargetAccess::write_pairs`].
pub trait TargetAccess {
    fn read(&mut self, address: u32) -> Result<u32, SwdError>;
    fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError>;

    /// Write several words, in one packet where the transport can manage it.
    ///
    /// This is the difference between a flash write taking minutes and taking
    /// seconds, and it is why the interface takes a list rather than one word:
    /// a strategy that has eight writes to make should say so once. The default
    /// writes them one at a time.
    fn write_pairs(&mut self, writes: &[(u32, u32)]) -> Result<(), SwdError> {
        for (address, value) in writes {
            self.write(*address, *value)?;
        }
        Ok(())
    }

    /// Write one halfword.
    ///
    /// Programming some parts works in halfwords, and a part that only accepts
    /// halfword writes rejects anything wider. A transport that can size its
    /// accesses should override this; the fallback is correct only where a
    /// wider write happens to be accepted.
    fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), SwdError> {
        self.write(address, u32::from(value))
    }

    // -- core control ------------------------------------------------------
    //
    // Needed only by the path that lets the part program itself. A transport
    // that cannot do this leaves the defaults, and the caller reports that the
    // part's own core cannot be used.

    fn halt_core(&mut self) -> Result<(), SwdError> {
        Err(SwdError::new(
            "halt",
            "this transport cannot stop the core".to_string(),
        ))
    }

    fn resume_core(&mut self) -> Result<(), SwdError> {
        Err(SwdError::new(
            "resume",
            "this transport cannot start the core".to_string(),
        ))
    }

    fn reset_core(&mut self) -> Result<(), SwdError> {
        Err(SwdError::new(
            "reset",
            "this transport cannot reset the part".to_string(),
        ))
    }

    fn core_halted(&mut self) -> Result<bool, SwdError> {
        Err(SwdError::new(
            "state",
            "this transport cannot read the core".to_string(),
        ))
    }

    fn read_core_register(&mut self, _register: u16) -> Result<u32, SwdError> {
        Err(SwdError::new(
            "register",
            "this transport cannot read a register".to_string(),
        ))
    }

    fn write_core_register(&mut self, _register: u16, _value: u32) -> Result<(), SwdError> {
        Err(SwdError::new(
            "register",
            "this transport cannot write a register".to_string(),
        ))
    }
}
