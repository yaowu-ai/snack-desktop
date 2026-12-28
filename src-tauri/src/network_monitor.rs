use tauri::{AppHandle, Emitter, WebviewWindow};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkStatus {
    Unknown,
    Online,
    Offline,
}

impl NetworkStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Online => "online",
            Self::Offline => "offline",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetworkSnapshot {
    pub(crate) status: NetworkStatus,
    pub(crate) revision: u64,
}

impl Default for NetworkSnapshot {
    fn default() -> Self {
        Self {
            status: NetworkStatus::Unknown,
            revision: 0,
        }
    }
}

pub(crate) struct NetworkMonitor {
    rx: watch::Receiver<NetworkSnapshot>,
    _inner: PlatformMonitor,
}

impl NetworkMonitor {
    /// Starts an asynchronous OS-level network monitor without blocking the caller.
    ///
    /// - macOS: `NWPathMonitor` (Network.framework) on a background serial dispatch queue.
    /// - Windows: `NotifyRouteChange2` + `NotifyIpInterfaceChange` + physical adapter/route check.
    pub(crate) fn start() -> Self {
        let (tx, rx) = watch::channel(NetworkSnapshot::default());
        let inner = PlatformMonitor::start(tx);
        Self { rx, _inner: inner }
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<NetworkSnapshot> {
        self.rx.clone()
    }
}

/// Forwards OS-level network status transitions to the running webview so the web app can
/// show non-blocking offline banners and trigger immediate WebSocket reconnection on wake/recovery.
pub(crate) fn start_runtime_bridge(
    app: AppHandle,
    window: WebviewWindow,
    mut rx: watch::Receiver<NetworkSnapshot>,
) {
    tauri::async_runtime::spawn(async move {
        let mut last_published = NetworkStatus::Unknown;
        loop {
            if rx.changed().await.is_err() {
                return;
            }
            let status = rx.borrow().status;
            if status == NetworkStatus::Unknown || status == last_published {
                continue;
            }
            let previous = last_published;
            last_published = status;
            let online = status == NetworkStatus::Online;

            crate::logging::write_app_log(
                &app,
                "info",
                "network",
                "System network status changed",
                Some(&serde_json::json!({
                    "previousStatus": previous.as_str(),
                    "status": status.as_str(),
                    "online": online,
                })),
            );

            let payload = serde_json::json!({
                "online": online,
                "status": status.as_str(),
            });
            let _ = app.emit("desktop:network-status", &payload);

            let on_snack_origin = window
                .url()
                .ok()
                .is_some_and(|url| crate::web::is_allowed_web_origin(&url));
            if on_snack_origin {
                let script = format!(
                    "(function(){{var d={payload};window.__SNACK_NETWORK_STATUS__=d;window.dispatchEvent(new CustomEvent('snack:network-status',{{detail:d}}));}})();"
                );
                let _ = window.eval(&script);
            }
        }
    });
}

fn publish_status(tx: &watch::Sender<NetworkSnapshot>, status: NetworkStatus) {
    tx.send_modify(|snapshot| {
        snapshot.status = status;
        snapshot.revision = snapshot.revision.wrapping_add(1);
    });
}

#[cfg(target_os = "macos")]
struct PlatformMonitor {
    handle: *mut std::ffi::c_void,
}

#[cfg(target_os = "macos")]
unsafe impl Send for PlatformMonitor {}
#[cfg(target_os = "macos")]
unsafe impl Sync for PlatformMonitor {}

#[cfg(target_os = "macos")]
extern "C" {
    fn snack_network_monitor_start(
        callback: extern "C" fn(u8, *mut std::ffi::c_void),
        release_callback: extern "C" fn(*mut std::ffi::c_void),
        context: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn snack_network_monitor_stop(handle: *mut std::ffi::c_void);
}

#[cfg(target_os = "macos")]
impl PlatformMonitor {
    fn start(tx: watch::Sender<NetworkSnapshot>) -> Self {
        let context = Box::into_raw(Box::new(tx)) as *mut std::ffi::c_void;
        let handle = unsafe {
            snack_network_monitor_start(macos_status_callback, macos_release_callback, context)
        };
        Self { handle }
    }
}

#[cfg(target_os = "macos")]
extern "C" fn macos_status_callback(raw_status: u8, context: *mut std::ffi::c_void) {
    if context.is_null() {
        return;
    }
    let tx = unsafe { &*(context as *const watch::Sender<NetworkSnapshot>) };
    let status = match raw_status {
        1 => NetworkStatus::Online,
        2 => NetworkStatus::Offline,
        _ => NetworkStatus::Unknown,
    };
    publish_status(tx, status);
}

#[cfg(target_os = "macos")]
extern "C" fn macos_release_callback(context: *mut std::ffi::c_void) {
    if !context.is_null() {
        unsafe {
            drop(Box::from_raw(context as *mut watch::Sender<NetworkSnapshot>));
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for PlatformMonitor {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                snack_network_monitor_stop(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(windows)]
struct PlatformMonitor {
    route_handle: windows::Win32::Foundation::HANDLE,
    interface_handle: windows::Win32::Foundation::HANDLE,
    context: *mut watch::Sender<NetworkSnapshot>,
}

#[cfg(windows)]
unsafe impl Send for PlatformMonitor {}
#[cfg(windows)]
unsafe impl Sync for PlatformMonitor {}

#[cfg(windows)]
impl PlatformMonitor {
    fn start(tx: watch::Sender<NetworkSnapshot>) -> Self {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::NetworkManagement::IpHelper::{
            NotifyIpInterfaceChange, NotifyRouteChange2,
        };
        use windows::Win32::Networking::WinSock::AF_UNSPEC;

        // Run initial adapter + routing-table probe in parallel on a background thread.
        let initial_tx = tx.clone();
        std::thread::spawn(move || {
            publish_status(&initial_tx, probe_windows_network_status());
        });

        let context = Box::into_raw(Box::new(tx));
        let mut route_handle = HANDLE::default();
        let route_ok = unsafe {
            NotifyRouteChange2(
                AF_UNSPEC,
                Some(windows_route_change_callback),
                context as *const c_void,
                false,
                &mut route_handle,
            )
            .is_ok()
        };
        let mut interface_handle = HANDLE::default();
        let interface_ok = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(windows_interface_change_callback),
                Some(context as *const c_void),
                false,
                &mut interface_handle,
            )
            .is_ok()
        };
        if !route_ok && !interface_ok {
            unsafe {
                drop(Box::from_raw(context));
            }
            return Self {
                route_handle: HANDLE::default(),
                interface_handle: HANDLE::default(),
                context: std::ptr::null_mut(),
            };
        }
        Self {
            route_handle: if route_ok {
                route_handle
            } else {
                HANDLE::default()
            },
            interface_handle: if interface_ok {
                interface_handle
            } else {
                HANDLE::default()
            },
            context,
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn windows_route_change_callback(
    caller_context: *const std::ffi::c_void,
    _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_IPFORWARD_ROW2,
    _notification_type: windows::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    if caller_context.is_null() {
        return;
    }
    let tx = &*(caller_context as *const watch::Sender<NetworkSnapshot>);
    publish_status(tx, probe_windows_network_status());
}

#[cfg(windows)]
unsafe extern "system" fn windows_interface_change_callback(
    caller_context: *const std::ffi::c_void,
    _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_IPINTERFACE_ROW,
    _notification_type: windows::Win32::NetworkManagement::IpHelper::MIB_NOTIFICATION_TYPE,
) {
    if caller_context.is_null() {
        return;
    }
    let tx = &*(caller_context as *const watch::Sender<NetworkSnapshot>);
    publish_status(tx, probe_windows_network_status());
}

#[cfg(windows)]
fn is_connected_hardware_interface(
    row: &windows::Win32::NetworkManagement::IpHelper::MIB_IF_ROW2,
) -> bool {
    use windows::Win32::NetworkManagement::IpHelper::IF_TYPE_SOFTWARE_LOOPBACK;
    use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, MediaConnectStateConnected};

    // Bit 0 of InterfaceAndOperStatusFlags is `HardwareInterface` (filters out virtual TUN/VPN/WSL/Docker adapters).
    let is_hardware = (row.InterfaceAndOperStatusFlags._bitfield & 0x01) != 0;
    is_hardware
        && row.Type != IF_TYPE_SOFTWARE_LOOPBACK
        && row.OperStatus == IfOperStatusUp
        && row.MediaConnectState == MediaConnectStateConnected
}

#[cfg(windows)]
fn probe_windows_network_status() -> NetworkStatus {
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfEntry2, GetIfTable2, GetIpForwardTable2, IF_TYPE_SOFTWARE_LOOPBACK,
        MIB_IF_ROW2, MIB_IF_TABLE2, MIB_IPFORWARD_TABLE2,
    };
    use windows::Win32::NetworkManagement::Ndis::{IfOperStatusUp, MediaConnectStateConnected};
    use windows::Win32::Networking::WinSock::AF_UNSPEC;

    unsafe {
        // 1. Require at least one connected physical hardware interface (Wi-Fi / Ethernet).
        // Virtual TUN/VPN adapters (e.g. Clash Meta Tunnel, WSL, Hyper-V) stay Up with a 0.0.0.0/0
        // route even when physical Wi-Fi and Ethernet are disconnected.
        let mut if_table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut if_table).is_err() || if_table.is_null() {
            return NetworkStatus::Unknown;
        }
        let if_count = (*if_table).NumEntries as usize;
        let if_rows = std::slice::from_raw_parts((*if_table).Table.as_ptr(), if_count);
        let has_physical_link = if_rows.iter().any(is_connected_hardware_interface);
        FreeMibTable(if_table as *const std::ffi::c_void);

        if !has_physical_link {
            return NetworkStatus::Offline;
        }

        // 2. Confirm at least one active non-loopback default route (0.0.0.0/0 or ::/0) exists
        // (may be on the physical interface or a VPN/TUN adapter backed by that physical link).
        let mut route_table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
        if GetIpForwardTable2(AF_UNSPEC, &mut route_table).is_err() || route_table.is_null() {
            return NetworkStatus::Unknown;
        }
        let count = (*route_table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*route_table).Table.as_ptr(), count);
        let mut has_online_default_route = false;
        for row in rows {
            if row.DestinationPrefix.PrefixLength != 0 {
                continue;
            }
            let mut if_row = MIB_IF_ROW2::default();
            if_row.InterfaceLuid = row.InterfaceLuid;
            if GetIfEntry2(&mut if_row).is_ok()
                && if_row.Type != IF_TYPE_SOFTWARE_LOOPBACK
                && if_row.OperStatus == IfOperStatusUp
                && if_row.MediaConnectState == MediaConnectStateConnected
            {
                has_online_default_route = true;
                break;
            }
        }
        FreeMibTable(route_table as *const std::ffi::c_void);
        if has_online_default_route {
            NetworkStatus::Online
        } else {
            NetworkStatus::Offline
        }
    }
}

#[cfg(windows)]
impl Drop for PlatformMonitor {
    fn drop(&mut self) {
        use windows::Win32::NetworkManagement::IpHelper::CancelMibChangeNotify2;

        if !self.route_handle.is_invalid() && !self.route_handle.0.is_null() {
            unsafe {
                let _ = CancelMibChangeNotify2(self.route_handle);
            }
            self.route_handle = windows::Win32::Foundation::HANDLE::default();
        }
        if !self.interface_handle.is_invalid() && !self.interface_handle.0.is_null() {
            unsafe {
                let _ = CancelMibChangeNotify2(self.interface_handle);
            }
            self.interface_handle = windows::Win32::Foundation::HANDLE::default();
        }
        if !self.context.is_null() {
            unsafe {
                drop(Box::from_raw(self.context));
            }
            self.context = std::ptr::null_mut();
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
struct PlatformMonitor;

#[cfg(not(any(target_os = "macos", windows)))]
impl PlatformMonitor {
    fn start(_tx: watch::Sender<NetworkSnapshot>) -> Self {
        Self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_status_updates_status_and_increments_revision() {
        let (tx, rx) = watch::channel(NetworkSnapshot::default());
        assert_eq!(rx.borrow().status, NetworkStatus::Unknown);
        assert_eq!(rx.borrow().revision, 0);

        publish_status(&tx, NetworkStatus::Offline);
        assert_eq!(rx.borrow().status, NetworkStatus::Offline);
        assert_eq!(rx.borrow().revision, 1);

        publish_status(&tx, NetworkStatus::Online);
        assert_eq!(rx.borrow().status, NetworkStatus::Online);
        assert_eq!(rx.borrow().revision, 2);

        publish_status(&tx, NetworkStatus::Online);
        assert_eq!(rx.borrow().status, NetworkStatus::Online);
        assert_eq!(rx.borrow().revision, 3);
    }

    #[cfg(windows)]
    #[test]
    fn windows_monitor_starts_and_stops_cleanly() {
        tauri::async_runtime::block_on(async {
            let monitor = NetworkMonitor::start();
            let mut rx = monitor.subscribe();
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), rx.changed()).await;
            assert!(
                result.is_ok(),
                "initial network status should publish quickly"
            );
            let status = rx.borrow().status;
            assert!(
                matches!(status, NetworkStatus::Online | NetworkStatus::Offline),
                "expected resolved Online/Offline status on Windows, got {status:?}"
            );
            drop(monitor);
        });
    }
}
