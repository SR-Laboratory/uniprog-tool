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
const HID_INTERFACE: windows::core::GUID =
    windows::core::GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);

const DRIVER_IOCTL: u32 = 0x0022_3CD0;
const DRIVER_PACKET: usize = 0x208;
const DRIVER_MAX_BLOCK: usize = 0x1000;
const DRIVER_MIN_READ: usize = 0x20;

const CMD_CONTROL: u32 = 4;
const CMD_CONFIG_DESCRIPTOR: u32 = 2;
const CMD_BLOCK_READ: u32 = 6;
const CMD_BLOCK_WRITE: u32 = 7;
const CMD_TIMEOUT: u32 = 9;
const CMD_DEVICE_INFO: u32 = 0x22;

const CTRL_VERSION: u8 = 0x5F;
const CTRL_DESCRIPTOR: u8 = 0x06;

const ADAPTER_INFO: u8 = 0xCA;
const ADAPTER_CONFIG_WRITE: u8 = 0xC0;
const ADAPTER_CHIP_SELECT: u8 = 0xC1;
const ADAPTER_TRANSFER: u8 = 0xC2;
const ADAPTER_READ: u8 = 0xC3;
const ADAPTER_WRITE: u8 = 0xC4;
const ADAPTER_CLOCK_GROUP: u8 = 0xE1;

const INFO_FUNCTION_BYTE: u8 = 0;
const INFO_CONFIG: u8 = 1;
const INFO_CLOCK_GROUP: u8 = 2;

const ADAPTER_CONFIG_LEN: usize = 0x1A;
const ADAPTER_CONFIG_REPLY: usize = 0x1D;
const ADAPTER_ECHO_LEN: usize = 4;
const ADAPTER_CLOCK_REPLY: usize = 9;
const ADAPTER_FUNCTION_REPLY: usize = 7;

const VENDOR_CLASS_PATHS: [&str; 4] = [
    "PID_55DB&MI_02",
    "PID_55DD&MI_02",
    "PID_55DE&MI_04",
    "PID_55E7&MI_02",
];
const HID_CLASS_PATHS: [&str; 2] = ["PID_55DC&MI_01", "PID_55E5&MI_01"];

const CHIP_CH341: u8 = 0;
const CHIP_CH347T: u8 = 1;
const CHIP_CH347F: u8 = 2;
const CHIP_CH339W: u8 = 3;

const FUNC_CH347F: u8 = 3;

const MIN_DEVICE_VERSION: u8 = 0x23;

const CLOCK_BASE: [i32; 0x20] = [
    60_000_000, 48_000_000, 36_000_000, 30_000_000, 28_000_000, 24_000_000, 18_000_000, 15_000_000,
    14_000_000, 12_000_000, 9_000_000, 7_500_000, 7_000_000, 6_000_000, 4_500_000, 3_750_000,
    3_500_000, 3_000_000, 2_250_000, 1_875_000, 1_750_000, 1_500_000, 1_125_000, 937_500, 875_000,
    750_000, 562_500, 468_750, 437_500, 375_000, 281_250, 218_750,
];

const CLOCK_DIV: [i32; 0x28] = [
    28_000_000, 14_000_000, 7_000_000, 3_500_000, 1_750_000, 875_000, 437_500, 218_750, 72_000_000,
    36_000_000, 18_000_000, 9_000_000, 4_500_000, 2_250_000, 1_125_000, 562_500, 48_000_000,
    24_000_000, 12_000_000, 6_000_000, 3_000_000, 1_500_000, 750_000, 375_000, 60_000_000,
    30_000_000, 15_000_000, 7_500_000, 3_750_000, 1_875_000, 937_500, 468_750, 60_000_000,
    30_000_000, 15_000_000, 7_500_000, 3_750_000, 1_875_000, 937_500, 468_750,
];

const CLOCK_FAST: [i32; 8] = [
    60_000_000, 30_000_000, 15_000_000, 7_500_000, 3_750_000, 1_875_000, 937_500, 468_750,
];

const CLOCK_MIN: u32 = 218_750;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpiCfg {
    pub mode: u8,
    pub clock: u8,
    pub byte_order: u8,
    pub interval: u16,
    pub out_default: u8,
    pub chip_select: u32,
    pub cs1_polarity: u8,
    pub cs2_polarity: u8,
    pub auto_cs: u16,
    pub active_delay: u16,
    pub deactive_delay: u32,
}

pub trait Transfer {
    fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String>;
}

pub trait Link {
    fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String>;
    fn send(&mut self, packet: &[u8]) -> Result<(), String>;
    fn recv(&mut self, want: usize) -> Result<Vec<u8>, String>;
}

pub struct VendorLink {
    io: Box<dyn Transfer + Send>,
}

impl VendorLink {
    pub fn new(io: Box<dyn Transfer + Send>) -> Self {
        Self { io }
    }
}

impl Link for VendorLink {
    fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
        self.io.ioctl(input, output_len)
    }

    fn send(&mut self, packet: &[u8]) -> Result<(), String> {
        let mut input = Vec::with_capacity(8 + packet.len());
        input.extend_from_slice(&CMD_BLOCK_WRITE.to_le_bytes());
        input.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        input.extend_from_slice(packet);
        self.io.ioctl(&input, 8).map(|_| ())
    }

    fn recv(&mut self, want: usize) -> Result<Vec<u8>, String> {
        let length = want.max(DRIVER_MIN_READ);
        let mut input = [0u8; 8];
        input[0..4].copy_from_slice(&CMD_BLOCK_READ.to_le_bytes());
        input[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        let reply = self.io.ioctl(&input, length + 8)?;
        if reply.len() <= 8 {
            return Err("block read returned no payload".to_string());
        }
        let available = (reply.len() - 8).min(length);
        let take = want.min(available);
        Ok(reply[8..8 + take].to_vec())
    }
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

pub struct Ch347 {
    link: RefCell<Box<dyn Link + Send>>,
    index: u32,
    chunk: Cell<usize>,
    func_type: Cell<u8>,
    ext_mode: Cell<bool>,
    fw_version: Cell<u8>,
    cfg: Cell<SpiCfg>,
    clock_group: Cell<u32>,
    data_bits: Cell<u8>,
    frequency: Cell<Option<u32>>,
    pending: RefCell<Vec<u8>>,
}

impl std::fmt::Debug for Ch347 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ch347")
            .field("index", &self.index)
            .field("chunk", &self.chunk.get())
            .field("func_type", &self.func_type.get())
            .field("ext_mode", &self.ext_mode.get())
            .finish_non_exhaustive()
    }
}

pub fn enumerate_paths() -> Result<Vec<(String, bool)>, String> {
    let mut paths = Vec::new();
    for (interface, filter, hid) in [
        (&PARALLEL_INTERFACE, &VENDOR_CLASS_PATHS[..], false),
        (&HID_INTERFACE, &HID_CLASS_PATHS[..], true),
    ] {
        for path in interface_paths(interface)? {
            let upper = path.to_uppercase();
            if filter.iter().any(|needle| upper.contains(needle)) {
                paths.push((path, hid));
            }
        }
    }
    Ok(paths)
}

fn open_interface(path: &str, hid: bool) -> Result<Box<dyn Link + Send>, String> {
    if hid {
        Ok(Box::new(HidLink::open(path)?))
    } else {
        Ok(Box::new(VendorLink::new(Box::new(DriverHandle::open(
            path,
        )?))))
    }
}

fn interface_paths(interface: &windows::core::GUID) -> Result<Vec<String>, String> {
    let mut paths = Vec::new();
    // SAFETY: every enumeration call receives the sizes and buffers it
    // requires, and the detail buffer is as large as reported.
    unsafe {
        let flags = DIGCF_PRESENT | DIGCF_DEVICEINTERFACE;
        let info = SetupDiGetClassDevsW(Some(interface), PCWSTR::null(), None, flags)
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
            if SetupDiEnumDeviceInterfaces(info, None, interface, index, &mut data).is_err() {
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
    for (index, (path, hid)) in enumerate_paths()?.iter().enumerate() {
        let Ok(mut link) = open_interface(path, *hid) else {
            continue;
        };
        match identification::chip_type(link.as_mut()) {
            Some(CHIP_CH347T) => found.push((index as u32, ChipKind::Ch347T)),
            Some(CHIP_CH347F) => found.push((index as u32, ChipKind::Ch347F)),
            _ => {}
        }
    }
    Ok(found)
}

mod identification {
    use super::*;

    pub(super) fn control(
        io: &mut dyn Link,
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

    pub(super) fn config_descriptor(io: &mut dyn Link, length: usize) -> Result<Vec<u8>, String> {
        let mut input = [0u8; 8];
        input[0..4].copy_from_slice(&CMD_CONFIG_DESCRIPTOR.to_le_bytes());
        input[4..8].copy_from_slice(&(length as u32).to_le_bytes());
        let reply = io.ioctl(&input, length + 8)?;
        if reply.len() <= 8 {
            return Err("configuration descriptor request returned no payload".to_string());
        }
        Ok(reply[8..].to_vec())
    }

    #[allow(dead_code)]
    pub(super) fn block_read(io: &mut dyn Link, length: usize) -> Result<Vec<u8>, String> {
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
        if reply.len() < 8 {
            return Err("block read returned no header".to_string());
        }
        let available = reply.len().saturating_sub(8).min(want);
        let take = length.min(available);
        Ok(reply[8..8 + take].to_vec())
    }

    pub(super) fn chip_type(io: &mut dyn Link) -> Option<u8> {
        let reply = control(io, 0xC0, CTRL_VERSION, 0, 0, 3, DRIVER_PACKET).ok()?;
        let code = *reply.get(2)?;
        Some(match code {
            0..=0x17 => CHIP_CH341,
            0x1a => CHIP_CH339W,
            _ => (code & 1) + 1,
        })
    }
}

const HID_REPORT_LEN: usize = 65;

pub fn hid_reports(packet: &[u8], report: usize) -> Vec<Vec<u8>> {
    let mut reports = Vec::new();
    if report <= 3 {
        return reports;
    }
    let per_report = report - 3;
    let mut offset = 0usize;
    if packet.is_empty() {
        reports.push(vec![0u8; report]);
        return reports;
    }
    while offset < packet.len() {
        let want = per_report.min(packet.len() - offset);
        let mut report_bytes = vec![0u8; report];
        report_bytes[0] = 0;
        report_bytes[1] = want as u8;
        report_bytes[2] = (want >> 8) as u8;
        report_bytes[3..3 + want].copy_from_slice(&packet[offset..offset + want]);
        reports.push(report_bytes);
        offset += want;
    }
    reports
}

pub fn hid_payload(report: &[u8]) -> Result<&[u8], String> {
    if report.len() < 3 {
        return Err("report shorter than its header".to_string());
    }
    let length = usize::from(report[1]) | (usize::from(report[2]) << 8);
    if length > report.len() - 3 {
        return Err(format!(
            "report announces {length} bytes but carries {}",
            report.len() - 3
        ));
    }
    Ok(&report[3..3 + length])
}

pub struct HidLink {
    handle: HANDLE,
    report: usize,
}

// SAFETY: the handle is owned by this value and only used behind its own
// borrow, so sending it moves the ownership rather than sharing it.
unsafe impl Send for HidLink {}

impl HidLink {
    pub fn open(path: &str) -> Result<Self, String> {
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
        Ok(Self {
            handle,
            report: HID_REPORT_LEN,
        })
    }
}

impl Drop for HidLink {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and this value owns it, so it
        // is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Link for HidLink {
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

    fn send(&mut self, packet: &[u8]) -> Result<(), String> {
        for report in hid_reports(packet, self.report) {
            let mut written = 0u32;
            // SAFETY: the report buffer stays live for the call, its length is the
            // buffer length, and the handle is owned by this value.
            let ok = unsafe {
                windows::Win32::Storage::FileSystem::WriteFile(
                    self.handle,
                    Some(report.as_slice()),
                    Some(&mut written),
                    None,
                )
            };
            if ok.is_err() {
                return Err(format!(
                    "WriteFile failed: {}",
                    windows::core::Error::from_win32()
                ));
            }
        }
        Ok(())
    }

    fn recv(&mut self, want: usize) -> Result<Vec<u8>, String> {
        let mut collected = Vec::with_capacity(want);
        let mut first = true;
        while first || collected.len() < want {
            first = false;
            let mut report = vec![0u8; self.report];
            let mut got = 0u32;
            // SAFETY: the report buffer stays live for the call, its length is the
            // buffer length, and the handle is owned by this value.
            let ok = unsafe {
                windows::Win32::Storage::FileSystem::ReadFile(
                    self.handle,
                    Some(report.as_mut_slice()),
                    Some(&mut got),
                    None,
                )
            };
            if ok.is_err() {
                return Err(format!(
                    "ReadFile failed: {}",
                    windows::core::Error::from_win32()
                ));
            }
            let take = (got as usize).min(report.len());
            report.truncate(take);
            let payload = hid_payload(&report)?.to_vec();
            if payload.is_empty() {
                break;
            }
            collected.extend_from_slice(&payload);
        }
        collected.truncate(want);
        Ok(collected)
    }
}

impl Ch347 {
    pub fn open(index: u32) -> Result<Self, String> {
        let paths = enumerate_paths()?;
        let (path, hid) = paths
            .get(index as usize)
            .ok_or_else(|| format!("no CH347 part at index {index}"))?;
        Self::open_link(open_interface(path, *hid)?, index)
    }

    pub fn open_transfer(io: Box<dyn Transfer + Send>, index: u32) -> Result<Self, String> {
        Self::open_link(Box::new(VendorLink::new(io)), index)
    }

    pub fn open_link(link: Box<dyn Link + Send>, index: u32) -> Result<Self, String> {
        let device = Self {
            link: RefCell::new(link),
            index,
            chunk: Cell::new(0x3b),
            func_type: Cell::new(0),
            ext_mode: Cell::new(false),
            fw_version: Cell::new(0),
            cfg: Cell::new(SpiCfg::default()),
            clock_group: Cell::new(0),
            data_bits: Cell::new(0),
            frequency: Cell::new(None),
            pending: RefCell::new(Vec::new()),
        };

        let chunk = device.describe()?;
        if chunk == 0 {
            return Err("configuration descriptor names no bulk endpoint".to_string());
        }
        device.chunk.set(chunk);

        let kind = {
            let mut link = device.link.borrow_mut();
            identification::chip_type(link.as_mut())
        };
        if !matches!(kind, Some(CHIP_CH347T) | Some(CHIP_CH347F)) {
            return Err(format!(
                "the interface at index {index} is not a CH347 part"
            ));
        }

        let info = device.device_info()?;
        if info.version < MIN_DEVICE_VERSION || info.func_type == 0 {
            return Err(format!(
                "device version {} / function {} is not a usable interface",
                info.version, info.func_type
            ));
        }
        device.func_type.set(info.func_type);

        let function = device.function_byte()?;
        device.fw_version.set(function);
        device.ext_mode.set(if info.func_type == 1 {
            function > 2
        } else {
            true
        });

        device.set_timeout(500, 500)?;
        Ok(device)
    }

    fn describe(&self) -> Result<usize, String> {
        {
            let mut link = self.link.borrow_mut();
            let _ = identification::control(
                link.as_mut(),
                0x80,
                CTRL_DESCRIPTOR,
                0x0100,
                0,
                0x100,
                0x100 + 8,
            )?;
        }

        let config = {
            let mut link = self.link.borrow_mut();
            identification::config_descriptor(link.as_mut(), 0x100)?
        };
        let mut in_packet = 0u16;
        let mut out_packet = 0u16;
        let mut offset = 0usize;
        while offset + 2 <= config.len() {
            let length = config[offset] as usize;
            if length == 0 || offset + length > config.len() {
                break;
            }
            if config[offset + 1] == 5 && length >= 7 {
                let endpoint = config[offset + 2];
                let attributes = config[offset + 3] & 0x03;
                let packet = u16::from_le_bytes([config[offset + 4], config[offset + 5]]);
                if attributes == 2 {
                    if endpoint & 0x80 != 0 {
                        in_packet = packet;
                    } else {
                        out_packet = packet;
                    }
                }
            }
            offset += length;
        }
        if in_packet == 0 && out_packet == 0 {
            return Ok(0);
        }
        Ok(if in_packet.max(out_packet) == 0x200 {
            0x1fb
        } else {
            0x3b
        })
    }

    fn device_info(&self) -> Result<DeviceInfo, String> {
        let mut input = vec![0u8; DRIVER_PACKET];
        input[0..4].copy_from_slice(&CMD_DEVICE_INFO.to_le_bytes());
        let reply = {
            let mut link = self.link.borrow_mut();
            link.as_mut().ioctl(&input, DRIVER_PACKET)?
        };
        if reply.len() <= 8 {
            return Err("device information request returned no payload".to_string());
        }
        let payload = &reply[8..];
        if payload.len() < 7 {
            return Err("device information reply is too short".to_string());
        }
        let mut func_type = payload[6];
        if func_type == 1 {
            let mut link = self.link.borrow_mut();
            func_type = identification::chip_type(link.as_mut()).unwrap_or(0);
        }
        Ok(DeviceInfo {
            version: payload[0],
            func_type,
        })
    }

    fn function_byte(&self) -> Result<u8, String> {
        let reply = self.info_rd(INFO_FUNCTION_BYTE, ADAPTER_FUNCTION_REPLY)?;
        if reply.len() < ADAPTER_FUNCTION_REPLY {
            return Err(format!(
                "function byte reply was {} bytes, expected {}",
                reply.len(),
                ADAPTER_FUNCTION_REPLY
            ));
        }
        Ok(reply[4])
    }

    fn info_rd(&self, sub: u8, want: usize) -> Result<Vec<u8>, String> {
        self.send(&[ADAPTER_INFO, 1, 0, sub])?;
        self.receive(want)
    }

    fn send(&self, packet: &[u8]) -> Result<(), String> {
        self.link.borrow_mut().send(packet)
    }

    fn receive(&self, want: usize) -> Result<Vec<u8>, String> {
        self.link.borrow_mut().recv(want)
    }

    fn exchange(&self, packet: &[u8], reply_len: usize) -> Result<Vec<u8>, String> {
        self.send(packet)?;
        self.receive(reply_len)
    }

    fn set_timeout(&self, write_ms: u32, read_ms: u32) -> Result<(), String> {
        let mut input = vec![0u8; DRIVER_PACKET];
        input[0..4].copy_from_slice(&CMD_TIMEOUT.to_le_bytes());
        input[4..8].copy_from_slice(&8u32.to_le_bytes());
        input[8..12].copy_from_slice(&write_ms.to_le_bytes());
        input[12..16].copy_from_slice(&read_ms.to_le_bytes());
        let mut link = self.link.borrow_mut();
        link.as_mut().ioctl(&input, DRIVER_PACKET)?;
        Ok(())
    }

    pub fn chunk(&self) -> usize {
        self.chunk.get()
    }

    pub fn function_type(&self) -> u8 {
        self.func_type.get()
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn set_frequency(&self, hertz: u32) -> Result<(), String> {
        if hertz == 0 || !(CLOCK_MIN..=60_000_000).contains(&hertz) {
            return Err(format!("frequency {hertz} is outside the adapter range"));
        }
        self.frequency.set(Some(hertz));
        Ok(())
    }

    pub fn set_data_bits(&self, bits: u8) {
        self.data_bits.set(if self.func_type.get() == FUNC_CH347F {
            0
        } else {
            bits
        });
    }

    pub fn spi_init(&self, cfg: &mut SpiCfg) -> Result<(), String> {
        let current = self.info_rd(INFO_CONFIG, ADAPTER_CONFIG_REPLY)?;
        if current.len() < ADAPTER_CONFIG_REPLY {
            return Err(format!(
                "configuration reply was {} bytes, expected {}",
                current.len(),
                ADAPTER_CONFIG_REPLY
            ));
        }
        let mut block = [0u8; ADAPTER_CONFIG_LEN];
        block.copy_from_slice(&current[3..3 + ADAPTER_CONFIG_LEN]);

        if self.func_type.get() == FUNC_CH347F || cfg.chip_select & 1 != 0 {
            cfg.chip_select = 0x0000_8000;
        } else {
            cfg.chip_select = 0x0000_0080;
        }

        self.pack_config(cfg, &mut block)?;

        if self.ext_mode.get() {
            let group = self.clock_group.get();
            self.set_clock_group(group)?;
        }

        let mut packet = Vec::with_capacity(3 + ADAPTER_CONFIG_LEN);
        packet.push(ADAPTER_CONFIG_WRITE);
        packet.push(ADAPTER_CONFIG_LEN as u8);
        packet.push(0);
        packet.extend_from_slice(&block);
        let reply = self.exchange(&packet, ADAPTER_ECHO_LEN)?;
        if reply.len() < ADAPTER_ECHO_LEN || reply[0] != ADAPTER_CONFIG_WRITE || reply[3] != 0 {
            return Err("configuration write was refused".to_string());
        }

        self.cfg.set(*cfg);
        Ok(())
    }

    fn pack_config(
        &self,
        cfg: &mut SpiCfg,
        block: &mut [u8; ADAPTER_CONFIG_LEN],
    ) -> Result<(), String> {
        if cfg.mode > 3 {
            return Err(format!("SPI mode {} is not supported", cfg.mode));
        }
        let frequency = self.frequency.get();
        if let Some(hertz) = frequency {
            if !(CLOCK_MIN..=60_000_000).contains(&hertz) {
                return Err(format!("frequency {hertz} cannot be encoded"));
            }
        }

        cfg.byte_order &= 1;
        let order = if cfg.byte_order != 0 { 0u16 } else { 0x0080u16 };
        block[0x0E..0x10].copy_from_slice(&order.to_le_bytes());

        let (mode06, mode08) = match cfg.mode {
            0 => (0u16, 0u16),
            1 => (0u16, 1u16),
            2 => (2u16, 0u16),
            _ => (2u16, 1u16),
        };
        block[0x08..0x0A].copy_from_slice(&mode08.to_le_bytes());
        block[0x06..0x08].copy_from_slice(&mode06.to_le_bytes());
        let width = if self.data_bits.get() != 0 {
            0x0800u16
        } else {
            0u16
        };
        block[0x04..0x06].copy_from_slice(&width.to_le_bytes());

        let group = match frequency {
            None => 4,
            Some(hertz) if !self.ext_mode.get() => {
                let mut value = None;
                for candidate in CLOCK_FAST {
                    if candidate <= hertz as i32 {
                        value = Some(candidate);
                        break;
                    }
                }
                let Some(value) = value else {
                    return Err(format!("frequency {hertz} cannot be encoded"));
                };
                cfg.clock = clock_bits(value / CLOCK_FAST[7]);
                0
            }
            Some(hertz) => {
                let mut want = None;
                for candidate in CLOCK_BASE {
                    if candidate <= hertz as i32 {
                        want = Some(candidate);
                        break;
                    }
                }
                let Some(want) = want else {
                    return Err(format!("frequency {hertz} cannot be encoded"));
                };
                let mut k = 0usize;
                while k < 0x20 && CLOCK_DIV[k] != want {
                    k += 1;
                }
                let quotient = CLOCK_DIV[k];
                let mut group = k / 8 + 1;
                let divisor = CLOCK_DIV[group * 8 - 1];
                if group == 2 {
                    group = 5;
                }
                cfg.clock = clock_bits(quotient / divisor);
                group as u32
            }
        };
        self.clock_group.set(group);

        let clock_field = u16::from(cfg.clock) << 3;
        block[0x0C..0x0E].copy_from_slice(&clock_field.to_le_bytes());
        block[0x14] = cfg.out_default;
        block[0x12..0x14].copy_from_slice(&cfg.interval.to_le_bytes());
        if cfg.cs1_polarity == 0 {
            block[0x15] &= 0x7F;
        } else {
            block[0x15] |= 0x80;
        }
        if cfg.cs2_polarity == 0 {
            block[0x15] &= 0xBF;
        } else {
            block[0x15] |= 0x40;
        }
        Ok(())
    }

    fn set_clock_group(&self, group: u32) -> Result<(), String> {
        let current = self.info_rd(INFO_CLOCK_GROUP, ADAPTER_CLOCK_REPLY)?;
        if current.len() < ADAPTER_CLOCK_REPLY {
            return Err(format!(
                "clock group reply was {} bytes, expected {}",
                current.len(),
                ADAPTER_CLOCK_REPLY
            ));
        }
        if u32::from(current[5]) == group {
            return Ok(());
        }
        let packet = [ADAPTER_CLOCK_GROUP, 1, 0, group as u8];
        let reply = self.exchange(&packet, ADAPTER_ECHO_LEN)?;
        if reply.len() < ADAPTER_ECHO_LEN {
            return Err("clock group write was refused".to_string());
        }
        Ok(())
    }

    pub fn change_cs(&self, level: u8) -> Result<(), String> {
        let cfg = self.cfg.get();
        let wide = cfg.chip_select & 0x8000 != 0;
        let (enable, select, auto_cs, active, deactive) = if wide {
            (
                0x0100u16,
                u16::from(level) << 8,
                u32::from(cfg.auto_cs as u8) << 8,
                u32::from(cfg.active_delay) << 16,
                cfg.deactive_delay << 16,
            )
        } else {
            (
                1u16,
                u16::from(level),
                u32::from(cfg.auto_cs),
                u32::from(cfg.active_delay),
                cfg.deactive_delay,
            )
        };
        self.set_chip_select(enable, select, auto_cs, active, deactive)
    }

    pub fn set_chip_select(
        &self,
        enable: u16,
        select: u16,
        auto_cs: u32,
        active: u32,
        deactive: u32,
    ) -> Result<(), String> {
        if enable & 0x0101 == 0 {
            return Ok(());
        }
        let mut packet = [0u8; 13];
        packet[0] = ADAPTER_CHIP_SELECT;
        packet[1] = 0x0A;
        packet[2] = 0;
        packet[3] = flag_bits(
            enable & 0x00FF != 0,
            select & 0x0001 != 0,
            auto_cs & 0x00FF != 0,
        );
        packet[4] = active as u8;
        packet[5] = (active >> 8) as u8;
        packet[6] = deactive as u8;
        packet[7] = (deactive >> 8) as u8;
        packet[8] = flag_bits(
            enable & 0xFF00 != 0,
            select & 0x0100 != 0,
            auto_cs & 0xFF00 != 0,
        );
        packet[9] = (active >> 16) as u8;
        packet[10] = (active >> 24) as u8;
        packet[11] = (deactive >> 16) as u8;
        packet[12] = (deactive >> 24) as u8;
        self.send(&packet)?;

        if enable & 0x0001 != 0 {
            let mut cfg = self.cfg.get();
            cfg.chip_select = 0x0000_0080;
            self.cfg.set(cfg);
        } else if enable & 0x0100 != 0 {
            let mut cfg = self.cfg.get();
            cfg.chip_select = 0x0000_8000;
            self.cfg.set(cfg);
        }
        Ok(())
    }

    pub fn write_read(&self, chip_select: u32, buffer: &mut [u8]) -> Result<(), String> {
        if self.data_bits.get() != 0 && !buffer.len().is_multiple_of(2) {
            return Err("an odd length does not fit the 16 bit data width".to_string());
        }
        if buffer.len() > DRIVER_MAX_BLOCK {
            return Err(format!(
                "transfer of {} bytes exceeds the adapter limit",
                buffer.len()
            ));
        }

        let func = self.func_type.get();
        let firmware = self.fw_version.get();
        let mode = self.cfg.get().mode;

        let chunked = !self.ext_mode.get()
            || (func != 1 || firmware < 4)
                && (func != 2 || firmware == 0)
                && mode != 0
                && mode != 2;

        if chunked {
            let select = chip_select & 0x80 != 0;
            let chunk = self.chunk.get();
            let mut offset = 0usize;
            let mut packet = Vec::with_capacity(3 + chunk);
            while offset < buffer.len() {
                let want = chunk.min(buffer.len() - offset);
                if select {
                    self.change_cs((chip_select & 0xFF) as u8)?;
                }
                packet.clear();
                packet.push(ADAPTER_TRANSFER);
                packet.push(want as u8);
                packet.push((want >> 8) as u8);
                packet.extend_from_slice(&buffer[offset..offset + want]);

                let total = packet.len();
                let reply = self.exchange(&packet, total)?;
                if reply.len() < total || reply[0] != ADAPTER_TRANSFER {
                    return Err("transfer was refused".to_string());
                }
                let got = usize::from(reply[1]) | (usize::from(reply[2]) << 8);
                let take = got.min(want);
                buffer[offset..offset + take].copy_from_slice(&reply[3..3 + take]);
                offset += want;
            }
        } else if !buffer.is_empty() {
            let mut packet = Vec::with_capacity(4 + buffer.len());
            packet.push(ADAPTER_TRANSFER);
            packet.push(buffer.len() as u8);
            let mut high = (buffer.len() >> 8) as u8;
            if chip_select & 0x80 != 0 {
                high |= if self.cfg.get().chip_select & 0x8000 != 0 {
                    0x30
                } else {
                    0xC0
                };
            }
            packet.push(high);
            let header = if self.data_bits.get() != 0 {
                packet.push(0);
                4
            } else {
                3
            };
            packet.extend_from_slice(buffer);
            let total = header + buffer.len();
            let reply = self.exchange(&packet, total)?;
            if reply.len() < total || reply[0] != ADAPTER_TRANSFER {
                return Err("transfer was refused".to_string());
            }
            let got = usize::from(reply[1]) | (usize::from(reply[2]) << 8);
            let take = got.min(buffer.len());
            buffer[..take].copy_from_slice(&reply[3..3 + take]);
        }

        let release = !self.ext_mode.get()
            || (func != 1 || firmware < 5)
                && (func != 2 || firmware == 0)
                && mode != 0
                && mode != 2;
        if release && chip_select & 0x80 != 0 {
            self.change_cs((chip_select >> 7) as u8)?;
        }
        Ok(())
    }

    pub fn read(&self, chip_select: u32, prefix: &[u8], out: &mut [u8]) -> Result<usize, String> {
        let select = chip_select & 0x80 != 0;
        if select {
            self.change_cs((chip_select & 0xFF) as u8)?;
        }

        if !prefix.is_empty() {
            let mut packet = Vec::with_capacity(3 + prefix.len());
            packet.push(ADAPTER_TRANSFER);
            packet.push(prefix.len() as u8);
            packet.push((prefix.len() >> 8) as u8);
            packet.extend_from_slice(prefix);
            let total = packet.len();
            let reply = self.exchange(&packet, total)?;
            if reply.len() < total || reply[0] != ADAPTER_TRANSFER {
                return Err("read prefix was refused".to_string());
            }
        }

        if out.is_empty() {
            if select {
                self.change_cs((chip_select >> 7) as u8)?;
            }
            return Ok(0);
        }

        let mut request = [0u8; 7];
        request[0] = ADAPTER_READ;
        request[1] = 4;
        request[2] = 0;
        request[3..7].copy_from_slice(&(out.len() as u32).to_le_bytes());
        self.send(&request)?;

        let chunk = self.chunk.get();
        let packets = out.len().div_ceil(chunk);
        let mut total = 0usize;
        for _ in 0..packets {
            let reply = self.receive(chunk + 5)?;
            if reply.len() < 3 || reply[0] != ADAPTER_READ {
                break;
            }
            let got = usize::from(reply[1]) | (usize::from(reply[2]) << 8);
            let room = out.len() - total;
            let take = got.min(room).min(reply.len() - 3);
            out[total..total + take].copy_from_slice(&reply[3..3 + take]);
            total += take;
        }

        if select {
            self.change_cs((chip_select >> 7) as u8)?;
        }
        Ok(total)
    }

    pub fn write(&self, chip_select: u32, step: usize, data: &[u8]) -> Result<(), String> {
        if step == 0 || step > DRIVER_MAX_BLOCK {
            return Err(format!("write step {step} is outside the adapter range"));
        }
        if chip_select & 0x80 != 0 {
            self.change_cs((chip_select & 0xFF) as u8)?;
        }

        let mut offset = 0usize;
        let mut packet = Vec::with_capacity(3 + step);
        while offset < data.len() {
            let want = step.min(data.len() - offset);
            packet.clear();
            packet.push(ADAPTER_WRITE);
            packet.push(want as u8);
            packet.push((want >> 8) as u8);
            packet.extend_from_slice(&data[offset..offset + want]);
            self.exchange(&packet, 0x40)?;
            offset += want;
        }

        if chip_select & 0x80 != 0 {
            self.change_cs((chip_select >> 7) as u8)?;
        }
        Ok(())
    }

    pub fn raw_write(&self, data: &[u8]) -> Result<(), String> {
        self.send(data)
    }

    pub fn raw_read(&self, out: &mut [u8]) -> Result<usize, String> {
        let got = self.receive(out.len())?;
        let take = got.len().min(out.len());
        out[..take].copy_from_slice(&got[..take]);
        Ok(take)
    }

    pub fn frame_limit(&self) -> usize {
        DRIVER_MAX_BLOCK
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
        self.write_read(0x80, &mut frame)?;
        if let Some(out) = read {
            let available = frame.len().saturating_sub(write_len);
            let take = out.len().min(available);
            out[..take].copy_from_slice(&frame[write_len..write_len + take]);
        }
        Ok(())
    }
}

impl ProgrammerHal for Ch347 {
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

    fn gpio_setbits(&self, _bits: u8) -> Result<(), String> {
        Err("the CH347F interface has no Microwire GPIO".into())
    }

    fn gpio_getbits(&self) -> Result<u8, String> {
        Err("the CH347F interface has no Microwire GPIO".into())
    }

    fn spi_frame_limit(&self) -> usize {
        self.frame_limit()
    }

    fn is_ch347(&self) -> bool {
        true
    }
}

fn clock_bits(quotient: i32) -> u8 {
    let mut bits = 7u8;
    let mut level = (quotient as u8) >> 1;
    if level != 0 {
        while level != 0 {
            bits = bits.saturating_sub(1);
            level >>= 1;
        }
    }
    bits
}

fn flag_bits(enable: bool, select: bool, auto_cs: bool) -> u8 {
    let mut value = 0u8;
    if enable {
        value |= 0x80;
    }
    if select {
        value |= 0x40;
    }
    if auto_cs {
        value |= 0x20;
    }
    value
}

struct DeviceInfo {
    version: u8,
    func_type: u8,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct Scripted {
        log: Arc<Mutex<Vec<Vec<u8>>>>,
        last: Vec<u8>,
        block: [u8; ADAPTER_CONFIG_LEN],
        clock_group: u8,
        function: u8,
        chip: u8,
    }

    impl Scripted {
        fn new(chip: u8, function: u8) -> (Self, Arc<Mutex<Vec<Vec<u8>>>>) {
            let log = Arc::new(Mutex::new(Vec::new()));
            let mut block = [0xAAu8; ADAPTER_CONFIG_LEN];
            block[0] = 0x5A;
            block[0x10] = 0x11;
            let device = Self {
                log: log.clone(),
                chip,
                last: Vec::new(),
                block,
                clock_group: 3,
                function,
            };
            (device, log)
        }

        fn config_descriptor() -> Vec<u8> {
            let mut descriptor = vec![
                0x09, 0x02, 0x27, 0x00, 0x01, 0x01, 0x00, 0x80, 0x32, 0x09, 0x04, 0x04, 0x00, 0x03,
                0xff, 0x00, 0x00, 0x00, 0x07, 0x05, 0x86, 0x02, 0x00, 0x02, 0x00, 0x07, 0x05, 0x06,
                0x02, 0x00, 0x02, 0x00,
            ];
            descriptor.extend_from_slice(&[0x07, 0x05, 0x87, 0x03, 0x08, 0x00, 0x01]);
            descriptor
        }

        fn reply(&mut self, command: u32, payload: &[u8], want: usize) -> Vec<u8> {
            let (body, declared) = match command {
                4 => {
                    let request = payload[1];
                    let length = u16::from_le_bytes([payload[6], payload[7]]);
                    let body: Vec<u8> = if request == CTRL_VERSION && length == 3 {
                        vec![0x00, 0x00, self.chip]
                    } else if request == CTRL_VERSION {
                        vec![self.chip, 0x00]
                    } else if request == CTRL_DESCRIPTOR {
                        let mut device = vec![0x12, 0x01, 0x00, 0x02, 0xff, 0xff, 0xff, 0x40];
                        device.resize(18, 0);
                        device
                    } else {
                        Vec::new()
                    };
                    let length = body.len();
                    (body, length)
                }
                2 => {
                    let body = Self::config_descriptor();
                    let length = body.len();
                    (body, length)
                }
                CMD_DEVICE_INFO => {
                    let mut body = vec![0u8; 11];
                    body[0] = 0x23;
                    body[6] = self.function;
                    let length = body.len();
                    (body, length)
                }
                CMD_BLOCK_WRITE => {
                    self.last = payload.to_vec();
                    (Vec::new(), payload.len())
                }
                CMD_BLOCK_READ => {
                    let body = self.answer();
                    let take = body.len().min(want.saturating_sub(8));
                    (body[..take].to_vec(), take)
                }
                _ => (Vec::new(), 0),
            };

            let mut out = vec![0u8; 8 + body.len()];
            out[0..4].copy_from_slice(&command.to_le_bytes());
            out[4..8].copy_from_slice(&(declared as u32).to_le_bytes());
            out[8..].copy_from_slice(&body);
            out
        }

        fn answer(&self) -> Vec<u8> {
            let command = self.last.first().copied().unwrap_or(0);
            match command {
                ADAPTER_INFO => {
                    let sub = self.last.get(3).copied().unwrap_or(0);
                    match sub {
                        INFO_CONFIG => {
                            let mut body = vec![ADAPTER_INFO, 0x1B, 0];
                            body.extend_from_slice(&self.block);
                            body
                        }
                        INFO_CLOCK_GROUP => {
                            vec![ADAPTER_INFO, 9, 0, 0, 0, self.clock_group, 0, 0, 0]
                        }
                        _ => vec![ADAPTER_INFO, 1, 0, 0, 0x23, 0, 0],
                    }
                }
                ADAPTER_CONFIG_WRITE => vec![ADAPTER_CONFIG_WRITE, 1, 0, 0],
                ADAPTER_CLOCK_GROUP => vec![ADAPTER_CLOCK_GROUP, 1, 0, 0],
                ADAPTER_TRANSFER => {
                    let count = usize::from(self.last.get(1).copied().unwrap_or(0))
                        | (usize::from(self.last.get(2).copied().unwrap_or(0) & 0x0f) << 8);
                    let mut body = vec![ADAPTER_TRANSFER, (count & 0xff) as u8, (count >> 8) as u8];
                    body.extend_from_slice(self.last.get(3..3 + count).unwrap_or_default());
                    body
                }
                ADAPTER_READ => {
                    let count = u32::from_le_bytes([
                        self.last[3],
                        self.last[4],
                        self.last[5],
                        self.last[6],
                    ]) as usize;
                    let want = count.min(0x1fb);
                    let mut body = vec![ADAPTER_READ, (want & 0xFF) as u8, (want >> 8) as u8];
                    body.resize(3 + want, 0x5A);
                    body
                }
                _ if !self.last.is_empty() => vec![0x00],
                _ => Vec::new(),
            }
        }
    }

    impl Transfer for Scripted {
        fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
            self.log.lock().unwrap().push(input.to_vec());
            if input.len() < 8 {
                return Err("request shorter than the header".to_string());
            }
            let command = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
            let payload = input[8..].to_vec();
            Ok(self.reply(command, &payload, output_len))
        }
    }

    fn device(function: u8) -> (Ch347, Arc<Mutex<Vec<Vec<u8>>>>) {
        let (scripted, log) = Scripted::new(0x23, function);
        let opened = Ch347::open_transfer(Box::new(scripted), 0).expect("open");
        (opened, log)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn trimmed(requests: &[Vec<u8>]) -> Vec<String> {
        requests
            .iter()
            .map(|request| {
                let command = u32::from_le_bytes([request[0], request[1], request[2], request[3]]);
                let length =
                    u32::from_le_bytes([request[4], request[5], request[6], request[7]]) as usize;
                match command {
                    CMD_CONTROL => hex(&request[8..16]),
                    CMD_TIMEOUT => hex(&request[8..16]),
                    CMD_BLOCK_WRITE | CMD_CONFIG_DESCRIPTOR | CMD_BLOCK_READ => {
                        hex(&request[..8 + length.min(request.len() - 8)])
                    }
                    _ => hex(&request[..8]),
                }
            })
            .collect()
    }

    #[test]
    fn open_probes_the_interface_in_order() {
        let (opened, log) = device(3);
        assert_eq!(opened.chunk(), 0x1fb, "chunk comes from the endpoint size");
        assert_eq!(opened.function_type(), 3);

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "80 06 00 01 00 00 00 01".to_string(),
                "02 00 00 00 00 01 00 00".to_string(),
                "c0 5f 00 00 00 00 03 00".to_string(),
                "22 00 00 00 00 00 00 00".to_string(),
                "07 00 00 00 04 00 00 00 ca 01 00 00".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "f4 01 00 00 f4 01 00 00".to_string(),
            ],
            "open sequence"
        );
    }

    #[test]
    fn spi_init_writes_the_configuration_block() {
        let (opened, log) = device(3);
        log.lock().unwrap().clear();

        let mut cfg = SpiCfg {
            mode: 3,
            clock: 0,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");

        assert_eq!(
            cfg.chip_select, 0x8000,
            "the function interface names the high byte"
        );

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got[..6].to_vec(),
            vec![
                "07 00 00 00 04 00 00 00 ca 01 00 01".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "07 00 00 00 04 00 00 00 ca 01 00 02".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "07 00 00 00 04 00 00 00 e1 01 00 04".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
            ],
            "spi init sequence"
        );
        assert!(
            got[6].starts_with("07 00 00 00 1d 00 00 00 c0 1a 00"),
            "configuration write: {}",
            got[6]
        );
        assert_eq!(got[7], "06 00 00 00 20 00 00 00");

        let block = &requests[6][11..11 + ADAPTER_CONFIG_LEN];
        assert_eq!(block[0], 0x5A, "untouched byte keeps the device value");
        assert_eq!(block[0x10], 0x11, "untouched byte keeps the device value");
        assert_eq!(u16::from_le_bytes([block[0x06], block[0x07]]), 2);
        assert_eq!(u16::from_le_bytes([block[0x08], block[0x09]]), 1);
        assert_eq!(u16::from_le_bytes([block[0x0C], block[0x0D]]), 0);
        assert_eq!(u16::from_le_bytes([block[0x0E], block[0x0F]]), 0);
        assert_eq!(block[0x14], 0xFF);
        assert_eq!(block[0x15] & 0xC0, 0, "both chip selects are active high");
        assert_eq!(
            hex(block),
            "5a aa aa aa 00 00 02 00 01 00 aa aa 00 00 00 00 11 aa 00 00 ff 2a aa aa aa aa"
        );
    }

    #[test]
    fn a_ch347t_configures_and_transfers_in_one_command() {
        let (scripted, log) = Scripted::new(0x22, 1);
        let opened = Ch347::open_transfer(Box::new(scripted), 0).expect("open");
        assert_eq!(opened.function_type(), 1);
        assert_eq!(opened.chunk(), 0x1fb);

        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        assert_eq!(cfg.chip_select, 0x0080, "this function names the low byte");

        log.lock().unwrap().clear();
        let mut buf = [0x9Fu8, 0xFF, 0xFF, 0xFF];
        opened.write_read(0x80, &mut buf).expect("transfer");

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 07 00 00 00 c2 04 c0 9f ff ff ff".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
            ],
            "CH347T transfer sequence"
        );
    }
    #[test]
    fn jedec_read_is_one_chip_select_and_one_transfer() {
        let (opened, log) = device(3);
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        opened.cs_low().expect("cs low");
        opened.spi_tx(&[0x9F]).expect("opcode");
        let mut id = [0u8; 3];
        opened.spi_rx(&mut id).expect("read");
        opened.cs_high().expect("cs high");

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 80 00 00 00 00".to_string(),
                "07 00 00 00 07 00 00 00 c2 04 00 9f ff ff ff".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 c0 00 00 00 00".to_string(),
            ],
            "JEDEC read sequence"
        );
    }

    #[test]
    fn a_long_transfer_splits_on_the_chunk_boundary() {
        let (opened, log) = device(3);
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        let mut frame = vec![0x03u8; 1014];
        opened.write_read(0x80, &mut frame).expect("transfer");

        let requests = log.lock().unwrap().clone();
        let transfers: Vec<&Vec<u8>> = requests
            .iter()
            .filter(|request| request.len() > 8 && request[8] == ADAPTER_TRANSFER)
            .collect();
        assert_eq!(transfers.len(), 2, "1014 bytes is two chunks");
        assert_eq!(transfers[0][9], 0xFB, "first chunk is the full chunk size");
        assert_eq!(transfers[0][10], 0x01);
        assert_eq!(transfers[1][9], 0xFB);
        assert_eq!(transfers[1][10], 0x01);

        let selects = requests
            .iter()
            .filter(|request| request.len() >= 21 && request[8] == ADAPTER_CHIP_SELECT)
            .count();
        assert_eq!(selects, 3, "two asserts and one release");
    }

    #[test]
    fn write_sends_the_data_in_steps() {
        let (opened, log) = device(3);
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        let data = [0x02u8, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A];
        opened.write(0x80, 5, &data).expect("write");

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 80 00 00 00 00".to_string(),
                "07 00 00 00 08 00 00 00 c4 05 00 02 5a 5a 5a 5a".to_string(),
                "06 00 00 00 40 00 00 00".to_string(),
                "07 00 00 00 06 00 00 00 c4 03 00 5a 5a 5a".to_string(),
                "06 00 00 00 40 00 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 c0 00 00 00 00".to_string(),
            ],
            "write sequence"
        );
    }

    #[test]
    fn reading_the_status_register_is_one_short_session() {
        let (opened, log) = device(3);
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        opened.cs_low().expect("cs low");
        opened.spi_tx(&[0x05]).expect("opcode");
        let mut status = [0u8; 2];
        opened.spi_rx(&mut status).expect("read status");
        opened.cs_high().expect("cs high");

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 80 00 00 00 00".to_string(),
                "07 00 00 00 06 00 00 00 c2 03 00 05 ff ff".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 00 00 00 00 00 c0 00 00 00 00".to_string(),
            ],
            "status read sequence"
        );
    }

    #[test]
    fn the_raw_stream_goes_straight_to_the_driver() {
        let (opened, log) = device(3);
        log.lock().unwrap().clear();

        opened.raw_write(&[0xA0, 0x00]).expect("write");
        let mut back = [0u8; 3];
        let got = opened.raw_read(&mut back).expect("read");
        assert_eq!(
            got, 1,
            "the adapter answers a stream write with one status byte"
        );

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 02 00 00 00 a0 00".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
            ],
            "raw stream sequence"
        );
    }

    #[test]
    fn read_uses_the_block_read_path() {
        let (opened, log) = device(3);
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        let mut out = [0u8; 8];
        let got = opened
            .read(0x80, &[0x03, 0x00, 0x00, 0x00], &mut out)
            .expect("read");
        assert_eq!(got, 8);

        let requests = log.lock().unwrap().clone();
        let got_log = trimmed(&requests);
        assert!(
            got_log
                .iter()
                .any(|line| line.contains("c3 04 00 08 00 00 00")),
            "read command names the byte count: {got_log:?}"
        );
        assert!(
            got_log.iter().any(|line| line == "06 00 00 00 00 02 00 00"),
            "one reply packet holds the chunk plus its header: {got_log:?}"
        );
    }

    #[test]
    fn a_ch347t_reads_and_writes_blocks() {
        let (scripted, log) = Scripted::new(0x22, 1);
        let opened = Ch347::open_transfer(Box::new(scripted), 0).expect("open");
        let mut cfg = SpiCfg {
            mode: 3,
            byte_order: 1,
            out_default: 0xFF,
            ..SpiCfg::default()
        };
        opened.spi_init(&mut cfg).expect("spi init");
        log.lock().unwrap().clear();

        let mut out = [0u8; 8];
        let got = opened
            .read(0x80, &[0x03, 0xFF, 0xFF, 0xFF], &mut out)
            .expect("read");
        assert_eq!(got, 8);

        let data = [0x02u8, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A];
        opened.write(0x80, 5, &data).expect("write");

        let requests = log.lock().unwrap().clone();
        let got = trimmed(&requests);
        assert_eq!(
            got,
            vec![
                "07 00 00 00 0d 00 00 00 c1 0a 00 80 00 00 00 00 00 00 00 00 00".to_string(),
                "07 00 00 00 07 00 00 00 c2 04 00 03 ff ff ff".to_string(),
                "06 00 00 00 20 00 00 00".to_string(),
                "07 00 00 00 07 00 00 00 c3 04 00 08 00 00 00".to_string(),
                "06 00 00 00 00 02 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 c0 00 00 00 00 00 00 00 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 80 00 00 00 00 00 00 00 00 00".to_string(),
                "07 00 00 00 08 00 00 00 c4 05 00 02 5a 5a 5a 5a".to_string(),
                "06 00 00 00 40 00 00 00".to_string(),
                "07 00 00 00 06 00 00 00 c4 03 00 5a 5a 5a".to_string(),
                "06 00 00 00 40 00 00 00".to_string(),
                "07 00 00 00 0d 00 00 00 c1 0a 00 c0 00 00 00 00 00 00 00 00 00".to_string(),
            ],
            "CH347T block sequence"
        );
    }
    #[test]
    fn a_packet_becomes_reports_with_a_length_header() {
        let reports = hid_reports(&[0xC2, 0x04, 0xC0, 0x9F, 0xFF, 0xFF, 0xFF], HID_REPORT_LEN);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].len(), HID_REPORT_LEN);
        assert_eq!(
            &reports[0][..10],
            &[0x00, 0x07, 0x00, 0xC2, 0x04, 0xC0, 0x9F, 0xFF, 0xFF, 0xFF]
        );
        assert!(
            reports[0][10..].iter().all(|byte| *byte == 0),
            "the tail is padding"
        );
    }

    #[test]
    fn a_long_packet_is_split_across_reports() {
        let packet = vec![0x5Au8; 62 + 5];
        let reports = hid_reports(&packet, HID_REPORT_LEN);
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0][1], 62, "a full report carries 62 payload bytes");
        assert_eq!(reports[1][1], 5);
    }

    #[test]
    fn a_report_payload_is_read_back() {
        let mut report = vec![0u8; HID_REPORT_LEN];
        report[1] = 7;
        report[3..10].copy_from_slice(&[0xC2, 0x04, 0x00, 0x9F, 0xFF, 0xFF, 0xFF]);
        assert_eq!(
            hid_payload(&report).expect("payload"),
            &[0xC2, 0x04, 0x00, 0x9F, 0xFF, 0xFF, 0xFF]
        );
        assert!(
            hid_payload(&report[..2]).is_err(),
            "a short report is refused"
        );
    }
    #[test]
    fn the_identification_probe_asks_for_three_bytes() {
        let (scripted, log) = Scripted::new(0x23, 3);
        let mut link = VendorLink::new(Box::new(scripted));
        let kind = identification::chip_type(&mut link).expect("identification");
        assert_eq!(
            kind, CHIP_CH347F,
            "odd identification means the CH347 families"
        );

        let requests = log.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            hex(&requests[0][8..16]),
            "c0 5f 00 00 00 00 03 00",
            "identification request"
        );
    }

    #[test]
    fn an_unsupported_device_is_refused() {
        let (scripted, _log) = Scripted::new(0x23, 3);
        struct NoFunction(Scripted);
        impl Transfer for NoFunction {
            fn ioctl(&mut self, input: &[u8], output_len: usize) -> Result<Vec<u8>, String> {
                let mut reply = self.0.ioctl(input, output_len)?;
                let command = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
                if command == CMD_DEVICE_INFO {
                    reply[8 + 6] = 0;
                }
                Ok(reply)
            }
        }
        let err = Ch347::open_transfer(Box::new(NoFunction(scripted)), 0)
            .expect_err("a device without a function is refused");
        assert!(err.contains("not a usable interface"), "{err}");
    }
}
