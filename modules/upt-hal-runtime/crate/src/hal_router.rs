//! HAL routing layer over sidecar adapter plugins.
//!
//! This module is intentionally Tauri-free. It turns the in-memory plugin
//! registry ([`upt_plugin::PluginManager`]) into live sidecar adapter
//! sessions and routes HAL operations such as SPI transactions to the
//! matching adapter.

use crate::upt_hal::{self, FlashFamily, SidecarClient, SidecarDevice, SwdPortShape};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use upt_plugin::{LoadedPlugin, PluginKind, PluginManager};

/// A successfully spawned and probed sidecar adapter plugin.
pub struct LoadedAdapter {
    pub name: String,
    pub path: PathBuf,
    pub client: SidecarClient,
    pub devices: Vec<SidecarDevice>,
}

/// An open session between a HAL client and an adapter device.
pub struct AdapterSession {
    pub adapter: String,
    pub device_id: String,
    pub session_id: String,
}

/// Adapter + device pair selected for a sidecar-backed chip operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarSelection {
    pub adapter: String,
    pub device_id: String,
}

/// Runtime HAL router: adapters, open sessions, and the per-adapter error
/// log.
pub struct HalRouter {
    pub adapters: Vec<LoadedAdapter>,
    pub sessions: Vec<AdapterSession>,
    pub errors: Vec<(String, String)>,
}

/// Resolve the executable for an adapter plugin.
///
/// The package-local path is authoritative. Built-in plugin packages may keep
/// only a manifest in the source tree and rely on the binary being copied into
/// the package before bundling; in a debug checkout the same binary is found
/// under `target/debug/` so `npm run dev` works without manual copying.
fn resolve_adapter_entry(loaded: &LoadedPlugin, app_root: &Path) -> Option<PathBuf> {
    let entry = PathBuf::from(&loaded.manifest.entry);
    let file_name = entry.file_name().map(Path::new);

    let mut candidates = vec![loaded.path.join(&entry)];
    if cfg!(windows) {
        candidates.push(loaded.path.join(entry.clone().with_extension("exe")));
    }

    if loaded.builtin {
        if let Some(file_name) = file_name {
            let mut bundle_candidates = vec![
                app_root.join("sidecars").join(file_name),
                app_root.join("target").join("debug").join(file_name),
                app_root.join("target").join("release").join(file_name),
            ];
            if cfg!(windows) {
                bundle_candidates.push(
                    app_root
                        .join("sidecars")
                        .join(format!("{}.exe", file_name.to_string_lossy())),
                );
                bundle_candidates.push(
                    app_root
                        .join("target")
                        .join("debug")
                        .join(format!("{}.exe", file_name.to_string_lossy())),
                );
                bundle_candidates.push(
                    app_root
                        .join("target")
                        .join("release")
                        .join(format!("{}.exe", file_name.to_string_lossy())),
                );
            }
            candidates.extend(bundle_candidates);
        }
    }

    candidates.into_iter().find(|candidate| candidate.is_file())
}

impl HalRouter {
    /// Spawn every enabled adapter plugin and probe its devices.
    ///
    /// Per-adapter failures (missing entry, spawn failure, handshake failure,
    /// probe failure) are recorded in [`HalRouter::errors`] and skipped; they
    /// never abort the whole startup.
    pub fn start(manager: &mut PluginManager, app_root: &Path) -> Self {
        let mut adapters = Vec::new();
        let mut errors = Vec::new();

        for loaded in &manager.plugins {
            if loaded.manifest.kind != PluginKind::Adapter || !loaded.enabled {
                continue;
            }
            // `entry = "builtin"` marks compile-time built-in L1 modules such
            // as upt.hal: they live inside the main binary and are not
            // sidecar processes, so the router must not try to spawn them.
            if loaded.manifest.entry == "builtin" {
                continue;
            }

            let entry_path = match resolve_adapter_entry(loaded, app_root) {
                Some(path) => path,
                None => {
                    errors.push((
                        loaded.manifest.name.clone(),
                        format!(
                            "adapter entry does not exist: {} (package dir: {})",
                            loaded.manifest.entry,
                            loaded.path.display()
                        ),
                    ));
                    continue;
                }
            };
            if !entry_path.is_file() {
                errors.push((
                    loaded.manifest.name.clone(),
                    format!("adapter entry is not a file: {}", entry_path.display()),
                ));
                continue;
            }

            let program = entry_path.as_os_str().to_str().unwrap_or("");
            match upt_hal::spawn_sidecar(
                program,
                &[],
                &loaded.manifest.name,
                &loaded.manifest.version.to_string(),
                &loaded.manifest.capabilities,
            ) {
                Ok(mut client) => match client.probe() {
                    Ok(devices) => adapters.push(LoadedAdapter {
                        name: loaded.manifest.name.clone(),
                        path: entry_path,
                        client,
                        devices,
                    }),
                    Err(e) => {
                        errors.push((loaded.manifest.name.clone(), format!("probe failed: {e}")))
                    }
                },
                Err(e) => errors.push((loaded.manifest.name.clone(), e)),
            }
        }

        Self {
            adapters,
            sessions: Vec::new(),
            errors,
        }
    }

    /// Clone the current adapter -> devices map.
    pub fn adapter_devices(&self) -> Vec<(String, Vec<SidecarDevice>)> {
        self.adapters
            .iter()
            .map(|adapter| (adapter.name.clone(), adapter.devices.clone()))
            .collect()
    }

    /// Ask every adapter to list its devices again.
    ///
    /// The list is taken once at startup, so a programmer plugged in afterwards
    /// would stay invisible for the rest of the run. A probe only enumerates:
    /// it opens no device and changes nothing on the bus.
    pub fn rescan(&mut self) {
        for adapter in &mut self.adapters {
            match adapter.client.probe() {
                Ok(devices) => adapter.devices = devices,
                Err(error) => {
                    eprintln!("[hal_router] probe '{}' failed: {error}", adapter.name)
                }
            }
        }
    }

    /// Rescan when some adapter is showing no devices at all.
    pub fn rescan_if_empty(&mut self) {
        if self
            .adapters
            .iter()
            .any(|adapter| adapter.devices.is_empty())
        {
            self.rescan();
        }
    }

    /// Open a session on an adapter device.
    ///
    /// If a session for the same adapter and device is already open it is
    /// reused as-is. If the adapter has another active session it is closed
    /// best-effort first, then a new sidecar session is opened for the
    /// requested device.
    pub fn open(&mut self, adapter_name: &str, device_id: &str) -> Result<String, String> {
        if let Some(session) = self
            .sessions
            .iter()
            .find(|s| s.adapter == adapter_name && s.device_id == device_id)
        {
            return Ok(session.session_id.clone());
        }

        if let Some(index) = self.sessions.iter().position(|s| s.adapter == adapter_name) {
            let existing_device_id = self.sessions[index].device_id.clone();
            let _ = self.close(adapter_name, &existing_device_id);
        }

        let adapter = self
            .adapters
            .iter_mut()
            .find(|adapter| adapter.name == adapter_name)
            .ok_or_else(|| format!("unknown adapter '{adapter_name}'"))?;

        let session_id = adapter.client.open(device_id)?;
        self.sessions.push(AdapterSession {
            adapter: adapter_name.to_string(),
            device_id: device_id.to_string(),
            session_id: session_id.clone(),
        });
        Ok(session_id)
    }

    /// Close the session for `(adapter_name, device_id)`.
    ///
    /// The sidecar session is closed best-effort (errors are recorded in
    /// [`HalRouter::errors`]) and the local session is removed. A missing
    /// session is the only error returned.
    pub fn close(&mut self, adapter_name: &str, device_id: &str) -> Result<(), String> {
        let Some(index) = self
            .sessions
            .iter()
            .position(|s| s.adapter == adapter_name && s.device_id == device_id)
        else {
            return Err("BUSY: 会话不存在，请先 open".to_string());
        };

        let session = self.sessions.remove(index);
        if let Some(adapter) = self
            .adapters
            .iter_mut()
            .find(|adapter| adapter.name == adapter_name)
        {
            if let Err(e) = adapter.client.close(&session.session_id) {
                self.errors
                    .push((adapter_name.to_string(), format!("close failed: {e}")));
            }
        }
        Ok(())
    }

    /// Whether a session for this adapter and device is currently open.
    ///
    /// A stored adapter/device pair is a record of what was open, not proof it
    /// still is: [`HalRouter::shutdown`] drops every session. Callers that keep
    /// such a pair have to ask before routing to it.
    pub fn has_session(&self, adapter_name: &str, device_id: &str) -> bool {
        self.sessions
            .iter()
            .any(|s| s.adapter == adapter_name && s.device_id == device_id)
    }

    /// Route an SPI full-duplex transaction to an open adapter session.
    pub fn spi_transact(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        write: &[u8],
        read_len: usize,
    ) -> Result<Vec<u8>, String> {
        let session_id = self
            .sessions
            .iter()
            .find(|s| s.adapter == adapter_name && s.device_id == device_id)
            .map(|s| s.session_id.clone())
            .ok_or_else(|| "BUSY: 会话不存在，请先 open".to_string())?;

        let adapter = self
            .adapters
            .iter_mut()
            .find(|adapter| adapter.name == adapter_name)
            .ok_or_else(|| format!("unknown adapter '{adapter_name}'"))?;

        adapter.client.spi_transact(&session_id, write, read_len)
    }

    // -- debug path --------------------------------------------------------

    fn swd_client(
        &mut self,
        adapter_name: &str,
        device_id: &str,
    ) -> Result<(&mut SidecarClient, String), String> {
        let session_id = self
            .sessions
            .iter()
            .find(|s| s.adapter == adapter_name && s.device_id == device_id)
            .map(|s| s.session_id.clone())
            .ok_or_else(|| "BUSY: 会话不存在，请先 open".to_string())?;

        let adapter = self
            .adapters
            .iter_mut()
            .find(|adapter| adapter.name == adapter_name)
            .ok_or_else(|| format!("unknown adapter '{adapter_name}'"))?;

        Ok((&mut adapter.client, session_id))
    }

    /// A handle that can stop the operation this session is running.
    ///
    /// It does not borrow the client, so a caller can keep it across a long
    /// operation and use it from another task.
    pub fn cancel_handle(
        &mut self,
        adapter_name: &str,
        device_id: &str,
    ) -> Option<crate::upt_hal::CancelHandle> {
        let (client, _session) = self.swd_client(adapter_name, device_id).ok()?;
        client.cancel_handle()
    }

    /// Put a debug-capable adapter into debug mode at the given clock divider.
    pub fn swd_enter(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        divider: u16,
    ) -> Result<(), String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_enter(&session_id, divider)
    }

    /// Read the port identification word for one port shape.
    pub fn swd_identify(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        shape: &SwdPortShape,
    ) -> Result<u32, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_identify(&session_id, shape)
    }

    /// Power both debug domains and clear any latched error.
    pub fn swd_power_up(&mut self, adapter_name: &str, device_id: &str) -> Result<(), String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_power_up(&session_id)
    }

    /// Read one word of target memory.
    pub fn swd_read_word(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
    ) -> Result<u32, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_read_word(&session_id, address)
    }

    /// Write one word of target memory.
    pub fn swd_write_word(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        value: u32,
    ) -> Result<(), String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_write_word(&session_id, address, value)
    }

    /// Read a run of words as little-endian bytes.
    pub fn swd_read_memory(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        length: usize,
    ) -> Result<Vec<u8>, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_read_memory(&session_id, address, length)
    }

    /// Read a run of words with several travelling in one packet.
    pub fn swd_read_words(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        count: usize,
    ) -> Result<Vec<u8>, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_read_words(&session_id, address, count)
    }

    /// Erase pages of an internal flash.
    ///
    /// `family` is the description the caller read from the library; the
    /// sidecar builds its register block from it. Without one the sidecar keeps
    /// its default block.
    pub fn swd_erase_internal(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        length: usize,
        page_size: usize,
        family: Option<&FlashFamily>,
    ) -> Result<usize, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_erase_internal(&session_id, address, length, page_size, family)
    }

    /// Program an internal flash, with the part doing the writing.
    pub fn swd_program_internal(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        data: &[u8],
        page_size: usize,
        family: Option<&FlashFamily>,
    ) -> Result<usize, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_program_internal(&session_id, address, data, page_size, family)
    }

    /// Erase pages, reporting each page as it completes.
    #[allow(clippy::too_many_arguments)] // each argument is one parameter of the operation
    pub fn swd_erase_internal_with_progress(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        length: usize,
        page_size: usize,
        family: Option<&FlashFamily>,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_erase_internal_with_progress(
            &session_id,
            address,
            length,
            page_size,
            family,
            on_progress,
        )
    }

    /// Program a run, reporting each step as it completes.
    #[allow(clippy::too_many_arguments)] // each argument is one parameter of the operation
    pub fn swd_program_internal_with_progress(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        address: u32,
        data: &[u8],
        page_size: usize,
        family: Option<&FlashFamily>,
        on_progress: &mut dyn FnMut(usize, usize),
    ) -> Result<usize, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_program_internal_with_progress(
            &session_id,
            address,
            data,
            page_size,
            family,
            on_progress,
        )
    }

    /// Move bytes through the target's own SPI bridge.
    pub fn swd_spi_transfer(
        &mut self,
        adapter_name: &str,
        device_id: &str,
        tx: &[u8],
        dummy_len: usize,
        rx_len: usize,
    ) -> Result<Vec<u8>, String> {
        let (client, session_id) = self.swd_client(adapter_name, device_id)?;
        client.swd_spi_transfer(&session_id, tx, dummy_len, rx_len)
    }

    /// Close every open session best-effort, drop all clients (dropping
    /// `ChildTransport` kills the sidecar child processes) and clear the
    /// adapter/session vectors.
    pub fn shutdown(&mut self) {
        let sessions = std::mem::take(&mut self.sessions);
        for session in sessions {
            if let Some(adapter) = self
                .adapters
                .iter_mut()
                .find(|adapter| adapter.name == session.adapter)
            {
                if let Err(e) = adapter.client.close(&session.session_id) {
                    self.errors.push((
                        session.adapter.clone(),
                        format!("shutdown close failed: {e}"),
                    ));
                }
            }
        }

        self.adapters.clear();
        self.sessions.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "uniprog-hal-router-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(name: &str, entry: &str) -> String {
        format!(
            r#"
[package]
name = "{name}"
version = "1.0.0"
plugin_api = 1
kind = "adapter"
layer = "cold"
entry = "{entry}"
provider = "builtin"

[dependencies]

[permissions]

[capabilities]
"#
        )
    }

    #[test]
    fn resolves_package_local_entry_with_exe_suffix_on_windows() {
        let root = test_root("package-entry");
        let plugin_dir = root
            .join("plugins")
            .join("builtin")
            .join("upt.adapter.test");
        fs::create_dir_all(&plugin_dir).unwrap();
        let exe_name = if cfg!(windows) { "tool.exe" } else { "tool" };
        fs::write(plugin_dir.join(exe_name), b"x").unwrap();
        fs::write(
            plugin_dir.join("unipkg.toml"),
            manifest("upt.adapter.test", "tool"),
        )
        .unwrap();

        let manager = PluginManager::load(&root);
        let loaded = &manager.plugins[0];
        let resolved = resolve_adapter_entry(loaded, &root).expect("entry should resolve");
        assert_eq!(resolved, plugin_dir.join(exe_name));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_entry_falls_back_to_app_sidecars_directory() {
        let root = test_root("sidecars-fallback");
        let plugin_dir = root
            .join("plugins")
            .join("builtin")
            .join("upt.adapter.test");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("unipkg.toml"),
            manifest("upt.adapter.test", "missing-tool"),
        )
        .unwrap();

        let sidecars = root.join("sidecars");
        fs::create_dir_all(&sidecars).unwrap();
        let exe_name = if cfg!(windows) {
            "missing-tool.exe"
        } else {
            "missing-tool"
        };
        fs::write(sidecars.join(exe_name), b"x").unwrap();

        let manager = PluginManager::load(&root);
        let loaded = &manager.plugins[0];
        let resolved = resolve_adapter_entry(loaded, &root).expect("fallback should resolve");
        assert_eq!(resolved, sidecars.join(exe_name));

        let _ = fs::remove_dir_all(&root);
    }
}
