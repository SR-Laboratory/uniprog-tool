use crate::app_ops::core::{
    chip_info_to_detect, get_lib, spi_read_jedec, AppState, At45PageModeResult, BadBlockScanResult,
    BbmLutResult, ChipDetectInfo, ChipDetectResult, NorWriteProtectStatus, RawBytesResult,
};
use crate::app_ops::operations::BlankCheckResult;
use crate::app_ops::{autodetect, core, operations};
use crate::l0_core::runtime::{exe_dir, log_info};
use crate::l0_core::settings;
use crate::l0_core::ui::{UiEvent, UiHost};
use crate::ui_dialogs as dialogs;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State};
use upt_chipdb as chiplib;
use upt_devices::ch34x::{Ch34xDevice, Ch34xSettings, ChipKind};
use upt_devices::serial_flash::SerialFlash;
use upt_devices::serprog;
use upt_devices::stm32_flash::Stm32Controller;
use upt_hal::hal_router::{HalRouter, SidecarSelection};
use upt_hal::sidecar_nor::SidecarNor;
use upt_hal::SwdPortShape;
use upt_plugin::{self as plugin, BuiltinModule, PluginManager};
use upt_proto::firmware;

#[derive(Serialize)]
struct SidecarAdapterEntry {
    name: String,
    devices: Vec<upt_hal::SidecarDevice>,
}

#[derive(Serialize)]
struct SidecarProbeResult {
    adapters: Vec<SidecarAdapterEntry>,
    errors: Vec<(String, String)>,
}

// ═══════════════════════════════ Tauri commands ══════════════════════════════

/// A path in the form the chip library takes, or why it cannot be used.
///
/// Every caller below runs this while holding the `AppState` mutex, where the
/// conversion used to be an `unwrap`: a panic would poison the mutex, and every
/// later command that takes the lock would fail, leaving the process broken
/// until it was restarted. A path that is not valid Unicode is an ordinary
/// error instead.
fn path_str(path: &std::path::Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("路径不是有效的 Unicode: {}", path.display()))
}

#[tauri::command]
fn load_chip_lib(state: State<'_, Mutex<AppState>>) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    if s.lib.is_some() {
        return Ok("芯片库已加载".to_string());
    }
    log_info("load_chip_lib: loading chip library");
    let base = exe_dir();
    let xml_path = base.join("chiplib.xml");
    let bin_path = base.join("chiplib.bin");
    let lib = chiplib::Chiplib::load_auto(path_str(&xml_path)?, path_str(&bin_path)?)?;
    log_info(&format!(
        "load_chip_lib: loaded {} chip records",
        lib.entry_count()
    ));
    s.lib = Some(lib);
    Ok("芯片库加载成功".to_string())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn initialize(
    state: State<'_, Mutex<AppState>>,
    kind: String,
    io_level_mv: u32,
    spi_mode: u8,
    freq_khz: u32,
    device_index: Option<u32>,
    usb_bus: Option<u8>,
    usb_address: Option<u8>,
) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "initialize: kind={kind} io_level_mv={io_level_mv} spi_mode={spi_mode} freq_khz={freq_khz} device_index={device_index:?} usb={usb_bus:?}:{usb_address:?}"
    ));

    let chip_kind = match kind.as_str() {
        "ch341" => ChipKind::Ch341A,
        "ch347" => ChipKind::Ch347T,
        "ch347f" => ChipKind::Ch347F,
        _ => return Err("未知编程器类型".into()),
    };
    if spi_mode > 3 {
        return Err("SPI 模式必须在 0-3 之间".into());
    }
    if !(469..=60_000).contains(&freq_khz) {
        return Err("SPI 频率超出范围".into());
    }
    if ![1200, 1800, 2500, 3300].contains(&io_level_mv) {
        return Err("目标电平电压无效（支持 1.2/1.8/2.5/3.3V）".into());
    }

    let settings = Ch34xSettings {
        kind: chip_kind,
        spi_mode,
        freq_khz,
        // VCC 供电与 SPI/IO 信号电平绑定到同一目标轨
        io_level_mv,
        device_index: device_index.unwrap_or(0),
        usb_bus,
        usb_address,
    };

    // Per-operation lifecycle: verify that the device opens now, then close.
    {
        let dev = Ch34xDevice::open(&settings)?;
        // Confirms the SPI stream works end to end (chip may be absent).
        let _ = spi_read_jedec(&dev)?;
    }

    s.ch34x = Some(settings);
    s.serprog = None;
    let base_name = match chip_kind {
        ChipKind::Ch341A => "CH341A Programmer",
        ChipKind::Ch347T => "CH347T Programmer",
        ChipKind::Ch347F => "CH347F Programmer",
    };
    let name = base_name.to_string();
    s.connected_device = Some(name.clone());
    log_info(&format!(
        "initialize: device opened, SPI self-check passed, connected to {name}"
    ));
    // TODO: VCC/IO 电平切换尚未与硬件绑定，先不输出目标电压日志；
    // 后续实现电压控制后再恢复为：
    // Ok(format!("已连接: {}（目标 VCC/IO 电平 {:.1}V）", name, io_level_v))
    Ok(format!("已连接: {}", name))
}

#[tauri::command]
async fn connect_serprog(
    state: State<'_, Mutex<AppState>>,
    port: String,
) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    log_info(&format!("connect_serprog: port={port}"));
    let dev = serprog::Serprog::open(&port)?;
    let info = format!("serprog ({})", port);
    // 切换后端时清掉旧 CH34X，避免后续操作仍优先走 CH34X
    s.ch34x = None;
    s.detected = None;
    s.connected_device = Some(info.clone());
    s.serprog = Some(dev);
    log_info(&format!("connect_serprog: connected to {info}"));
    Ok(format!("已连接: {}", info))
}

/// Scan for supported programmers.
///
/// USB results come back immediately; serprog probing runs in the background
/// and is delivered through the `serprog_scan_result` event. Port probing is
/// cached and only re-runs when the serial port list changes or the caller
/// forces it (`include_serprog`).
#[tauri::command]
async fn scan_programmers(
    state: State<'_, Mutex<AppState>>,
    app: tauri::AppHandle,
    include_serprog: bool,
    quick_serprog: bool,
) -> Result<Vec<autodetect::ProgrammerCandidate>, String> {
    let (candidates, probe_ports) = {
        let mut s = state.lock().map_err(|e| e.to_string())?;
        let mut candidates = autodetect::scan_ch34x();
        let ports: Vec<String> = serialport::available_ports()
            .map(|list| list.into_iter().map(|p| p.port_name).collect())
            .unwrap_or_default();
        let ports_changed = include_serprog || ports != s.last_serial_ports;
        if ports_changed {
            s.last_serial_ports = ports.clone();
            // 保留上一轮结果，避免串口探测完成前列表闪烁。
            candidates.extend(s.cached_serprog.clone());
            (candidates, Some(ports))
        } else {
            candidates.extend(s.cached_serprog.clone());
            (candidates, None)
        }
    };

    if let Some(ports) = probe_ports {
        let probe_app = app.clone();
        std::thread::spawn(move || {
            let found = autodetect::scan_serprog(&ports, quick_serprog);
            let state = probe_app.state::<Mutex<AppState>>();
            if let Ok(mut s) = state.lock() {
                s.cached_serprog = found.clone();
            }
            probe_app.emit("serprog_scan_result", found).ok();
        });
    }

    Ok(candidates)
}

#[tauri::command]
async fn detect_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    protocol: Option<String>,
) -> Result<ChipDetectResult, String> {
    // A part reached over its debug port is detected the way it is identified
    // rather than by a serial command, so it takes a different route entirely.
    if protocol.as_deref() == Some("SWD") {
        let identified = {
            let mut router = router_state.lock().map_err(|e| e.to_string())?;
            swd_identify(state.inner(), &mut router)?
        };
        let info = if identified.matched {
            let s = state.lock().map_err(|e| e.to_string())?;
            let lib = get_lib(&s)?;
            identified.models.first().and_then(|choice| {
                lib.find_by_model("SWD", &choice.vendor, &choice.model)
                    .map(|found| chip_info_to_detect(&found))
            })
        } else {
            None
        };
        return Ok(ChipDetectResult {
            text: identified.text,
            info,
        });
    }

    let mut s = state.lock().map_err(|e| e.to_string())?;
    log_info("detect_chip: identifying chip");

    if s.sidecar_adapter.is_some() && s.sidecar_device.is_some() {
        let selection = SidecarSelection {
            adapter: s.sidecar_adapter.clone().unwrap(),
            device_id: s.sidecar_device.clone().unwrap(),
        };
        let id = {
            let mut router = router_state.lock().map_err(|e| e.to_string())?;
            let mut nor = SidecarNor::open(&mut router, &selection.adapter, &selection.device_id)?;
            let id = nor.read_id()?;
            nor.close()?;
            id
        };
        let id_str = format!("{:02X}{:02X}{:02X}", id[0], id[1], id[2]);
        log_info(&format!(
            "detect_chip: Sidecar {}/{} returned device id {id_str}",
            selection.adapter, selection.device_id
        ));

        if let Some(info) = get_lib(&s)?.find_by_id(&id_str) {
            let detect_info = chip_info_to_detect(&info);
            let detected = info.clone();
            let text = format!(
                "✅ 芯片匹配成功！\n厂商: {}\n型号: {}\n容量: {}\n页大小: {} 字节\n协议: {}\n器件 ID: {}\n（设备: Sidecar {}/{}）",
                info.vendor,
                info.model,
                core::format_human_size(info.size),
                info.page,
                info.protocol,
                id_str,
                selection.adapter,
                selection.device_id
            );
            s.detected = Some(detected);
            log_info(&format!(
                "detect_chip: matched {} / {} (device id {id_str})",
                info.vendor, info.model
            ));
            return Ok(ChipDetectResult {
                text,
                info: Some(detect_info),
            });
        }

        s.detected = None;
        return Ok(ChipDetectResult {
            text: format!("❌ Sidecar 芯片 ID {} 未在芯片库中找到", id_str),
            info: None,
        });
    }

    let result = core::detect_chip(&mut s)?;
    log_info(&format!(
        "detect_chip: {}",
        result.text.lines().next().unwrap_or("done")
    ));
    Ok(result)
}

#[tauri::command]
async fn nor_wp_status(state: State<'_, Mutex<AppState>>) -> Result<NorWriteProtectStatus, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::nor_wp_status(&mut s)
}

#[tauri::command]
async fn nor_wp_disable(state: State<'_, Mutex<AppState>>) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::nor_wp_disable(&mut s)
}

#[tauri::command]
async fn scan_bad_blocks(
    state: State<'_, Mutex<AppState>>,
    ui: State<'_, Arc<dyn UiHost>>,
) -> Result<BadBlockScanResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::scan_bad_blocks(&mut s, &mut |done, total| {
        ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
    })
}

#[tauri::command]
fn read_nand_uid(state: State<'_, Mutex<AppState>>) -> Result<RawBytesResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::read_nand_uid(&mut s)
}

#[tauri::command]
fn read_nand_param_page(state: State<'_, Mutex<AppState>>) -> Result<RawBytesResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::read_nand_param_page(&mut s)
}

#[tauri::command]
fn read_nand_bbm_lut(state: State<'_, Mutex<AppState>>) -> Result<BbmLutResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::read_nand_bbm_lut(&mut s)
}

#[tauri::command]
fn read_nand_otp_page(
    state: State<'_, Mutex<AppState>>,
    page: u32,
) -> Result<RawBytesResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::read_nand_otp_page(&mut s, page)
}

#[tauri::command]
fn get_nand_ecc(state: State<'_, Mutex<AppState>>) -> Result<bool, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::get_nand_ecc(&mut s)
}

#[tauri::command]
fn set_nand_ecc(state: State<'_, Mutex<AppState>>, enable: bool) -> Result<bool, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::set_nand_ecc(&mut s, enable)
}

#[tauri::command]
fn read_at45_page_mode(state: State<'_, Mutex<AppState>>) -> Result<At45PageModeResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::read_at45_page_mode(&mut s)
}

#[tauri::command]
fn set_at45_page_mode(
    state: State<'_, Mutex<AppState>>,
    binary: bool,
) -> Result<At45PageModeResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    core::set_at45_page_mode(&mut s, binary)
}

#[tauri::command]
async fn chip_erase(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    bad_block_mode: Option<String>,
) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "chip_erase: starting erase, bad_block_mode={bad_block_mode:?}"
    ));
    let result = operations::chip_erase(
        &mut s,
        bad_block_mode.as_deref(),
        &mut |p| {
            ui.emit(UiEvent::Progress {
                task: "erase".to_string(),
                done: p.done,
                total: p.total,
                phase: Some(p.phase),
                message: Some(p.message),
                elapsed_ms: p.elapsed_ms,
            });
        },
        &mut |done, total| {
            ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
        },
        Some(&mut router),
    );
    if let Ok(message) = &result {
        log_info(&format!("chip_erase: {message}"));
    }
    result
}

/// Stream a blank check: read the requested range in chunks and stop at the
/// first non-0xFF byte. Never materialises the whole chip in memory.
#[tauri::command]
async fn blank_check(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    size: u64,
    start_addr: u64,
    bad_block_mode: Option<String>,
) -> Result<BlankCheckResult, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "blank_check: size={size} start_addr=0x{start_addr:X} bad_block_mode={bad_block_mode:?}"
    ));
    let result = operations::blank_check(
        &mut s,
        size,
        start_addr,
        bad_block_mode.as_deref(),
        &mut |done, total| {
            ui.emit(UiEvent::progress("blank_check", done, total));
        },
        &mut |done, total| {
            ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
        },
        Some(&mut router),
    );
    if let Ok(result) = &result {
        log_info(&format!(
            "blank_check: blank={} first_non_blank={:?}",
            result.blank, result.first_non_blank
        ));
    }
    result
}

/// NOR read, IMSProg style: manual CS, 0x03 read, optional 4-byte address mode
/// (B7/E9 or Spansion BRWR), progress events.
#[tauri::command]
async fn read_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    size: u64,
    start_addr: u64,
    bad_block_mode: Option<String>,
) -> Result<tauri::ipc::Response, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "read_chip: size={size} start_addr=0x{start_addr:X} bad_block_mode={bad_block_mode:?}"
    ));
    let data = operations::read_chip(
        &mut s,
        size,
        start_addr,
        bad_block_mode.as_deref(),
        &mut |done, total| {
            ui.emit(UiEvent::progress("read", done, total));
        },
        &mut |done, total| {
            ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
        },
        Some(&mut router),
    )?;
    log_info(&format!("read_chip: read complete, {} bytes", data.len()));
    Ok(tauri::ipc::Response::new(data))
}

/// Extract the raw bytes payload sent with `invoke('write_chip', uint8Array, ...)`.
/// Tauri delivers a top-level `Uint8Array`/`ArrayBuffer` body as `InvokeBody::Raw`,
/// which keeps multi-megabyte NAND images from being JSON-serialized as number arrays.
fn raw_request_bytes<'a>(request: &'a tauri::ipc::Request<'_>) -> Result<&'a [u8], String> {
    match request.body() {
        tauri::ipc::InvokeBody::Raw(bytes) => Ok(bytes.as_slice()),
        tauri::ipc::InvokeBody::Json(_) => {
            Err("写入/校验数据必须以原始字节（Uint8Array/ArrayBuffer）发送".into())
        }
    }
}

/// Read a parameter that the frontend passed as an invoke option header.
fn request_header(request: &tauri::ipc::Request<'_>, name: &str) -> Option<String> {
    request
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

#[tauri::command]
async fn write_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    request: tauri::ipc::Request<'_>,
) -> Result<String, String> {
    let data = raw_request_bytes(&request)?;
    let start_addr: u64 = request_header(&request, "x-start-addr")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let force_segmented: Option<bool> =
        request_header(&request, "x-force-segmented").and_then(|value| value.parse().ok());
    let bad_block_mode: Option<String> = request_header(&request, "x-bad-block-mode");
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "write_chip: {} bytes start_addr=0x{start_addr:X} force_segmented={force_segmented:?} bad_block_mode={bad_block_mode:?}",
        data.len()
    ));
    let result = operations::write_chip(
        &mut s,
        data,
        start_addr,
        force_segmented,
        bad_block_mode.as_deref(),
        &mut |done, total| {
            ui.emit(UiEvent::progress("write", done, total));
        },
        &mut |done, total| {
            ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
        },
        Some(&mut router),
    );
    if let Ok(message) = &result {
        log_info(&format!("write_chip: {message}"));
    }
    result
}

#[tauri::command]
async fn verify_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    request: tauri::ipc::Request<'_>,
) -> Result<String, String> {
    let data = raw_request_bytes(&request)?;
    let start_addr: u64 = request_header(&request, "x-start-addr")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let bad_block_mode: Option<String> = request_header(&request, "x-bad-block-mode");
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    log_info(&format!(
        "verify_chip: {} bytes start_addr=0x{start_addr:X} bad_block_mode={bad_block_mode:?}",
        data.len()
    ));
    let result = operations::verify_chip(
        &mut s,
        data,
        start_addr,
        bad_block_mode.as_deref(),
        &mut |done, total| {
            ui.emit(UiEvent::progress("verify", done, total));
        },
        &mut |done, total| {
            ui.emit(UiEvent::progress("bad_block", done as u64, total as u64));
        },
        Some(&mut router),
    );
    if let Ok(message) = &result {
        log_info(&format!("verify_chip: {message}"));
    }
    result
}

#[tauri::command]
fn get_chip_info(
    state: State<'_, Mutex<AppState>>,
    protocol: String,
    vendor: String,
    model: String,
) -> Result<ChipDetectInfo, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    let lib = get_lib(&s)?;
    let info = lib
        .find_by_model(&protocol, &vendor, &model)
        .ok_or_else(|| format!("芯片库中未找到: {} / {}", vendor, model))?;
    Ok(chip_info_to_detect(&info))
}

/// List the protocols the chip library can offer.
///
/// `SWD` is in that list because the library carries debug-port parts, but the
/// four pipelines in `upt_app_ops::operations` (`chip_erase` / `blank_check` /
/// `read_chip` / `write_chip`) have no `SWD` branch: a selected type of `SWD`
/// that reached one of them would fall into the catch-all arm and be answered
/// with "协议 … 暂未实现" (`operations.rs:313`, `:499`, `:701`, `:907`).
///
/// What keeps that from being a user-visible failure is the frontend, which
/// splits on the selected type before any of those commands is called and
/// routes `SWD` to the debug-port commands in this module (`swd_flash_*`)
/// instead (`modules/upt-shell-tauri/package/src/services/spiNor.ts`,
/// `swdActive`).
/// So the dispatch responsibility for this protocol lives in the frontend:
/// changing how that split works can silently drop `SWD` back onto the
/// catch-all path. Giving the pipelines their own `SWD` branch would move the
/// responsibility back into the backend, where this list promises it.
#[tauri::command]
fn get_chip_types(state: State<'_, Mutex<AppState>>) -> Result<Vec<String>, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    let lib = get_lib(&s)?;
    // 并行 NAND 已入库，但当前所有编程器后端都尚未实现，UI 暂不显示。
    Ok(lib
        .list_protocols()
        .into_iter()
        .filter(|p| p != "PARALLEL_NAND")
        .collect())
}

#[tauri::command]
fn get_chip_vendors(
    state: State<'_, Mutex<AppState>>,
    protocol: String,
) -> Result<Vec<String>, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    let lib = get_lib(&s)?;
    Ok(lib.list_vendors(&protocol))
}

#[tauri::command]
fn get_chip_models(
    state: State<'_, Mutex<AppState>>,
    protocol: String,
    vendor: String,
) -> Result<Vec<String>, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    let lib = get_lib(&s)?;
    Ok(lib.list_models(&protocol, &vendor))
}

#[derive(Serialize)]
struct ChipLibStatItem {
    protocol: String,
    count: usize,
}

#[derive(Serialize)]
struct ChipLibStats {
    total: usize,
    counts: Vec<ChipLibStatItem>,
}

#[tauri::command]
fn get_chip_lib_stats(state: State<'_, Mutex<AppState>>) -> Result<ChipLibStats, String> {
    let s = state.lock().map_err(|e| e.to_string())?;
    let lib = get_lib(&s)?;
    let counts = lib
        .protocol_counts()
        .into_iter()
        .map(|(protocol, count)| ChipLibStatItem { protocol, count })
        .collect::<Vec<_>>();
    Ok(ChipLibStats {
        total: lib.entry_count(),
        counts,
    })
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("仅允许打开 http/https 链接".into());
    }
    open::that(&url).map_err(|e| format!("打开链接失败: {}", e))
}

#[derive(Serialize)]
struct ChipDbImportReport {
    dat_records: usize,
    matched_by_id: usize,
    matched_by_name: usize,
    entries_updated: usize,
    saved_to: String,
}

#[tauri::command]
fn convert_chip_lib(state: State<'_, Mutex<AppState>>) -> Result<String, String> {
    let _s = state.lock().map_err(|e| e.to_string())?;
    let base = exe_dir();
    let xml_path = base.join("chiplib.xml");
    let bin_path = base.join("chiplib.bin");

    chiplib::Chiplib::convert_xml_to_bin(path_str(&xml_path)?, path_str(&bin_path)?)?;
    Ok(format!("芯片库已成功转换为 {}", bin_path.display()))
}

/// Import IMSProg.Dat fields into chiplib.bin (fill missing values only).
#[tauri::command]
fn import_chip_db(
    state: State<'_, Mutex<AppState>>,
    dat_path: String,
) -> Result<ChipDbImportReport, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let base = exe_dir();
    let bin_path = base.join("chiplib.bin");

    let mut lib = chiplib::Chiplib::load_bin(path_str(&bin_path)?)?;
    let stats = lib.import_imsprog_dat(&dat_path)?;
    lib.save_bin(path_str(&bin_path)?)?;
    s.lib = Some(lib);

    Ok(ChipDbImportReport {
        dat_records: stats.dat_records,
        matched_by_id: stats.matched_by_id,
        matched_by_name: stats.matched_by_name,
        entries_updated: stats.entries_updated,
        saved_to: bin_path.display().to_string(),
    })
}

#[tauri::command]
fn open_file_dialog() -> Result<Option<String>, String> {
    dialogs::open_file()
}

#[tauri::command]
fn save_file_dialog(default_name: String, default_ext: String) -> Result<Option<String>, String> {
    dialogs::save_file(&default_name, &default_ext)
}

#[tauri::command]
async fn read_file(path: String) -> Result<tauri::ipc::Response, String> {
    // Delivered as raw bytes; a Vec<u8> return value would be JSON-serialized
    // into a number array and blow up the WebView on large images.
    let data = std::fs::read(&path).map_err(|e| format!("读取文件失败 {}: {}", path, e))?;
    Ok(tauri::ipc::Response::new(data))
}

/// Build the binary envelope returned by [`load_firmware_file`].
///
/// ```text
/// [0]       format name length in bytes (u8)
/// [1..1+n]  format name, UTF-8
/// [1+n..]   image bytes
/// ```
///
/// Split out from the command so the encoding has a single testable
/// counterpart to the decoder in `stores/prog.ts`.
///
/// TEMPORARY SHELL SHIM. This envelope, `tauri::ipc::Response` and the
/// `x-path` header in [`write_file`] only exist because a WebView has to
/// receive the image over the IPC bridge. A native shell replaces all of it
/// with a plain `load_image(path) -> Vec<u8>`. Delete this function, the
/// decoder in `stores/prog.ts`, `percent_decode` and the header plumbing
/// together when the shell changes.
fn encode_firmware_envelope(format: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
    let name = format.as_bytes();
    let name_len = u8::try_from(name.len()).map_err(|_| "固件格式名过长".to_string())?;
    let mut envelope = Vec::with_capacity(1 + name.len() + bytes.len());
    envelope.push(name_len);
    envelope.extend_from_slice(name);
    envelope.extend_from_slice(bytes);
    Ok(envelope)
}

/// Load a firmware image, decoding Intel HEX / S-record / UF2 containers
/// into plain bytes when needed. Raw images pass through unchanged.
///
/// The image leaves as raw bytes (see [`encode_firmware_envelope`]); a JSON
/// return value would serialize it into a number array and exhaust the WebView
/// on multi-megabyte images.
#[tauri::command]
async fn load_firmware_file(path: String) -> Result<tauri::ipc::Response, String> {
    let (bytes, format) = firmware::load_firmware_file(&path)?;
    Ok(tauri::ipc::Response::new(encode_firmware_envelope(
        format, &bytes,
    )?))
}

#[tauri::command]
fn set_operation_running(state: State<'_, Mutex<AppState>>, running: bool) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.operation_running = running;
    Ok(())
}

#[tauri::command]
fn force_close_window(app: tauri::AppHandle) -> Result<(), String> {
    let window = app.get_webview_window("main").ok_or("找不到主窗口")?;
    window.destroy().map_err(|e| e.to_string())
}

/// Decode the percent-encoded path carried in the `x-path` invoke header.
/// Header values are ASCII-only, so non-ASCII paths (Chinese directories) have
/// to travel encoded.
///
/// TEMPORARY SHELL SHIM. Only needed while the destination path has to ride in
/// an invoke header next to a raw body. A native shell passes the path as a
/// normal argument. Delete together with [`encode_firmware_envelope`].
fn percent_decode(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes
                .get(i + 1..i + 3)
                .and_then(|slice| std::str::from_utf8(slice).ok())
                .ok_or_else(|| "x-path 编码不完整".to_string())?;
            let value =
                u8::from_str_radix(hex, 16).map_err(|_| "x-path 包含非法转义".to_string())?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "x-path 不是合法 UTF-8".to_string())
}

#[tauri::command]
async fn write_file(request: tauri::ipc::Request<'_>) -> Result<(), String> {
    // The image travels as the raw request body and the path as an invoke
    // header, so neither direction goes through JSON number arrays.
    let encoded_path =
        request_header(&request, "x-path").ok_or_else(|| "缺少 x-path 请求头".to_string())?;
    let path = percent_decode(&encoded_path)?;
    let data = raw_request_bytes(&request)?;
    std::fs::write(&path, data).map_err(|e| format!("写入文件失败 {}: {}", path, e))
}

#[tauri::command]
fn load_settings() -> Result<String, String> {
    settings::load()
}

#[tauri::command]
fn save_settings(content: String) -> Result<String, String> {
    settings::save(&content)
}

#[derive(Serialize)]
struct PluginListEntry {
    name: String,
    version: String,
    kind: String,
    layer: String,
    enabled: bool,
    error: Option<String>,
}

#[tauri::command]
fn plugin_list(state: State<'_, Mutex<PluginManager>>) -> Result<Vec<PluginListEntry>, String> {
    let manager = state.lock().map_err(|e| e.to_string())?;
    Ok(manager
        .plugins
        .iter()
        .map(|p| {
            let manifest_path = p.path.join("manifest.toml").display().to_string();
            let error = manager
                .errors
                .iter()
                .find(|(key, _)| *key == p.manifest.name || *key == manifest_path)
                .map(|(_, e)| e.clone());
            PluginListEntry {
                name: p.manifest.name.clone(),
                version: p.manifest.version.to_string(),
                kind: p.manifest.kind.as_str().to_string(),
                layer: p.manifest.layer.as_str().to_string(),
                enabled: p.enabled,
                error,
            }
        })
        .collect())
}

#[tauri::command]
fn plugin_builtin_modules() -> Result<Vec<BuiltinModule>, String> {
    Ok(plugin::builtin_modules())
}

#[tauri::command]
fn plugin_enable(state: State<'_, Mutex<PluginManager>>, name: String) -> Result<String, String> {
    let mut manager = state.lock().map_err(|e| e.to_string())?;
    manager.enable(&name)?;
    plugin::save_plugin_state(&exe_dir(), &manager)?;
    let cold = manager
        .plugins
        .iter()
        .find(|p| p.manifest.name == name)
        .map(|p| p.manifest.layer == plugin::PluginLayer::Cold)
        .unwrap_or(false);
    if cold {
        Ok(format!("plugin enabled: {name}（冷启动插件：重启后生效）"))
    } else {
        Ok(format!("plugin enabled: {name}"))
    }
}

#[tauri::command]
fn plugin_disable(state: State<'_, Mutex<PluginManager>>, name: String) -> Result<String, String> {
    let mut manager = state.lock().map_err(|e| e.to_string())?;
    manager.disable(&name)?;
    plugin::save_plugin_state(&exe_dir(), &manager)?;
    let cold = manager
        .plugins
        .iter()
        .find(|p| p.manifest.name == name)
        .map(|p| p.manifest.layer == plugin::PluginLayer::Cold)
        .unwrap_or(false);
    if cold {
        Ok(format!("plugin disabled: {name}（冷启动插件：重启后生效）"))
    } else {
        Ok(format!("plugin disabled: {name}"))
    }
}

#[tauri::command]
fn sidecar_adapters(
    state: State<'_, Mutex<HalRouter>>,
) -> Result<Vec<SidecarAdapterEntry>, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    // The list is from startup; refresh it when a programmer was plugged in
    // after the application started.
    router.rescan_if_empty();
    let probe_result = SidecarProbeResult {
        adapters: router
            .adapters
            .iter()
            .map(|adapter| SidecarAdapterEntry {
                name: adapter.name.clone(),
                devices: adapter.devices.clone(),
            })
            .collect(),
        errors: router.errors.clone(),
    };
    Ok(probe_result.adapters)
}

#[tauri::command]
fn sidecar_open(
    state: State<'_, Mutex<HalRouter>>,
    adapter: String,
    device: String,
) -> Result<String, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    router.open(&selection.adapter, &selection.device_id)
}

#[tauri::command]
fn sidecar_select(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    adapter: String,
    device: String,
) -> Result<String, String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    let session_id = router.open(&adapter, &device)?;
    s.sidecar_adapter = Some(adapter);
    s.sidecar_device = Some(device);
    Ok(session_id)
}

#[tauri::command]
fn sidecar_unselect(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
) -> Result<(), String> {
    let mut s = state.lock().map_err(|e| e.to_string())?;
    let previous = (s.sidecar_adapter.take(), s.sidecar_device.take());
    if let (Some(adapter), Some(device)) = previous {
        if let Ok(mut router) = router_state.lock() {
            let _ = router.close(&adapter, &device);
        }
    }
    Ok(())
}

#[tauri::command]
fn sidecar_close(
    state: State<'_, Mutex<HalRouter>>,
    adapter: String,
    device: String,
) -> Result<String, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    router.close(&selection.adapter, &selection.device_id)?;
    Ok(format!(
        "closed {} / {}",
        selection.adapter, selection.device_id
    ))
}

#[tauri::command]
fn sidecar_read_id(
    state: State<'_, Mutex<HalRouter>>,
    adapter: String,
    device: String,
) -> Result<String, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let mut nor = SidecarNor::open(&mut router, &adapter, &device)?;
    let id = nor.read_id()?;
    nor.close()?;
    Ok(format!(
        "JEDEC ID: {:02X} {:02X} {:02X}",
        id[0], id[1], id[2]
    ))
}

/// Debug/advanced command: run a raw full-duplex SPI transaction against a
/// sidecar adapter device. The session is opened when needed and then kept
/// open for subsequent calls.
#[tauri::command]
fn sidecar_spi_transact(
    state: State<'_, Mutex<HalRouter>>,
    adapter: String,
    device: String,
    write: Vec<u8>,
    read_len: usize,
) -> Result<String, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    router.open(&adapter, &device)?;
    let data = router.spi_transact(&adapter, &device, &write, read_len)?;
    Ok(data
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" "))
}

#[tauri::command]
fn sidecar_errors(state: State<'_, Mutex<HalRouter>>) -> Result<Vec<(String, String)>, String> {
    let router = state.lock().map_err(|e| e.to_string())?;
    Ok(router.errors.clone())
}

#[tauri::command]
fn sidecar_shutdown(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
) -> Result<(), String> {
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    router.shutdown();
    // Every session is gone now, so the recorded selection describes nothing.
    // Leaving it would make the next debug command route to a session that no
    // longer exists; clearing it sends that command down the discovery path
    // instead.
    let mut s = state.lock().map_err(|e| e.to_string())?;
    s.sidecar_adapter = None;
    s.sidecar_device = None;
    Ok(())
}

/// 通过 sidecar 插件适配器执行整片擦除。
#[tauri::command]
fn sidecar_erase(
    adapter: String,
    device: String,
    state: State<'_, Mutex<HalRouter>>,
) -> Result<String, String> {
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    operations::sidecar_erase_chip(&mut router, &selection)
}

/// 通过 sidecar 插件适配器读取 NOR 数据，并通过 read_progress 事件上报进度。
#[tauri::command]
fn sidecar_read(
    adapter: String,
    device: String,
    size: u64,
    start_addr: Option<u64>,
    state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
) -> Result<tauri::ipc::Response, String> {
    // sidecar_read_chip 暂不支持起始地址，保留该参数供后续扩展。
    let _ = start_addr;
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    let data = operations::sidecar_read_chip(&mut router, &selection, size, &mut |done, total| {
        ui.emit(UiEvent::progress("read", done, total));
    })?;
    Ok(tauri::ipc::Response::new(data))
}

/// 通过 sidecar 插件适配器写入 NOR 数据，并通过 write_progress 事件上报进度。
#[tauri::command]
fn sidecar_write(
    request: tauri::ipc::Request<'_>,
    state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
) -> Result<String, String> {
    let adapter =
        request_header(&request, "x-adapter").ok_or_else(|| "缺少 x-adapter 请求头".to_string())?;
    let device =
        request_header(&request, "x-device").ok_or_else(|| "缺少 x-device 请求头".to_string())?;
    let start_addr: u64 = request_header(&request, "x-start-addr")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let data = raw_request_bytes(&request)?;
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    operations::sidecar_write_chip(
        &mut router,
        &selection,
        data,
        start_addr,
        &mut |done, total| {
            ui.emit(UiEvent::progress("write", done, total));
        },
    )
}

/// 通过 sidecar 插件适配器校验 NOR 数据，并通过 verify_progress 事件上报进度。
#[tauri::command]
fn sidecar_verify(
    request: tauri::ipc::Request<'_>,
    state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
) -> Result<String, String> {
    let adapter =
        request_header(&request, "x-adapter").ok_or_else(|| "缺少 x-adapter 请求头".to_string())?;
    let device =
        request_header(&request, "x-device").ok_or_else(|| "缺少 x-device 请求头".to_string())?;
    let start_addr: u64 = request_header(&request, "x-start-addr")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let data = raw_request_bytes(&request)?;
    let mut router = state.lock().map_err(|e| e.to_string())?;
    let selection = SidecarSelection {
        adapter,
        device_id: device,
    };
    operations::sidecar_verify_chip(
        &mut router,
        &selection,
        data,
        start_addr,
        &mut |done, total| {
            ui.emit(UiEvent::progress("verify", done, total));
        },
    )
}

/// One part number that shares an identified device id.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SwdModelChoice {
    vendor: String,
    model: String,
    size: u64,
    page: u32,
}

/// Outcome of asking a debug port who it is.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SwdIdentifyResult {
    /// Identification word read from the part, zero when nothing answered.
    device_id: u32,
    /// The port shape that produced an answer, for the caller to reuse.
    address_space: String,
    ap_number: u32,
    wake: String,
    /// Which family the identification word belongs to, empty when unknown.
    family: String,
    /// True when the identification matched something in the chip library.
    matched: bool,
    /// Every part sharing that device id, so the caller can offer the choice.
    models: Vec<SwdModelChoice>,
    text: String,
}

/// Identification registers worth trying, with how to read the id out of each.
///
/// A device id names a density class rather than one part, and different
/// vendors put the word in different places. The mask drops the fields that
/// carry a silicon revision.
const SWD_ID_SOURCES: &[(u32, u32, &str)] = &[
    // ST debug MCU block.
    (0xE004_2000, 0x0000_0FFF, "STM32"),
    // Raspberry Pi system information block.
    (0x4000_0000, 0x0FFF_FFFF, "RP2"),
    // Texas Instruments factory constants.
    (0x41C4_0004, 0xFFFF_FFFF, "MSPM0"),
];

/// Ask the part on the selected debug adapter who it is.
///
/// Several port shapes are tried in turn because the shape is a property of the
/// part, and a wrong one simply produces no answer. Whichever answers is
/// remembered in the result so later calls can reuse it.
///
/// Ask the part on the selected debug adapter who it is.
///
/// Kept as a plain function rather than a command so the ordinary chip
/// detection can reuse it: from a user's point of view a part reached over its
/// debug port is detected the same way as any other chip.
/// Identify the part, trying the fast clock first.
///
/// The fastest clock the adapter offers is measured at twice the write
/// throughput of one megahertz on the part this was written for. A clock that
/// high turns a long cable or a slow part into *no answer at all* rather than a
/// slow one, so a failed attempt costs one retry and only happens when the fast
/// one found nothing.
fn swd_identify(
    state: &Mutex<AppState>,
    router: &mut HalRouter,
) -> Result<SwdIdentifyResult, String> {
    match swd_identify_at(state, router, 0) {
        Ok(result) if result.matched => Ok(result),
        _ => swd_identify_at(state, router, 1),
    }
}

fn swd_identify_at(
    state: &Mutex<AppState>,
    router: &mut HalRouter,
    divider: u16,
) -> Result<SwdIdentifyResult, String> {
    log_info(&format!(
        "swd_identify: starting identification (divider {divider})"
    ));

    let selection = match ensure_debug_selection(state, router) {
        Ok(selection) => selection,
        Err(message) => {
            return Ok(SwdIdentifyResult {
                device_id: 0,
                address_space: String::new(),
                ap_number: 0,
                wake: String::new(),
                family: String::new(),
                matched: false,
                models: Vec::new(),
                text: message,
            })
        }
    };
    router.swd_enter(&selection.adapter, &selection.device_id, divider)?;

    // The shape that answers the debug port is not necessarily the one that
    // reaches the access port behind it: a part can answer on the wrong layout
    // and then return nonsense for every memory read. Each candidate is
    // therefore accepted only once an identification register actually matches
    // something in the library.
    //
    // The order puts the layout the parts in the library use first, so the
    // common case succeeds without trying the others.
    let candidates = [
        SwdPortShape::adiv6_port(0x2000),
        SwdPortShape::adiv5(),
        SwdPortShape::adiv6(),
    ];

    let mut fallback: Option<(SwdPortShape, u32)> = None;
    for shape in candidates {
        let port_id = match router.swd_identify(&selection.adapter, &selection.device_id, &shape) {
            Ok(id) if id != 0xFFFF_FFFF => id,
            Ok(_) => continue,
            Err(error) => {
                log_info(&format!(
                    "swd_identify: shape {:?} not responding: {error}",
                    shape.address_space
                ));
                continue;
            }
        };
        if fallback.is_none() {
            fallback = Some((shape, port_id));
        }

        if let Err(error) = router.swd_power_up(&selection.adapter, &selection.device_id) {
            log_info(&format!("swd_identify: power-up failed: {error}"));
        }

        if let Some((family, candidate, models)) = read_id_sources(state, router, &selection) {
            let text = format!(
                "识别成功：ID 0x{candidate:X}，{} 个候选型号（{} / AP 0x{:X}）",
                models.len(),
                shape.address_space,
                shape.ap_number
            );
            log_info(&format!("swd_identify: {family} {text}"));
            return Ok(SwdIdentifyResult {
                device_id: candidate,
                address_space: shape.address_space.to_string(),
                ap_number: shape.ap_number,
                wake: shape.wake.to_string(),
                family,
                matched: true,
                models,
                text,
            });
        }
    }

    let Some((shape, port_id)) = fallback else {
        return Ok(SwdIdentifyResult {
            device_id: 0,
            address_space: String::new(),
            ap_number: 0,
            wake: String::new(),
            family: String::new(),
            matched: false,
            models: Vec::new(),
            text: "调试端口没有响应：检查目标供电和 SWD 接线".to_string(),
        });
    };

    let text = format!("端口已连通（0x{port_id:08X}），但未从芯片库匹配到型号");
    log_info(&format!("swd_identify: {text}"));
    Ok(SwdIdentifyResult {
        device_id: port_id,
        address_space: shape.address_space.to_string(),
        ap_number: shape.ap_number,
        wake: shape.wake.to_string(),
        family: String::new(),
        matched: false,
        models: Vec::new(),
        text,
    })
}

/// Read the identification registers and return the first the library knows.
///
/// Reading a register the part does not have simply fails, and a value that
/// matches nothing is passed over, so a wrong layout produces no answer rather
/// than a plausible one.
fn read_id_sources(
    state: &Mutex<AppState>,
    router: &mut HalRouter,
    selection: &SidecarSelection,
) -> Option<(String, u32, Vec<SwdModelChoice>)> {
    let s = state.lock().ok()?;
    let lib = get_lib(&s).ok()?;

    for (address, mask, hint) in SWD_ID_SOURCES {
        let Ok(word) = router.swd_read_word(&selection.adapter, &selection.device_id, *address)
        else {
            continue;
        };
        let candidate = word & mask;
        let id_str = format!("{candidate:X}");
        let parts: Vec<_> = lib
            .find_all_by_id(&id_str)
            .into_iter()
            .filter(|chip| chip.protocol == "SWD")
            .collect();
        if parts.is_empty() {
            continue;
        }

        let models = parts
            .iter()
            .map(|chip| SwdModelChoice {
                vendor: chip.vendor.clone(),
                model: chip.model.clone(),
                size: chip.size,
                page: chip.page,
            })
            .collect();
        // The register block a family is programmed through is a property of the
        // family, and the library carries it: every part that answers with this
        // device id reports its series. Taking it from there lets the route
        // refuse a family whose controller has not been described, instead of
        // programming it through the one register block that has been.
        let family = agreed_series(&parts).unwrap_or_else(|| (*hint).to_string());
        return Some((family, candidate, models));
    }

    None
}

/// The series every part sharing this device id reports, when they agree.
///
/// None means the parts disagree or none of them says, and the caller keeps the
/// generic hint, which the route treats as not described yet.
fn agreed_series(parts: &[chiplib::ChipInfo]) -> Option<String> {
    let mut series = parts.iter().filter_map(|chip| chip.attr("series"));
    let first = series.next()?;
    if series.all(|other| other == first) {
        Some(first.to_string())
    } else {
        None
    }
}

/// Read a run of flash over the debug port.
///
/// The bytes come back as a raw response rather than in JSON: a whole part is
/// several megabytes and would otherwise be serialised as a list of numbers.
/// Progress is reported the same way the serial path reports it.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn swd_read_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    address: u32,
    length: usize,
    address_space: String,
    ap_number: u32,
    wake: String,
    clear_errors: bool,
) -> Result<tauri::ipc::Response, String> {
    let shape = flash_shape(&address_space, ap_number, &wake, clear_errors)?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    let selection = ensure_debug_selection(&state, &mut router)?;
    router.swd_identify(&selection.adapter, &selection.device_id, &shape)?;
    router.swd_power_up(&selection.adapter, &selection.device_id)?;

    // Reads are whole words, so the run is taken up to a word boundary and
    // trimmed to what was asked for afterwards. The length arrives from the
    // caller and becomes both an allocation and a byte count, so it is bounded
    // here: an unchecked value either overflows the arithmetic below or asks
    // for memory that cannot be had, and the failure would surface far from the
    // request that caused it.
    checked_read_length(length)?;
    let words = length.div_ceil(4);
    let total = words * 4;
    const CHUNK: usize = 64 * 1024;

    let mut data = Vec::with_capacity(total);
    let mut done = 0usize;
    while done < total {
        let take = CHUNK.min(total - done);
        let bytes = router
            .swd_read_words(
                &selection.adapter,
                &selection.device_id,
                address.wrapping_add(done as u32),
                take / 4,
            )
            .map_err(|error| format!("读取失败: {error}"))?;
        data.extend_from_slice(&bytes);
        done += take;
        ui.emit(UiEvent::progress("read", done as u64, total as u64));
    }

    data.truncate(length);
    log_info(&format!(
        "swd_read_chip: 0x{address:08X} read back {} bytes",
        data.len()
    ));
    Ok(tauri::ipc::Response::new(data))
}

/// Read a block of target memory over the debug port.
///
/// The address space and port number must match what identification settled on;
/// they are sent per call so no stale setting can survive a part swap.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn swd_read_memory(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    _ui: State<'_, Arc<dyn UiHost>>,
    address: u32,
    length: usize,
    address_space: String,
    ap_number: u32,
    wake: String,
    clear_errors: bool,
) -> Result<Vec<u8>, String> {
    // The same bound the bulk read applies, for the same reason: this length
    // travels to the sidecar and becomes an allocation there.
    checked_read_length(length)?;
    let shape = SwdPortShape::custom_from(&address_space, ap_number, &wake, clear_errors)?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    // The same selection the other debug commands use: it picks the adapter when
    // the caller has not, and refuses one that cannot host a debug connection.
    // Doing it here by hand would leave this the one operation that behaves
    // differently from its neighbours.
    let selection = ensure_debug_selection(&state, &mut router)?;
    // Re-identifying with the requested shape pins the adapter to it, so a
    // shape left over from an earlier part cannot be used here.
    router.swd_identify(&selection.adapter, &selection.device_id, &shape)?;
    router.swd_read_memory(&selection.adapter, &selection.device_id, address, length)
}

/// Ask the part on the selected debug adapter who it is.
#[tauri::command]
async fn swd_detect_chip(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
) -> Result<SwdIdentifyResult, String> {
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    swd_identify(state.inner(), &mut router)
}

/// Read the port shape a flash command was given.
fn flash_shape(
    address_space: &str,
    ap_number: u32,
    wake: &str,
    clear_errors: bool,
) -> Result<SwdPortShape, String> {
    SwdPortShape::custom_from(address_space, ap_number, wake, clear_errors)
}

/// Read the adapter selection a flash command was given.
///
/// The debug adapter is picked automatically when the caller has not chosen one.
/// It is only ever selectable from the plugin manager otherwise, which is not
/// where anyone looks for "the thing my programmer is plugged into".
fn ensure_debug_selection(
    state: &Mutex<AppState>,
    router: &mut HalRouter,
) -> Result<SidecarSelection, String> {
    let cached = {
        let s = state.lock().map_err(|e| e.to_string())?;
        match (s.sidecar_adapter.clone(), s.sidecar_device.clone()) {
            (Some(adapter), Some(device)) => Some((adapter, device)),
            _ => None,
        }
    };
    if let Some((adapter, device)) = cached {
        // The pair records what was opened, not whether it still is. A shutdown
        // or a reload drops every session and leaves this behind, and handing it
        // back unchanged would send every later command at a session that no
        // longer exists -- "BUSY: 会话不存在，请先 open" for the rest of the run.
        if !router.has_session(&adapter, &device) {
            log_info(&format!(
                "ensure_debug_selection: reopening {adapter} / {device}"
            ));
            router.open(&adapter, &device)?;
        }
        return Ok(SidecarSelection {
            adapter,
            device_id: device,
        });
    }

    // Nothing selected: take the first device that reports itself as one the
    // debug transport can drive.
    let find_swd = |router: &HalRouter| {
        router
            .adapters
            .iter()
            .flat_map(|adapter| {
                adapter
                    .devices
                    .iter()
                    .map(move |device| (adapter.name.clone(), device.clone()))
            })
            .find(|(_, device)| device.supports_swd())
    };

    let mut found = find_swd(router);
    if found.is_none() {
        // The device list was taken at startup. A programmer connected after
        // that is not in it, and without a fresh probe detection would keep
        // saying the adapter is missing until the application restarts.
        router.rescan();
        found = find_swd(router);
    }

    let Some((adapter, device)) = found else {
        return Err("未找到调试适配器：请确认 CH347F 已连接，且适配器插件已加载".to_string());
    };

    router.open(&adapter, &device.id)?;
    {
        let mut s = state.lock().map_err(|e| e.to_string())?;
        s.sidecar_adapter = Some(adapter.clone());
        s.sidecar_device = Some(device.id.clone());
    }
    log_info(&format!(
        "ensure_debug_selection: auto-selected {adapter} / {}",
        device.id
    ));
    Ok(SidecarSelection {
        adapter,
        device_id: device.id,
    })
}

/// Which route a family's flash has to be programmed through.
///
/// The two kinds have nothing in common beyond the entry point: an internal
/// flash is programmed through a controller the part provides, while an external
/// one is driven with serial flash commands through a bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlashRoute {
    /// Programmed through a controller the part provides.
    Internal,
    /// Serial flash commands through the part's own bridge.
    ///
    /// **Parked.** The transport for this route has only ever been exercised on
    /// one part, and what it does to a flash is not reversible, so it refuses
    /// rather than half works. The code below each branch is kept as it was and
    /// still compiled -- it is not commented out precisely so that it keeps
    /// being checked -- and re-enabling the route means returning `External`
    /// here, which is why the variant does not exist yet.
    ///
    /// Families that land here: the RP2 parts, whose flash sits behind the XIP
    /// window; internal families whose description is missing a field; and ones
    /// that name no controller, or a controller this layer cannot drive yet.
    ExternalParked,
}

/// Whether the code has a complete erase and program path for a controller.
///
/// The answer is a property of the driver, not a list of device ids: a family
/// comes through as soon as the controller it names has a register row, an erase
/// and program path, and the numbers those act on travel with the family. The
/// match below names every variant of [`Stm32Controller`], so **a new controller
/// has to be registered here**: adding one to the enum makes the match
/// non-exhaustive and the build stops until its path has been written and its
/// answer recorded in this list.
///
/// A code that names no variant is refused, which covers `0xff`: the library
/// writes it for a family that names no controller at all.
fn controller_has_flash_path(controller: u8) -> bool {
    match Stm32Controller::from_code(controller) {
        // The blocks whose register offsets, masks, erase sequencing and
        // programming step are all in the driver: F1 names its page through the
        // address register, F2 and L4 through a number in the control word, and
        // Lx erases by writing the page's first word. What differs between them
        // — the start bit, the position of the number, the completion flag, the
        // lock bits and the second key register — is read from the controller
        // rather than shared, and the capacity, bank arrangement and masks
        // travel with the family.
        Some(
            Stm32Controller::F1 | Stm32Controller::F2 | Stm32Controller::Lx | Stm32Controller::L4,
        ) => true,
        // The H7 block exposes neither a fixed start bit nor a fixed programming
        // select: each part's whole control word is assembled from positions its
        // family carries. Those positions now travel in the description this
        // layer hands to the sidecar, which requires them for a family of this
        // controller and refuses one that arrives without them by name, so an H7
        // family is driven through a word its own numbers build rather than
        // through a word with nothing to start it.
        Some(Stm32Controller::H7) => true,
        None => false,
    }
}

fn flash_route(family: &str, description: Option<&chiplib::FamilyRecord>) -> FlashRoute {
    // A description, when one reaches this point, decides on its own. Routing on
    // the series alone would send a part whose flash block has not been described
    // to the one block that has, which is how a write lands in the wrong
    // registers.
    if let Some(record) = description {
        // Two questions, both about the description that arrived: does it carry
        // every number an operation needs, and does its controller have a path
        // in this build. A family that answers yes to both is routed whichever
        // series it was filed under; `verified_on_hardware` is not part of the
        // question, because it reports a check rather than granting a route.
        let implemented = controller_has_flash_path(record.controller);
        return if record.is_complete() && implemented {
            FlashRoute::Internal
        } else {
            FlashRoute::ExternalParked
        };
    }
    // Without a description the sidecar can only build its default block, so a
    // part whose family is unknown or not yet described is refused rather than
    // written to registers nobody checked against it.
    if family.starts_with("STM32F1") {
        return FlashRoute::Internal;
    }
    // PARKED-UNTIL: a transport for the external route has been debugged on a
    // part. That is a separate piece of work from the internal route, which is
    // decided by the description above.
    FlashRoute::ExternalParked
}

/// The route an operation takes and the family description that travels with
/// it.
///
/// The description is looked up once, here, so the erase and program requests
/// that follow carry the same numbers. It stays `None` for a part the library
/// does not describe, which keeps those requests on the sidecar's default
/// register block.
struct FlashPlan {
    route: FlashRoute,
    family: Option<chiplib::FamilyRecord>,
}

/// The description an internal-flash operation carries to the sidecar.
///
/// The sidecar keeps no family table, so every number the erase and program
/// paths act on travels with the operation: the controller that selects the
/// register layout, the base those registers sit above, the programming width,
/// and the masks that report work and failure and select a page erase.
fn sidecar_family(record: &chiplib::FamilyRecord) -> upt_hal::FlashFamily {
    upt_hal::FlashFamily {
        controller: record.controller,
        regs_base: record.regs_base,
        banks: if record.two_banks() { 2 } else { 1 },
        regs_base_dual_offset: record.regs_base_dual_offset,
        block: u32::from(record.block),
        sr_bsy_mask: record.sr_bsy_mask,
        sr_error_mask: record.sr_error_mask,
        cr_page_erase: record.cr_page_erase,
        page: record.page,
        page_dual: record.page_dual,
        size_reg: record.size_reg,
        max_flash_kb: record.max_flash_kb,
        optr_reg: record.optr_reg,
        optr_dual_bit: record.optr_dual_bit,
        optr_dual_bit_small: record.optr_dual_bit_small,
        optr_dual_bit_clear: record.optr_dual_bit_clear,
        dual_above_kb: record.dual_above_kb,
        cr_bker: record.cr_bker,
        // The positions the family's control word is built from. They are read
        // only for a family whose controller assembles its own word, and a
        // family that carries none of them sends zeroes: a request for a family
        // whose controller answers with fixed bits describes no control word, so
        // it is not sent one.
        cr_start_bit: record.cr_start_bit,
        cr_page_shift: record.cr_page_shift,
        cr_completion_bit: record.cr_completion_bit,
        cr_psize: record.cr_psize,
        cr_program: record.cr_program,
        regs_key: record.regs_key,
        regs_status: record.regs_status,
        regs_control: record.regs_control,
        regs_clear: record.regs_clear,
        sector_uniform: record.sector_uniform,
        // The library files each family under its device id in hex, and the
        // sidecar names the family by that id in its log. An id it cannot read
        // as a number describes no family this path can name, and a zero is
        // then all that is left to say about it.
        device_id: u32::from_str_radix(record.device_id.trim(), 16).unwrap_or(0),
        verified_on_hardware: record.verified_on_hardware(),
    }
}

/// What an internal-flash erase or program reports back to the caller.
///
/// The message is the line the caller shows and stays exactly what it was; the
/// flag says whether the family the operation was described by has been checked
/// on a part. It is a report rather than a gate: an unverified family is erased
/// and programmed through the same sequence as a verified one, and the flag is
/// what lets the caller say which of the two it just did.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SwdFlashReport {
    message: String,
    /// Whether the family was checked on a part.
    ///
    /// False when the operation carried no description: nothing then claimed the
    /// numbers were checked, and a plain false reports that absence rather than
    /// inventing a verification nobody recorded. It is a bool rather than an
    /// `Option` because the question the caller asks is a yes/no one, and for a
    /// part nobody described the answer to "was this verified?" is no.
    verified_on_hardware: bool,
}

impl SwdFlashReport {
    /// A report for an operation that acted on `family`, when it named one.
    fn new(message: String, family: Option<&chiplib::FamilyRecord>) -> Self {
        Self {
            message,
            verified_on_hardware: family.is_some_and(|record| record.verified_on_hardware()),
        }
    }
}

/// Which route to program a part through, decided by what it answers with.
///
/// The series a caller passes in is the one a human picked out of a list, and a
/// part whose identification registers name a differently described family
/// would be programmed through the register block of the series that was
/// picked. Reading the registers here and asking the library about the device
/// id that came back makes the library decide instead. A part that answers
/// nothing keeps the caller's series, which `flash_route` then treats as not
/// described yet rather than as a licence to use the one block that is.
///
/// The description that was found comes back with the route: the operation that
/// follows carries the family's own numbers, so the sidecar does not have to
/// keep a table of its own or fall back to one family's block.
///
/// The identification read drives the sidecar through `router`, so this has to
/// be reachable while no other borrow of `router` is alive.
fn route_for(
    state: &Mutex<AppState>,
    router: &mut HalRouter,
    selection: &SidecarSelection,
    family: &str,
) -> FlashPlan {
    let description = read_id_sources(state, router, selection)
        .map(|(_, candidate, _)| format!("{candidate:X}"))
        .and_then(|device_id| {
            let guard = state.lock().ok()?;
            let library = get_lib(&guard).ok()?;
            library.family_for(&device_id).cloned()
        });
    let route = flash_route(family, description.as_ref());
    FlashPlan {
        route,
        family: description,
    }
}

/// Why a family's flash cannot be programmed yet.
fn parked_external_flash(family: &str) -> String {
    format!(
        "暂未启用：{family} 的 Flash 路径还不可用。\
         外部 Flash（RP2 的 XIP 窗口之外那片）的传输层尚未在部件上验证；\
         内部 Flash 只放行描述完整、且控制器已有擦写路径的家族，\
         缺字段的描述、未指定控制器的族、以及还没有路径的控制器都会被拒绝。"
    )
}

/// A page size that arrived from the caller, or why it cannot be used.
///
/// The span an erase or a write covers is rounded by this number, so a zero
/// would divide by it, and a page larger than a megabyte describes no part this
/// program can program.
fn checked_page_size(page_size: usize) -> Result<usize, String> {
    if page_size == 0 {
        return Err("页大小必须大于 0".to_string());
    }
    if page_size > 1024 * 1024 {
        return Err(format!("页大小 {page_size} 超过 1 MiB，不是这颗器件的页"));
    }
    Ok(page_size)
}

/// A read length that arrived from the caller, or why it cannot be served.
///
/// Both the bulk read and the memory read take a length straight from IPC and
/// turn it into an allocation and a byte count. An unchecked value either
/// overflows the arithmetic or asks for memory that cannot be had, and the
/// failure would surface far from the request that caused it.
fn checked_read_length(length: usize) -> Result<usize, String> {
    if length == 0 || length > upt_devices::target::MAX_TRANSFER_BYTES {
        return Err(format!(
            "读取长度必须在 1..={} 之间，收到 {length}",
            upt_devices::target::MAX_TRANSFER_BYTES
        ));
    }
    Ok(length)
}

#[cfg(test)]
mod read_length_tests {
    use super::checked_read_length;
    use upt_devices::target::MAX_TRANSFER_BYTES;

    #[test]
    fn a_read_length_is_bounded_at_both_ends() {
        assert!(checked_read_length(0).is_err());
        assert!(checked_read_length(1).is_ok());
        assert!(checked_read_length(3).is_ok());
        assert!(checked_read_length(MAX_TRANSFER_BYTES).is_ok());
        assert!(checked_read_length(MAX_TRANSFER_BYTES + 1).is_err());
        // The value that used to overflow the word arithmetic had to be huge
        // before it could: the bound now refuses it long before that.
        assert!(checked_read_length(usize::MAX).is_err());
    }
}

#[cfg(test)]
mod flash_route_tests {
    use super::{flash_route, FlashRoute};
    use upt_chipdb::{self as chiplib, FamilyRecord};

    /// A description with every field routing asks about present.
    ///
    /// The numbers are the F1 block's; what routing reads is that each one is
    /// there and which controller the description names. It is deliberately not
    /// marked as checked on a part: that claim is a report, and routing must not
    /// read it as a permission.
    fn described() -> FamilyRecord {
        FamilyRecord {
            device_id: "419".into(),
            controller: 0,
            flags: 0,
            page: 16384,
            page_dual: 16384,
            regs_base: 0x4002_3C00,
            regs_base_dual_offset: 0,
            size_reg: 0x1FFF_7A22,
            block: 2,
            sr_bsy_mask: 0x0001_0000,
            sr_error_mask: 0x0000_00F2,
            cr_page_erase: 0x0000_0002,
            cr_mass_erase: 0x0000_8004,
            optr_reg: 0,
            optr_dual_bit: 0,
            optr_dual_bit_small: 0,
            cr_bker: 0,
            max_flash_kb: 0,
            dual_above_kb: 0,
            optr_dual_bit_clear: false,
            sector_uniform: false,
            // The controller this description names exposes fixed bits, so the
            // family describes no control word of its own.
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

    #[test]
    fn a_family_without_a_description_routes_by_its_series_only() {
        // The generic hint means the family was never established, so the
        // registers that would be written are not known either.
        assert_eq!(flash_route("STM32", None), FlashRoute::ExternalParked);
        assert_eq!(flash_route("STM32F4xx", None), FlashRoute::ExternalParked);
        assert_eq!(flash_route("STM32F1", None), FlashRoute::Internal);

        // Everything else refuses. The RP2 parts are parked because their flash
        // sits behind a bridge nothing has been proved against; the rest because
        // no description names where their controller keeps its registers.
        assert_eq!(flash_route("RP2", None), FlashRoute::ExternalParked);
        assert_eq!(flash_route("MSPM0", None), FlashRoute::ExternalParked);
        assert_eq!(flash_route("", None), FlashRoute::ExternalParked);
    }

    #[test]
    fn a_complete_description_routes_by_its_controller() {
        // The series no longer decides: a complete description is routed even
        // from a series that was never allowed.
        assert_eq!(
            flash_route("STM32F4xx", Some(&described())),
            FlashRoute::Internal
        );
        // The F2 block's register row, erase path and program path are in the
        // driver, and the description carries every number they act on, so its
        // controller is let through. This expectation used to be
        // `ExternalParked`: the gate was written when only the F1 sequence
        // existed, and the sequence the description selects is now the F2 one.
        let mut f2 = described();
        f2.controller = 1;
        assert_eq!(flash_route("STM32F1", Some(&f2)), FlashRoute::Internal);
        // The Lx block erases by writing the page's first word and unlocks its
        // program memory with a second key register; the L4 block takes the page
        // number in its control word. Both are described by their own rows.
        let mut lx = described();
        lx.controller = 2;
        assert_eq!(flash_route("STM32L0xx", Some(&lx)), FlashRoute::Internal);
        let mut l4 = described();
        l4.controller = 3;
        assert_eq!(flash_route("STM32L4xx", Some(&l4)), FlashRoute::Internal);
        // A family that recorded a check on a part routes exactly as one that
        // did not: the claim is reported to the caller, and letting it decide
        // would make the flag a gate.
        let mut checked = described();
        checked.flags |= chiplib::FLAG_VERIFIED_ON_HARDWARE;
        assert_eq!(flash_route("STM32F1", Some(&checked)), FlashRoute::Internal);
    }

    #[test]
    fn a_description_missing_a_field_is_refused() {
        // The numbers the operation acts on are what completeness is about, and
        // a zero where a value belongs is a hole rather than a description.
        let mut incomplete = described();
        incomplete.regs_base = 0;
        assert_eq!(
            flash_route("STM32F1", Some(&incomplete)),
            FlashRoute::ExternalParked
        );
    }

    #[test]
    fn a_family_that_names_no_controller_is_refused() {
        // 0xff is what the library writes for a family that names no controller:
        // there is no layout to build, so a complete description is not enough.
        let mut unnamed = described();
        unnamed.controller = 0xff;
        assert_eq!(
            flash_route("STM32F1", Some(&unnamed)),
            FlashRoute::ExternalParked
        );
        // A code outside the set of controllers the build knows is refused for
        // the same reason, rather than mapped to a neighbour.
        let mut unknown = described();
        unknown.controller = 5;
        assert_eq!(
            flash_route("STM32F1", Some(&unknown)),
            FlashRoute::ExternalParked
        );
    }

    #[test]
    fn an_h7_description_routes_through_the_control_word_it_carries() {
        // The H7 block assembles its whole control word per part: it names no
        // fixed start bit and no fixed programming select, so what it can be
        // driven with is the positions its description carries. This expectation
        // used to be `ExternalParked` because those positions had no field to
        // travel in; now that they do, the driver's path is reachable.
        let mut h7 = described();
        h7.controller = 4;
        h7.control_encoded = true;
        h7.cr_start_bit = 7;
        h7.cr_page_shift = 8;
        h7.cr_psize = 0x30;
        h7.cr_program = 0x32;
        h7.regs_key = 0x04;
        h7.regs_status = 0x10;
        h7.regs_control = 0x0C;
        h7.regs_clear = 0x14;
        assert_eq!(flash_route("STM32H7", Some(&h7)), FlashRoute::Internal);
        // A description that claims a control word and carries none of it is
        // refused here rather than sent to a sidecar that would erase through a
        // word with nothing to start it.
        let mut incomplete = h7.clone();
        incomplete.cr_start_bit = 0;
        assert_eq!(
            flash_route("STM32H7", Some(&incomplete)),
            FlashRoute::ExternalParked
        );
    }

    #[test]
    fn the_h7_families_the_library_describes_route_internally() {
        // The routing answer for the descriptions that actually ship, read from
        // the assembled library rather than spelled out here: the four families
        // filed under the H7 controller, each carrying the positions its control
        // word is built from. A family that lost one of them would answer
        // `ExternalParked`, so this is what says the H7 path is open for the
        // parts the table describes.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/chiplib.bin");
        let library = chiplib::Chiplib::load_bin(path).expect("the assembled library loads");
        for device_id in ["450", "480", "483", "485"] {
            let record = library
                .family_for(device_id)
                .unwrap_or_else(|| panic!("family {device_id} is described"));
            assert_eq!(record.controller, 4, "family {device_id}");
            assert_eq!(
                flash_route("STM32H7", Some(record)),
                FlashRoute::Internal,
                "family {device_id}"
            );
        }
    }
}

#[cfg(test)]
mod flash_report_tests {
    use super::SwdFlashReport;
    use upt_chipdb as chiplib;

    /// A description that routes and is complete, so the only thing the result
    /// can differ in is the verification claim.
    ///
    /// Read from the assembled library rather than spelled out here: the record
    /// gains a field whenever the family table is extended, and a literal in
    /// this test would have to be edited along with it.
    fn described() -> chiplib::FamilyRecord {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/chiplib.bin");
        let library = chiplib::Chiplib::load_bin(path).expect("the assembled library loads");
        library
            .family_for("410")
            .expect("the F1 family is described")
            .clone()
    }

    #[test]
    fn an_unverified_family_is_reported_in_the_operation_result() {
        // A described family that recorded no check has to come back as
        // unverified rather than as verified by default.
        let record = described();
        let report = SwdFlashReport::new("已擦除".to_string(), Some(&record));
        assert!(!report.verified_on_hardware);
        assert_eq!(report.message, "已擦除");

        // And a description that recorded a check has to report it, or the flag
        // would answer false whatever the library carried.
        let mut checked = described();
        checked.flags |= chiplib::FLAG_VERIFIED_ON_HARDWARE;
        let report = SwdFlashReport::new("已擦除".to_string(), Some(&checked));
        assert!(report.verified_on_hardware);
    }

    #[test]
    fn an_operation_without_a_family_reports_no_verification() {
        // Nothing described the part, so nothing claimed the numbers were
        // checked. The field answers "was this verified?" with no rather than
        // leaving the caller to read a missing description as a pass.
        let report = SwdFlashReport::new("已擦除".to_string(), None);
        assert!(!report.verified_on_hardware);
    }
}

/// The cancel handle of the debug operation currently running, if one is.
pub type CancelSlot = Mutex<Option<upt_hal::CancelHandle>>;

/// Clears the cancel slot when the operation ends, however it ends.
struct CancelGuard<'a>(&'a CancelSlot);

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }
}

/// A sidecar error code, when the message starts with one.
fn sidecar_code(message: &str) -> Option<&str> {
    let (code, _) = message.split_once(':')?;
    // A code is a lower-case identifier; a Windows path such as `D:\x` must not
    // be read as one, which its upper-case drive letter already rules out.
    let looks_like_code = code
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if code.is_empty() || code.len() > 32 || !looks_like_code {
        return None;
    }
    Some(code)
}

/// The sentence a flash operation's failure is shown as.
///
/// A code the sidecar reports is branched on; anything else keeps the whole
/// message, which is what a transport or file error looks like.
fn flash_failure(action: &str, error: String) -> String {
    match sidecar_code(&error) {
        Some("cancelled") => format!("{action}已停止"),
        Some("timeout") => format!("{action}超时：侧车没有在时限内完成"),
        Some("not_open") => format!("{action}失败：会话已丢失，请重新连接"),
        Some("halt_failed") => format!("{action}失败：无法暂停芯片内核"),
        Some("program_failed") => format!("{action}失败：芯片拒绝写入这一段"),
        _ => format!("{action}失败: {error}"),
    }
}

/// Stop the debug operation that is running, if one is.
///
/// Returns whether an operation was asked to stop; that operation's own command
/// reports how it ended, with `cancelled` when this is what stopped it.
#[tauri::command]
pub fn swd_flash_cancel(cancel: State<'_, CancelSlot>) -> Result<bool, String> {
    let slot = cancel.lock().map_err(|e| e.to_string())?;
    match slot.as_ref() {
        Some(handle) => {
            handle.cancel()?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Erase the sectors covering a run of flash.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn swd_flash_erase(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    cancel: State<'_, CancelSlot>,
    address: u32,
    length: usize,
    family: String,
    page_size: usize,
    address_space: String,
    ap_number: u32,
    wake: String,
    clear_errors: bool,
) -> Result<SwdFlashReport, String> {
    let shape = flash_shape(&address_space, ap_number, &wake, clear_errors)?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    let selection = ensure_debug_selection(&state, &mut router)?;
    router.swd_identify(&selection.adapter, &selection.device_id, &shape)?;
    *cancel.lock().map_err(|e| e.to_string())? =
        router.cancel_handle(&selection.adapter, &selection.device_id);
    let _cancel_guard = CancelGuard(&cancel);

    // Decided once, here: the erase branch for the serial transport hands
    // `router` to a closure that holds it mutably until that branch ends, so a
    // decision made after the branch began could no longer read the
    // identification registers.
    let plan = route_for(&state, &mut router, &selection, &family);

    if plan.route == FlashRoute::Internal {
        // Both operations on an internal flash go through the sidecar, so the
        // erase and the write that follows it share one implementation and can
        // be checked together.
        //
        // One request for the whole range: the sidecar reports each page while
        // it erases, so the loop that used to live here only added a stop and a
        // reset of the part per chunk.
        let description = plan.family.as_ref().map(sidecar_family);
        let page = checked_page_size(page_size)?;
        if length > upt_devices::target::MAX_TRANSFER_BYTES {
            return Err(format!(
                "擦除长度 {length} 超过单次上限 {}",
                upt_devices::target::MAX_TRANSFER_BYTES
            ));
        }
        router
            .swd_erase_internal_with_progress(
                &selection.adapter,
                &selection.device_id,
                address,
                length,
                page,
                description.as_ref(),
                &mut |done, total| {
                    ui.emit(UiEvent::progress("erase", done as u64, total as u64));
                },
            )
            .map_err(|error| flash_failure("擦除", error))?;
        return Ok(SwdFlashReport::new(
            format!("已擦除 {length} 字节，从 0x{address:08X} 起"),
            plan.family.as_ref(),
        ));
    }

    // PARKED-UNTIL: the external route. Everything below is kept as it was and
    // still compiled, so it keeps being checked; it is reached only once
    // `flash_route` stops answering `ExternalParked`. Commenting it out instead
    // would mean it silently stopped being verified.
    if plan.route == FlashRoute::ExternalParked {
        return Err(parked_external_flash(&family));
    }

    let internal = address.wrapping_sub(RP2350_XIP_BASE);
    let mut bridge = |tx: &[u8], dummy: usize, rx: usize| {
        router
            .swd_spi_transfer(&selection.adapter, &selection.device_id, tx, dummy, rx)
            .map_err(|error| upt_devices::swd::SwdError::new("spi transfer", error))
    };
    let mut flash = SerialFlash::new(&mut bridge);
    flash
        .erase_range(internal, length, &mut |done, total| {
            ui.emit(UiEvent::progress("erase", done as u64, total as u64));
        })
        .map_err(|error| format!("擦除失败: {error}"))?;
    Ok(SwdFlashReport::new(
        format!("已擦除 0x{address:08X} 起 {length} 字节"),
        plan.family.as_ref(),
    ))
}

/// Program a firmware image into flash.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn swd_flash_write(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    cancel: State<'_, CancelSlot>,
    address: u32,
    path: String,
    family: String,
    page_size: usize,
    address_space: String,
    ap_number: u32,
    wake: String,
    clear_errors: bool,
) -> Result<SwdFlashReport, String> {
    let (bytes, _format) = firmware::load_firmware_file(&path)?;
    if bytes.is_empty() {
        return Err("固件文件是空的".to_string());
    }

    let shape = flash_shape(&address_space, ap_number, &wake, clear_errors)?;
    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    let selection = ensure_debug_selection(&state, &mut router)?;
    router.swd_identify(&selection.adapter, &selection.device_id, &shape)?;
    *cancel.lock().map_err(|e| e.to_string())? =
        router.cancel_handle(&selection.adapter, &selection.device_id);
    let _cancel_guard = CancelGuard(&cancel);

    // Decided once, before the branch below reads `router`: the serial branch
    // takes `router` into a closure for the rest of its scope, so the
    // identification registers cannot be read from inside either branch without
    // borrowing `router` while the closure still holds it.
    let plan = route_for(&state, &mut router, &selection, &family);

    if plan.route == FlashRoute::Internal {
        // Programming an internal flash means writing one halfword at a time,
        // which the debugger cannot do: this adapter's access port truncates
        // every address to a four byte boundary. The part's own core can, so the
        // write is done by a routine placed in its memory.
        // The write is one request too: the sidecar reports each programming
        // step while the part runs its routine, so the caller no longer splits
        // the image to make the bar move.
        let description = plan.family.as_ref().map(sidecar_family);
        let page = checked_page_size(page_size)?;
        // Programming can only clear bits, so a location that already holds data
        // refuses the new value and the controller answers with a programming
        // error. The span being written is erased first, in one request: the
        // sidecar reports each page while it erases.
        let span = bytes.len().div_ceil(page) * page;
        if span > upt_devices::target::MAX_TRANSFER_BYTES {
            return Err(format!(
                "写入范围 {span} 超过单次上限 {}",
                upt_devices::target::MAX_TRANSFER_BYTES
            ));
        }
        address
            .checked_add(span as u32)
            .ok_or_else(|| "写入范围超出地址空间".to_string())?;
        router
            .swd_erase_internal_with_progress(
                &selection.adapter,
                &selection.device_id,
                address,
                span,
                page,
                description.as_ref(),
                &mut |done, total| {
                    ui.emit(UiEvent::progress("erase", done as u64, total as u64));
                },
            )
            .map_err(|error| flash_failure("写入前擦除", error))?;
        let total = bytes.len();
        router
            .swd_program_internal_with_progress(
                &selection.adapter,
                &selection.device_id,
                address,
                &bytes,
                page,
                description.as_ref(),
                &mut |done, total| {
                    ui.emit(UiEvent::progress("write", done as u64, total as u64));
                },
            )
            .map_err(|error| flash_failure("写入", error))?;
        return Ok(SwdFlashReport::new(
            format!("已写入 {total} 字节到 0x{address:08X}"),
            plan.family.as_ref(),
        ));
    }

    {
        let mut bridge = |tx: &[u8], dummy: usize, rx: usize| {
            router
                .swd_spi_transfer(&selection.adapter, &selection.device_id, tx, dummy, rx)
                .map_err(|error| upt_devices::swd::SwdError::new("spi transfer", error))
        };
        // PARKED-UNTIL: the external route. Everything below is kept as it was and
        // still compiled, so it keeps being checked; it is reached only once
        // `flash_route` stops answering `ExternalParked`. Commenting it out instead
        // would mean it silently stopped being verified.
        if plan.route == FlashRoute::ExternalParked {
            return Err(parked_external_flash(&family));
        }

        let internal = address.wrapping_sub(RP2350_XIP_BASE);
        let mut flash = SerialFlash::new(&mut bridge);
        flash
            .program(internal, &bytes, &mut |done, total| {
                ui.emit(UiEvent::progress("write", done as u64, total as u64));
            })
            .map_err(|error| flash_failure("写入", error.to_string()))?;
    }
    Ok(SwdFlashReport::new(
        format!("已写入 {} 字节到 0x{address:08X}", bytes.len()),
        plan.family.as_ref(),
    ))
}

/// Compare flash against a firmware image without changing anything.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn swd_flash_verify(
    state: State<'_, Mutex<AppState>>,
    router_state: State<'_, Mutex<HalRouter>>,
    ui: State<'_, Arc<dyn UiHost>>,
    address: u32,
    path: String,
    family: String,
    page_size: usize,
    address_space: String,
    ap_number: u32,
    wake: String,
    clear_errors: bool,
) -> Result<String, String> {
    let (bytes, _format) = firmware::load_firmware_file(&path)?;

    let shape = flash_shape(&address_space, ap_number, &wake, clear_errors)?;
    // Both kinds are read back the same way, so neither of these matters here.
    let _ = (family, page_size);

    let mut router = router_state.lock().map_err(|e| e.to_string())?;
    let selection = ensure_debug_selection(&state, &mut router)?;
    router.swd_identify(&selection.adapter, &selection.device_id, &shape)?;

    // Both kinds are read back the same way: their flash appears in the address
    // space once programming is done, so the comparison does not care how it got
    // there. The bulk read is used rather than the per-word one, which costs
    // seven exchanges a word and would take hours on a whole part.
    //
    // The run is taken in chunks rather than in one call so the comparison can
    // report progress while it runs: a whole image otherwise travels back as a
    // single response and the bar only moves once, at the end. The last chunk is
    // rounded up to a whole word because that is what a read returns; the excess
    // is trimmed below.
    let total = bytes.len();
    const CHUNK: usize = 64 * 1024;
    let mut read_back = Vec::with_capacity(total);
    let mut done = 0usize;
    while done < total {
        let take = CHUNK.min(total - done);
        let chunk = router
            .swd_read_words(
                &selection.adapter,
                &selection.device_id,
                address.wrapping_add(done as u32),
                take.div_ceil(4),
            )
            .map_err(|error| format!("校验读取失败: {error}"))?;
        read_back.extend_from_slice(&chunk);
        done += take;
        ui.emit(UiEvent::progress("verify", done as u64, total as u64));
    }
    read_back.truncate(bytes.len());

    if read_back.len() != bytes.len() {
        return Err(format!(
            "校验失败: 读到 {} 字节，期望 {}",
            read_back.len(),
            bytes.len()
        ));
    }
    match read_back.iter().zip(&bytes).position(|(a, b)| a != b) {
        None => Ok(format!("校验通过: {} 字节完全一致", bytes.len())),
        Some(at) => Err(format!(
            "校验失败: 偏移 0x{at:X} 读到 {:02X}，期望 {:02X}",
            read_back[at], bytes[at]
        )),
    }
}
/// Where the external flash of the RP2350 appears in the address space.
const RP2350_XIP_BASE: u32 = 0x1000_0000;

/// Attach every UI command to a Tauri builder. Keeping this function next
/// to the command definitions avoids exposing the command wrapper macros.
pub fn attach_handler(builder: tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry> {
    builder.invoke_handler(tauri::generate_handler![
        load_chip_lib,
        initialize,
        connect_serprog,
        scan_programmers,
        detect_chip,
        nor_wp_status,
        nor_wp_disable,
        scan_bad_blocks,
        read_nand_uid,
        read_nand_param_page,
        read_nand_bbm_lut,
        read_nand_otp_page,
        get_nand_ecc,
        set_nand_ecc,
        read_at45_page_mode,
        set_at45_page_mode,
        chip_erase,
        blank_check,
        read_chip,
        write_chip,
        verify_chip,
        get_chip_types,
        get_chip_vendors,
        get_chip_models,
        get_chip_info,
        get_chip_lib_stats,
        open_external_url,
        convert_chip_lib,
        import_chip_db,
        open_file_dialog,
        save_file_dialog,
        read_file,
        load_firmware_file,
        write_file,
        force_close_window,
        set_operation_running,
        load_settings,
        save_settings,
        plugin_list,
        plugin_builtin_modules,
        plugin_enable,
        plugin_disable,
        sidecar_adapters,
        sidecar_open,
        sidecar_select,
        sidecar_unselect,
        sidecar_close,
        sidecar_read_id,
        sidecar_spi_transact,
        sidecar_errors,
        sidecar_shutdown,
        sidecar_erase,
        sidecar_read,
        sidecar_write,
        sidecar_verify,
        swd_detect_chip,
        swd_read_chip,
        swd_read_memory,
        swd_flash_erase,
        swd_flash_write,
        swd_flash_cancel,
        swd_flash_verify,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- percent_decode ---------------------------------------------------

    #[test]
    fn percent_decode_round_trips_a_chinese_path() {
        // encodeURIComponent("D:\\下载\\测试.bin")
        let encoded = "D%3A%5C%E4%B8%8B%E8%BD%BD%5C%E6%B5%8B%E8%AF%95.bin";
        assert_eq!(percent_decode(encoded).unwrap(), "D:\\下载\\测试.bin");
    }

    #[test]
    fn percent_decode_keeps_literal_percents() {
        // encodeURIComponent escapes a literal '%' as %25, so a round trip must
        // restore it rather than reading it as the start of another escape.
        assert_eq!(percent_decode("50%25.bin").unwrap(), "50%.bin");
    }

    #[test]
    fn percent_decode_leaves_unreserved_characters_alone() {
        // encodeURIComponent does not escape these; the decoder must not either.
        assert_eq!(
            percent_decode("a-b_c.d~e!f*g'h(i).bin").unwrap(),
            "a-b_c.d~e!f*g'h(i).bin"
        );
    }

    #[test]
    fn percent_decode_rejects_malformed_escapes() {
        assert!(percent_decode("abc%").is_err()); // truncated
        assert!(percent_decode("abc%2").is_err()); // one nibble short
        assert!(percent_decode("abc%zz").is_err()); // not hexadecimal
    }

    #[test]
    fn percent_decode_rejects_invalid_utf8() {
        // A lone 0xFF byte cannot be part of a UTF-8 path.
        assert!(percent_decode("%FF").is_err());
    }

    // ---- firmware envelope ------------------------------------------------

    #[test]
    fn envelope_carries_format_then_bytes() {
        let image: Vec<u8> = (0..=255u8).collect();
        let envelope = encode_firmware_envelope("Intel HEX", &image).unwrap();

        let name_len = envelope[0] as usize;
        assert_eq!(&envelope[1..1 + name_len], b"Intel HEX");
        assert_eq!(&envelope[1 + name_len..], image.as_slice());
    }

    #[test]
    fn envelope_with_empty_image_is_just_the_header() {
        assert_eq!(
            encode_firmware_envelope("UF2", b"").unwrap(),
            [3u8, b'U', b'F', b'2']
        );
    }

    #[test]
    fn envelope_accepts_a_255_byte_format_name() {
        let name = "x".repeat(255);
        let envelope = encode_firmware_envelope(&name, b"data").unwrap();
        assert_eq!(envelope[0], 255);
        assert_eq!(envelope.len(), 1 + 255 + 4);
    }

    #[test]
    fn envelope_rejects_a_longer_format_name() {
        let name = "x".repeat(256);
        assert!(encode_firmware_envelope(&name, b"data").is_err());
    }
}
