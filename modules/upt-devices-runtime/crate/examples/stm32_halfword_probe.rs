//! Write two adjacent halfwords and read them back.
//!
//! The controller sequence is separate from the transport below it, and a bug in
//! one looks exactly like a bug in the other. This drives the transport on its
//! own: erase a page, write one halfword through the controller, write the next
//! one through the controller, then read them back together. If only one lands,
//! the transport is dropping writes; if both land, the fault is in the sequence.
//!
//! Destructive: it overwrites the page it is pointed at.
//!
//!   UPT_PAGE=0x0800FC00 cargo run --example stm32_halfword_probe

use upt_devices::stm32_flash::{FlashRegisters, InternalFlash};
use upt_devices::swd::{AddressSpace, Ch347Swd, PortShape, SwdError, WAKE_JTAG_TO_SWD};
use upt_devices::target::TargetAccess;

struct AdapterPort<'a> {
    adapter: &'a Ch347Swd,
    shape: PortShape,
}

impl TargetAccess for AdapterPort<'_> {
    fn read(&mut self, address: u32) -> Result<u32, SwdError> {
        self.adapter.read_word(self.shape, address)
    }

    fn write(&mut self, address: u32, value: u32) -> Result<(), SwdError> {
        self.adapter.write_word(self.shape, address, value)
    }

    fn write_halfword(&mut self, address: u32, value: u16) -> Result<(), SwdError> {
        self.adapter.write_halfword(self.shape, address, value)
    }
}

fn main() {
    let page: u32 = std::env::var("UPT_PAGE")
        .ok()
        .and_then(|text| {
            let trimmed = text.trim();
            match trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                Some(rest) => u32::from_str_radix(rest, 16).ok(),
                None => trimmed.parse().ok(),
            }
        })
        .unwrap_or(0x0800_FC00);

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

    let shape = PortShape::custom(AddressSpace::Adiv6, 0x2000, WAKE_JTAG_TO_SWD, true);
    let shape = match adapter.identify(shape) {
        Ok(id) => {
            println!("device id 0x{id:08X}");
            shape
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

    let read_word = |address: u32| adapter.read_word(shape, address);

    println!("page 0x{page:08X}");

    // Erase first so both halfwords have somewhere to land.
    {
        let mut port = AdapterPort {
            adapter: &adapter,
            shape,
        };
        let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), 1024);
        match flash.erase_page(page) {
            Ok(()) => println!("  erased"),
            Err(error) => {
                println!("  erase failed: {error}");
                return;
            }
        }
    }

    match read_word(page) {
        Ok(value) => println!("  after erase: 0x{value:08X}"),
        Err(error) => {
            println!("  read failed: {error}");
            return;
        }
    }

    // Two writes through the controller, with the same waits the program loop
    // uses, so a missing halfword shows up here rather than in a whole sector.
    let writes = [
        (0u32, 0x1234u16),
        (2, 0x5678),
        (4, 0x9ABCu16),
        (6, 0xDEF0u16),
    ];
    {
        let mut port = AdapterPort {
            adapter: &adapter,
            shape,
        };
        let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), 1024);
        for (offset, value) in writes {
            match flash.program(page + offset, &value.to_le_bytes()) {
                Ok(()) => println!("  wrote 0x{value:04X} at +{offset}"),
                Err(error) => {
                    println!("  write at +{offset} failed: {error}");
                    return;
                }
            }
        }
    }

    match read_word(page) {
        Ok(value) => {
            println!("  read back 0x{value:08X}");
            let expected = 0xDEF0_9ABC_5678_1234u64;
            let got = value as u64;
            if got == expected & 0xFFFF_FFFF {
                println!("  first word matches what was written");
            } else {
                println!(
                    "  first word differs: wanted 0x{:08X}",
                    expected & 0xFFFF_FFFF
                );
            }
        }
        Err(error) => println!("  read failed: {error}"),
    }
    match read_word(page + 4) {
        Ok(value) => println!("  second word 0x{value:08X} (wanted 0xDEF09ABC)"),
        Err(error) => println!("  read failed: {error}"),
    }

    // If the port honours the low address bit, a halfword read at the next
    // address returns what is there; if it ignores it, the read returns the
    // halfword before it instead. That tells a dropped write apart from an
    // address the port never saw.
    for probe in [page, page + 2, page + 4, page + 6] {
        match adapter.read_halfword(shape, probe) {
            Ok(value) => println!("  halfword at +{}: 0x{value:04X}", probe - page),
            Err(error) => println!("  halfword at +{} failed: {error}", probe - page),
        }
    }

    // Put the page back the way it was found.
    {
        let mut port = AdapterPort {
            adapter: &adapter,
            shape,
        };
        let mut flash = InternalFlash::new(&mut port, FlashRegisters::f1(), 1024);
        match flash.erase_page(page) {
            Ok(()) => println!("  cleaned"),
            Err(error) => println!("  final erase failed: {error}"),
        }
    }
}
