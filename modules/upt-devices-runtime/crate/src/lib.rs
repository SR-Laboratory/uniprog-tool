pub mod ch34x;
// CH341 family transport.
pub mod ch341;
// CH347 family transport.
pub mod ch347;
pub mod serprog;
// Reading and writing a target's memory and core. Every flash strategy below
// goes through this, so the cost of a transfer is decided in one place.
pub mod target;
// Serial Wire Debug over the vendor driver interface, with no dependency on the
// closed userspace library.
pub mod swd;
// Erase and program sequences for a serial flash reached through a target's SPI
// bridge.
pub mod serial_flash;
// Programming a part's internal flash through the controller it provides.
pub mod stm32_flash;
