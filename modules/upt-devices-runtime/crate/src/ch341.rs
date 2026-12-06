#![cfg(windows)]

use std::cell::{Cell, RefCell};

use windows::core::PCWSTR;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::ch34x::{ChipKind, ProgrammerHal};

const PARALLEL_INTERFACE: windows::core::GUID =
    windows::core::GUID::from_u128(0x5446f048_98b4_4ef0_96e8_27994bac0d00);

const DRIVER_IOCTL: u32 = 0x0022_3CD0;
const DRIVER_PACKET: usize = 0x208;
const DRIVER_MAX_BLOCK: usize = 0x1000;
const DRIVER_MIN_READ: usize = 0x20;

const CMD_CONTROL: u32 = 4;
const CMD_BLOCK_READ: u32 = 6;
const CMD_BLOCK_WRITE: u32 = 7;
const CMD_TIMEOUT: u32 = 9;
const CMD_WRITE_READ: u32 = 0x14;

const CTRL_VERSION: u8 = 0x5F;

const CMD_I2C_STREAM: u8 = 0xAA;
const CMD_UIO_STREAM: u8 = 0xAB;
const CMD_SPI_STREAM: u8 = 0xA8;
const I2C_STM_SET: u8 = 0x60;

const SPI_PACKET_DATA: usize = 0x1F;
const SPI_PIN_PACKET: usize = 0x20;
const CHIP_VERSION_PADDING: u8 = 0x20;
const TIMEOUT_MS: u32 = 2000;

const FRAME_LIMIT: usize = 508;

pub trait Transfer {
    fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String>;
}

struct DriverHandle {
    handle: HANDLE,
}

// SAFETY: the handle is owned by this value and only used behind its own
// borrow, so sending it moves the ownership rather than sharing it.
unsafe impl Send for DriverHandle {}

impl DriverHandle {
    fn open(path: &str) -> Result<Self, String> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the path is a NUL terminated wide string that outlives the call,
        // and the call has no other precondition.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                0x8000_0000 | 0x4000_0000,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|error| format!("CreateFileW({path}) failed: {error}"))?;
        if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
            return Err(format!("CreateFileW({path}) returned an invalid handle"));
        }
        Ok(Self { handle })
    }
}

impl Drop for DriverHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and this value owns it, so it
        // is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Transfer for DriverHandle {
    fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
        let capacity = output_len.max(DRIVER_PACKET);
        let mut output = vec![0u8; capacity];
        let mut returned = 0u32;
        // SAFETY: both buffers stay live for the call, their lengths match the
        // sizes announced, and the handle is owned by this value.
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                DRIVER_IOCTL,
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
}

pub fn enumerate_paths() -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    // SAFETY: every enumeration call receives the sizes and buffers it
    // requires, and the detail buffer is as large as reported.
    unsafe {
        let flags = DIGCF_PRESENT | DIGCF_DEVICEINTERFACE;
        let info = SetupDiGetClassDevsW(Some(&PARALLEL_INTERFACE), PCWSTR::null(), None, flags)
            .map_err(|error| format!("SetupDiGetClassDevsW failed: {error}"))?;
        if info.is_invalid() {
            return Err("SetupDiGetClassDevsW returned no set".to_string());
        }

        let mut index = 0u32;
        loop {
            let mut data = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(info, None, &PARALLEL_INTERFACE, index, &mut data)
                .is_err()
            {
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
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(info, &data, Some(detail), needed, None, None)
                .is_err()
            {
                index += 1;
                continue;
            }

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

pub fn enumerate() -> Result<Vec<(u32, ChipKind)>, String> {
    let mut found = Vec::new();
    for (index, path) in enumerate_paths()?.iter().enumerate() {
        let Ok(mut handle) = DriverHandle::open(path) else {
            continue;
        };
        if chip_type(&mut handle) == Some(0) {
            found.push((index as u32, ChipKind::Ch341A));
        }
    }
    Ok(found)
}

fn control(
    io: &mut dyn Transfer,
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    output_len: usize,
) -> Result<Vec<u8>, String> {
    let mut input = vec![0u8; DRIVER_PACKET];
    input[0..4].copy_from_slice(&CMD_CONTROL.to_le_bytes());
    input[4..8].copy_from_slice(&8u32.to_le_bytes());
    input[8] = request_type;
    input[9] = request;
    input[10..12].copy_from_slice(&value.to_le_bytes());
    input[12..14].copy_from_slice(&index.to_le_bytes());
    input[14..16].copy_from_slice(&length.to_le_bytes());

    let reply = io.ioctl(&input, output_len)?;
    if reply.len() <= 8 {
        return Err("control transfer returned no payload".to_string());
    }
    Ok(reply[8..].to_vec())
}

fn block_write(io: &mut dyn Transfer, command: u32, payload: &[u8]) -> Result<(), String> {
    if payload.len() > DRIVER_MAX_BLOCK {
        return Err(format!(
            "block write of {} bytes exceeds the driver limit",
            payload.len()
        ));
    }
    let mut input = Vec::with_capacity(8 + payload.len());
    input.extend_from_slice(&command.to_le_bytes());
    input.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    input.extend_from_slice(payload);
    io.ioctl(&input, 8)?;
    Ok(())
}

fn block_read(io: &mut dyn Transfer, length: usize) -> Result<Vec<u8>, String> {
    if length > DRIVER_MAX_BLOCK {
        return Err(format!(
            "block read of {length} bytes exceeds the driver limit"
        ));
    }
    let want = length.max(DRIVER_MIN_READ);
    let mut input = [0u8; 8];
    input[0..4].copy_from_slice(&CMD_BLOCK_READ.to_le_bytes());
    input[4..8].copy_from_slice(&(want as u32).to_le_bytes());

    let reply = io.ioctl(&input, want + 8)?;
    if reply.len() <= 8 {
        return Err("block read returned no payload".to_string());
    }
    let available = (reply.len() - 8).min(want);
    let take = length.min(available);
    Ok(reply[8..8 + take].to_vec())
}

fn chip_type(io: &mut dyn Transfer) -> Option<u8> {
    let reply = control(io, 0xC0, CTRL_VERSION, 0, 0, 3, DRIVER_PACKET).ok()?;
    let code = *reply.get(2)?;
    Some(match code {
        0..=0x17 => 0,
        0x1a => 3,
        _ => (code & 1) + 1,
    })
}

fn swap_byte(x: u8) -> u8 {
    let x = ((x >> 1) & 0x55) | ((x << 1) & 0xAA);
    let x = ((x >> 2) & 0x33) | ((x << 2) & 0xCC);
    ((x >> 4) & 0x0F) | ((x << 4) & 0xF0)
}

pub struct Ch341 {
    io: RefCell<Box<dyn Transfer + Send>>,
    index: u32,
    stream_mode: Cell<u8>,
    chip_version: Cell<u8>,
    pending: RefCell<Vec<u8>>,
}

impl std::fmt::Debug for Ch341 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ch341")
            .field("index", &self.index)
            .field("stream_mode", &self.stream_mode.get())
            .field("chip_version", &self.chip_version.get())
            .finish_non_exhaustive()
    }
}

impl Ch341 {
    pub fn open(index: u32) -> Result<Self, String> {
        let paths = enumerate_paths()?;
        let path = paths
            .get(index as usize)
            .ok_or_else(|| format!("no CH34X interface at index {index}"))?;
        Self::open_transfer(Box::new(DriverHandle::open(path)?), index)
    }

    pub fn open_transfer(io: Box<dyn Transfer + Send>, index: u32) -> Result<Self, String> {
        let device = Self {
            io: RefCell::new(io),
            index,
            stream_mode: Cell::new(0),
            chip_version: Cell::new(0),
            pending: RefCell::new(Vec::new()),
        };

        let version = {
            let mut io = device.io.borrow_mut();
            let reply = control(io.as_mut(), 0xC0, CTRL_VERSION, 0, 0, 8, DRIVER_PACKET)?;
            *reply.first().ok_or("no chip version")?
        };
        device.chip_version.set(version);
        if version == 0 {
            return Err(format!("the interface at index {index} reported no chip"));
        }

        {
            let mut input = vec![0u8; DRIVER_PACKET];
            input[0..4].copy_from_slice(&0x22u32.to_le_bytes());
            let mut io = device.io.borrow_mut();
            io.as_mut().ioctl(&input, DRIVER_PACKET)?;
        }

        device.set_timeout(TIMEOUT_MS, TIMEOUT_MS)?;
        Ok(device)
    }

    fn set_timeout(&self, write_ms: u32, read_ms: u32) -> Result<(), String> {
        let mut input = vec![0u8; DRIVER_PACKET];
        input[0..4].copy_from_slice(&CMD_TIMEOUT.to_le_bytes());
        input[4..8].copy_from_slice(&8u32.to_le_bytes());
        input[8..12].copy_from_slice(&write_ms.to_le_bytes());
        input[12..16].copy_from_slice(&read_ms.to_le_bytes());
        let mut io = self.io.borrow_mut();
        io.as_mut().ioctl(&input, DRIVER_PACKET)?;
        Ok(())
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn set_stream(&self, mode: u32) -> Result<(), String> {
        if self.chip_version.get() <= 0x1f {
            return Err("the adapter reports no usable stream parameters".to_string());
        }
        self.stream_mode.set((mode & 0x8F) as u8);
        let packet = [CMD_I2C_STREAM, I2C_STM_SET | ((mode & 0x0F) as u8), 0];
        block_write(self.io.borrow_mut().as_mut(), CMD_BLOCK_WRITE, &packet)
    }

    pub fn stream(&self, chip_select: u32, buffer: &mut [u8]) -> Result<(), String> {
        if self.chip_version.get() < CHIP_VERSION_PADDING {
            return Err("the adapter reports no usable SPI engine".to_string());
        }
        if buffer.len() > DRIVER_MAX_BLOCK {
            return Err(format!(
                "transfer of {} bytes exceeds the adapter limit",
                buffer.len()
            ));
        }

        let select = chip_select & 0x80 != 0;
        let packets = buffer.len().div_ceil(SPI_PACKET_DATA) + 1;
        let mut out: Vec<u8> =
            Vec::with_capacity(SPI_PIN_PACKET + packets * (1 + SPI_PACKET_DATA + SPI_PIN_PACKET));
        if select {
            let pin = match chip_select & 3 {
                0 => 0x36u8,
                1 => 0x35,
                2 => 0x33,
                _ => 0x27,
            };
            out.resize(SPI_PIN_PACKET, 0);
            out[0] = CMD_UIO_STREAM;
            out[1] = pin | 0x80;
            out[2] = 0x7F;
            out[3] = 0x20;
        }
        let mut written = 0u32;
        let mut done = 0usize;
        let reverse = self.stream_mode.get() & 0x80 != 0;
        while done < buffer.len() {
            out.push(CMD_SPI_STREAM);
            written += 1;
            let chunk = (buffer.len() - done).min(SPI_PACKET_DATA);
            written += chunk as u32;
            for byte in &buffer[done..done + chunk] {
                out.push(if reverse { swap_byte(*byte) } else { *byte });
            }
            done += chunk;
            if self.chip_version.get() == CHIP_VERSION_PADDING && written.is_multiple_of(0x20) {
                out.resize(out.len() + 0x20, 0);
                written += 0x20;
            }
        }

        if out.len() > DRIVER_MAX_BLOCK {
            return Err(format!(
                "a {} byte transfer needs a {} byte request, past the one block limit",
                buffer.len(),
                out.len()
            ));
        }

        let steps = buffer.len().div_ceil(SPI_PACKET_DATA) as u32;
        let reply = self.write_read_cmd(out.len() as u32, &out, SPI_PACKET_DATA as u32, steps)?;
        if reply.len() != buffer.len() {
            return Err(format!(
                "the adapter returned {} bytes for a {} byte transfer",
                reply.len(),
                buffer.len()
            ));
        }
        buffer.copy_from_slice(&reply);
        if reverse {
            for byte in buffer.iter_mut() {
                *byte = swap_byte(*byte);
            }
        }

        if select {
            block_write(
                self.io.borrow_mut().as_mut(),
                CMD_BLOCK_WRITE,
                &[CMD_UIO_STREAM, 0xB7, 0x20],
            )?;
        }
        Ok(())
    }

    fn write_read_cmd(
        &self,
        write_len: u32,
        buffer: &[u8],
        read_step: u32,
        read_times: u32,
    ) -> Result<Vec<u8>, String> {
        let total = read_step
            .checked_mul(read_times)
            .ok_or("read step overflow")? as usize;
        if total == 0 {
            return Err("a transfer with no read step is not a transfer".to_string());
        }
        let mut input = Vec::with_capacity(buffer.len() + 0x10);
        input.extend_from_slice(&CMD_WRITE_READ.to_le_bytes());
        input.extend_from_slice(&(write_len + 8).to_le_bytes());
        input.extend_from_slice(buffer);
        input.extend_from_slice(&read_step.to_le_bytes());
        input.extend_from_slice(&read_times.to_le_bytes());

        let reply = self.io.borrow_mut().as_mut().ioctl(&input, total + 8)?;
        if reply.len() <= 8 {
            return Err("write/read returned no payload".to_string());
        }
        let take = (reply.len() - 8).min(total);
        Ok(reply[8..8 + take].to_vec())
    }

    pub fn raw_write(&self, data: &[u8]) -> Result<(), String> {
        block_write(self.io.borrow_mut().as_mut(), CMD_BLOCK_WRITE, data)
    }

    pub fn raw_read(&self, out: &mut [u8]) -> Result<usize, String> {
        let got = block_read(self.io.borrow_mut().as_mut(), out.len())?;
        let take = got.len().min(out.len());
        out[..take].copy_from_slice(&got[..take]);
        Ok(take)
    }

    pub fn frame_limit(&self) -> usize {
        FRAME_LIMIT
    }

    fn flush(&self, read_len: usize, read: Option<&mut [u8]>) -> Result<(), String> {
        let mut frame = std::mem::take(&mut *self.pending.borrow_mut());
        if frame.is_empty() && read_len == 0 {
            return Ok(());
        }
        if frame.len() + read_len > self.frame_limit() {
            return Err(format!(
                "SPI frame of {} bytes exceeds the {} byte limit",
                frame.len() + read_len,
                self.frame_limit()
            ));
        }
        let write_len = frame.len();
        frame.resize(write_len + read_len, 0xFF);
        self.stream(0x80, &mut frame)?;
        if let Some(out) = read {
            let available = frame.len().saturating_sub(write_len);
            let take = out.len().min(available);
            out[..take].copy_from_slice(&frame[write_len..write_len + take]);
        }
        Ok(())
    }
}

impl ProgrammerHal for Ch341 {
    fn cs_low(&self) -> Result<(), String> {
        Ok(())
    }

    fn cs_high(&self) -> Result<(), String> {
        self.flush(0, None)
    }

    fn spi_tx(&self, data: &[u8]) -> Result<(), String> {
        self.pending.borrow_mut().extend_from_slice(data);
        Ok(())
    }

    fn spi_rx(&self, data: &mut [u8]) -> Result<(), String> {
        self.flush(data.len(), Some(data))
    }

    fn i2c_write(&self, data: &[u8]) -> Result<(), String> {
        self.raw_write(data)
    }

    fn i2c_read(&self, data: &mut [u8]) -> Result<usize, String> {
        self.raw_read(data)
    }

    fn gpio_setbits(&self, bits: u8) -> Result<(), String> {
        self.raw_write(&[CMD_UIO_STREAM, 0x80 | bits, 0x20])
    }

    fn gpio_getbits(&self) -> Result<u8, String> {
        self.raw_write(&[CMD_UIO_STREAM, 0x00, 0x20])?;
        let mut data = [0u8; 1];
        let got = self.raw_read(&mut data)?;
        if got != 1 {
            return Err(format!("GPIO read returned {got} bytes"));
        }
        Ok(data[0])
    }

    fn spi_frame_limit(&self) -> usize {
        self.frame_limit()
    }

    fn is_ch347(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Scripted {
        log: Arc<Mutex<Vec<Vec<u8>>>>,
        chip_version: u8,
        stream_reply: Vec<u8>,
    }

    impl Scripted {
        fn new() -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    log: log.clone(),
                    chip_version: 0x20,
                    stream_reply: Vec::new(),
                },
                log,
            )
        }
    }

    impl Transfer for Scripted {
        fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
            self.log.lock().unwrap().push(input.to_vec());
            if input.len() < 8 {
                return Err("request shorter than the header".to_string());
            }
            let command = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
            let payload = &input[8..];
            let header_len = u32::from_le_bytes([input[4], input[5], input[6], input[7]]) as usize;
            let body: Vec<u8> = match command {
                CMD_CONTROL => {
                    let request = payload[1];
                    let length = u16::from_le_bytes([payload[6], payload[7]]);
                    if request == CTRL_VERSION && length == 3 {
                        vec![0x00, 0x00, self.chip_version]
                    } else if request == CTRL_VERSION {
                        vec![self.chip_version, 0x00]
                    } else {
                        Vec::new()
                    }
                }
                0x22 => {
                    let mut body = vec![0u8; 11];
                    body[0] = self.chip_version;
                    body
                }
                CMD_WRITE_READ => {
                    let write_len = payload.len() - 8;
                    let data: Vec<u8> = payload[..write_len].to_vec();
                    let mut count = 0usize;
                    let mut i = 0usize;
                    while i < data.len() {
                        if data[i] == CMD_SPI_STREAM {
                            let mut n = (data.len() - i - 1).min(SPI_PACKET_DATA);
                            while n > 0 && data[i + n] == 0 && i + n + 1 == data.len() {
                                n -= 1;
                            }
                            count += n;
                            i += 1 + n;
                        } else {
                            i += 1;
                        }
                    }
                    if self.stream_reply.len() >= count {
                        self.stream_reply[..count].to_vec()
                    } else {
                        vec![0u8; count]
                    }
                }
                CMD_BLOCK_READ => vec![0x5a; header_len],
                _ => Vec::new(),
            };
            let mut out = vec![0u8; 8 + body.len()];
            out[0..4].copy_from_slice(&command.to_le_bytes());
            let declared = if command == CMD_BLOCK_WRITE {
                payload.len()
            } else {
                body.len()
            };
            out[4..8].copy_from_slice(&(declared as u32).to_le_bytes());
            out[8..].copy_from_slice(&body);
            let _ = output_len;
            Ok(out)
        }
    }

    fn device() -> (Ch341, Arc<Mutex<Vec<Vec<u8>>>>) {
        let (scripted, log) = Scripted::new();
        let opened = Ch341::open_transfer(Box::new(scripted), 0).expect("open");
        (opened, log)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn open_probes_the_interface_in_order() {
        let (opened, log) = device();
        assert_eq!(opened.index(), 0);
        let requests = log.lock().unwrap().clone();
        let got: Vec<String> = requests
            .iter()
            .map(|request| {
                let command = u32::from_le_bytes([request[0], request[1], request[2], request[3]]);
                match command {
                    CMD_CONTROL => hex(&request[8..16]),
                    CMD_TIMEOUT => hex(&request[8..16]),
                    _ => hex(&request[..8]),
                }
            })
            .collect();
        assert_eq!(
            got,
            vec![
                "c0 5f 00 00 00 00 08 00".to_string(),
                "22 00 00 00 00 00 00 00".to_string(),
                "d0 07 00 00 d0 07 00 00".to_string(),
            ],
            "open sequence"
        );
    }

    #[test]
    fn set_stream_writes_the_parameter_packet() {
        let (opened, log) = device();
        log.lock().unwrap().clear();
        opened.set_stream(0x80).expect("set stream");
        let requests = log.lock().unwrap().clone();
        assert_eq!(hex(&requests[0][..11]), "07 00 00 00 03 00 00 00 aa 60 00");
    }

    #[test]
    fn a_jedec_read_is_one_packet_after_the_pin_setup() {
        let (opened, log) = device();
        opened.set_stream(0x80).expect("set stream");
        log.lock().unwrap().clear();

        opened.cs_low().expect("cs low");
        opened.spi_tx(&[0x9F]).expect("opcode");
        let mut id = [0u8; 3];
        opened.spi_rx(&mut id).expect("read");
        opened.cs_high().expect("cs high");

        let requests = log.lock().unwrap().clone();
        let got = hex(&requests[0]);
        let expected = format!(
            "14 00 00 00 2d 00 00 00 ab b6 7f 20 {} a8 f9 ff ff ff 1f 00 00 00 01 00 00 00",
            vec!["00"; 28].join(" ")
        );
        assert_eq!(got, expected, "JEDEC read request");
        assert_eq!(hex(&requests[1][..11]), "07 00 00 00 03 00 00 00 ab b7 20");
    }

    #[test]
    fn a_long_transfer_is_padded_on_the_packet_boundary() {
        let (opened, log) = device();
        opened.set_stream(0x80).expect("set stream");
        log.lock().unwrap().clear();

        let mut frame = vec![0x11u8; 32];
        opened.stream(0x80, &mut frame).expect("transfer");

        let requests = log.lock().unwrap().clone();
        let payload = &requests[0][8..];
        assert_eq!(payload[0x00], CMD_UIO_STREAM);
        assert_eq!(payload[0x20], CMD_SPI_STREAM);
        assert_eq!(payload[0x21], swap_byte(0x11));
        assert!(
            payload[0x40..0x60].iter().all(|byte| *byte == 0),
            "the engine pads a whole packet here"
        );
        assert_eq!(payload[0x60], CMD_SPI_STREAM);
        assert_eq!(payload[0x61], swap_byte(0x11));
        assert_eq!(
            u32::from_le_bytes([payload[0x62], payload[0x63], payload[0x64], payload[0x65]]),
            0x1f,
            "the read step is one packet of data"
        );
        assert_eq!(
            u32::from_le_bytes([payload[0x66], payload[0x67], payload[0x68], payload[0x69]]),
            2,
            "two read steps for 32 bytes"
        );
    }

    #[test]
    fn the_pins_go_through_the_raw_stream() {
        let (opened, log) = device();
        opened.set_stream(0x80).expect("set stream");
        log.lock().unwrap().clear();

        opened.gpio_setbits(0x0F).expect("set bits");
        let pins = opened.gpio_getbits().expect("get bits");
        assert_eq!(pins, 0x5A, "the adapter answers the pin read");

        let requests = log.lock().unwrap().clone();
        let got: Vec<String> = requests
            .iter()
            .map(|request| {
                let command = u32::from_le_bytes([request[0], request[1], request[2], request[3]]);
                let length =
                    u32::from_le_bytes([request[4], request[5], request[6], request[7]]) as usize;
                match command {
                    CMD_BLOCK_WRITE => hex(&request[..8 + length.min(request.len() - 8)]),
                    _ => hex(&request[..8]),
                }
            })
            .collect();
        assert_eq!(
            got,
            vec![
                "07 00 00 00 03 00 00 00 ab 8f 20".to_string(),
                "07 00 00 00 03 00 00 00 ab 00 20".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
            ],
            "pin sequence"
        );
    }
    #[test]
    fn a_session_carries_at_most_508_bytes() {
        let (opened, _log) = device();
        assert_eq!(opened.spi_frame_limit(), 508);
        assert!(!opened.is_ch347());
    }

    #[test]
    fn a_whole_block_transfer_is_refused_before_the_driver_sees_it() {
        let (opened, log) = device();
        opened.set_stream(0x80).expect("set stream");
        log.lock().unwrap().clear();

        let mut frame = vec![0x11u8; 4092];
        let error = opened.stream(0x80, &mut frame).expect_err("refused");
        assert!(
            error.contains("past the one block limit"),
            "the error names the reason: {error}"
        );
        assert!(log.lock().unwrap().is_empty(), "no request was sent");

        let mut ok = vec![0x11u8; 508];
        opened.stream(0x80, &mut ok).expect("508 bytes fit");
    }
}
