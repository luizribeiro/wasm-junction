use std::collections::{HashMap, HashSet};
#[cfg(feature = "wasi-http")]
use std::sync::Arc;

use wasm_junction_core::Val;
#[cfg(feature = "wasi-http")]
use wasm_junction_core::WasiHttpSettings;
use wasmtime::component::{Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
#[cfg(feature = "wasi-http")]
use wasmtime_wasi_http::WasiHttpCtx;

use crate::engine::StoreData;

mod gates;
#[cfg(feature = "wasi-http")]
mod http_connect;
#[cfg(feature = "wasi-http")]
mod http_hooks;
mod trampoline;

#[cfg(feature = "wasi-http")]
use http_hooks::HttpHooks;

pub(crate) const STATIC_STREAM_INTERFACES: &[&str] = gates::STATIC_STREAM_INTERFACES;

#[cfg(feature = "wasi-p3")]
pub(crate) fn drop_owned_resource(
    store: &mut StoreData,
    resource: &wasm_junction_core::Resource,
) -> wasmtime::Result<bool> {
    gates::drop_owned_resource(store, resource)
}

pub(crate) struct WasiState {
    pub(crate) context: WasiCtx,
    pub(crate) table: ResourceTable,
    #[cfg(feature = "wasi-http")]
    pub(crate) http: WasiHttpCtx,
    #[cfg(feature = "wasi-http")]
    pub(crate) http_hooks: HttpHooks,
    channels: HashSet<u32>,
    descriptor_guest_paths: HashMap<u32, String>,
    directory_stream_guest_paths: HashMap<u32, String>,
    handle_contexts: HashMap<u32, Val>,
    socket_local_addresses: HashMap<u32, Val>,
}

impl WasiState {
    pub(crate) fn new(context: WasiCtx) -> Self {
        Self {
            context,
            table: ResourceTable::new(),
            #[cfg(feature = "wasi-http")]
            http: WasiHttpCtx::new(),
            #[cfg(feature = "wasi-http")]
            http_hooks: HttpHooks::default(),
            channels: HashSet::new(),
            descriptor_guest_paths: HashMap::new(),
            directory_stream_guest_paths: HashMap::new(),
            handle_contexts: HashMap::new(),
            socket_local_addresses: HashMap::new(),
        }
    }

    /// Applies the settings of the component's outgoing HTTP link.
    #[cfg(feature = "wasi-http")]
    pub(crate) fn with_http(mut self, settings: Arc<WasiHttpSettings>) -> Self {
        self.http_hooks = HttpHooks::new(settings);
        self
    }

    pub(crate) fn open_channel(&mut self, id: u32) -> bool {
        self.channels.insert(id)
    }

    pub(crate) fn close_channel(&mut self, id: u32) -> bool {
        self.channels.remove(&id)
    }

    pub(crate) fn set_descriptor_guest_path(&mut self, id: u32, guest_path: String) {
        self.descriptor_guest_paths.insert(id, guest_path);
    }

    pub(crate) fn descriptor_guest_path(&self, id: u32) -> Option<&str> {
        self.descriptor_guest_paths.get(&id).map(String::as_str)
    }

    pub(crate) fn remove_descriptor_guest_path(&mut self, id: u32) {
        self.descriptor_guest_paths.remove(&id);
    }

    pub(crate) fn set_directory_stream_guest_path(&mut self, id: u32, guest_path: String) {
        self.directory_stream_guest_paths.insert(id, guest_path);
    }

    pub(crate) fn directory_stream_guest_path(&self, id: u32) -> Option<&str> {
        self.directory_stream_guest_paths
            .get(&id)
            .map(String::as_str)
    }

    pub(crate) fn remove_directory_stream_guest_path(&mut self, id: u32) {
        self.directory_stream_guest_paths.remove(&id);
    }

    pub(crate) fn set_handle_context(&mut self, id: u32, context: Val) {
        self.handle_contexts.insert(id, context);
    }

    pub(crate) fn handle_context(&self, id: u32) -> Option<&Val> {
        self.handle_contexts.get(&id)
    }

    pub(crate) fn remove_handle_context(&mut self, id: u32) {
        self.handle_contexts.remove(&id);
        self.socket_local_addresses.remove(&id);
    }

    pub(crate) fn set_socket_local_address(&mut self, id: u32, address: Val) {
        self.socket_local_addresses.insert(id, address.clone());
        self.set_handle_context(id, address);
    }

    pub(crate) fn use_socket_local_address(&mut self, id: u32) -> bool {
        let Some(address) = self.socket_local_addresses.get(&id).cloned() else {
            return false;
        };
        self.set_handle_context(id, address);
        true
    }
}

impl WasiView for WasiState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.context,
            table: &mut self.table,
        }
    }
}

pub(crate) fn add_gates(linker: &mut Linker<StoreData>) -> wasmtime::Result<()> {
    gates::add_environment(linker)?;
    gates::add_exit(linker)?;
    gates::add_terminal(linker)?;
    gates::add_wall_clock(linker)?;
    gates::add_monotonic_clock(linker)?;
    gates::add_stdio(linker)?;
    gates::add_random(linker)?;
    gates::add_poll(linker)?;
    gates::add_streams(linker)?;
    gates::add_error(linker)?;
    gates::add_filesystem(linker)?;
    gates::add_sockets(linker)?;
    #[cfg(feature = "wasi-p3")]
    gates::add_p3(linker)?;
    #[cfg(feature = "wasi-http")]
    gates::add_http(linker)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use wasmtime_wasi::WasiCtxBuilder;

    use super::WasiState;

    #[test]
    fn channels_open_once_and_close_once() {
        let mut state = WasiState::new(WasiCtxBuilder::new().build());
        assert!(state.open_channel(7));
        assert!(!state.open_channel(7));
        assert!(state.close_channel(7));
        assert!(!state.close_channel(7));
    }

    #[test]
    #[cfg(feature = "wasi-p3")]
    fn concurrent_p3_gates_register() {
        crate::WasmtimeEngine::new().unwrap();
    }
}
