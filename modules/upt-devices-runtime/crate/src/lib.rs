pub mod ch34x;
pub mod serprog;
// Serial Wire Debug over the vendor driver interface, with no dependency on the
// closed userspace library.
pub mod swd;
// Erase and program sequences for a serial flash reached through a target's SPI
// bridge.
pub mod serial_flash;
// Programming a part's internal flash through the controller it provides.
pub mod stm32_flash;
