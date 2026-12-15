//! Complete UI state & interactive hit-region model for `nfua-network-rs`.

use crate::actions::{HotspotState, KillSwitchState, PendingChange};
use crate::diagnose::DiagRow;
use crate::draw::Rect;
use crate::ipconf::{self, IpForm, Problem};
use crate::model::{self, NetworkSnapshot};
use crate::proxy::{self, ProxyConfig};
use crate::regdomain::{self, RegDomainInfo};
use crate::wifi;
use nfua_common_rs::scrollbar::VScrollbar;
use nfua_common_rs::xcursor::CursorKind;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewMode {
    /// Main Network Settings window (left nav + 7 pages).
    Main { page: String },
    /// Network Connections window (`--page adapters`).
    Adapters,
    /// Adapter Status dialog (`--details IFACE`).
    StatusDialog { iface: String },
    /// Network Connection Details dialog.
    DetailsDialog { iface: String },
    /// Connection Profile Properties dialog (`--properties NAME|UUID|IFACE`).
    PropertiesDialog { profile_path: String },
    /// IPv4 / IPv6 Properties dialog.
    IpDialog { profile_path: String, fam: u8 },
    /// Advanced TCP/IP Settings dialog (multi-IP, static routes, DNS search domains, metric).
    AdvancedIpDialog { profile_path: String, fam: u8 },
    /// Known Wi-Fi Networks + Password / QR Code dialog.
    KnownNetworksDialog,
    /// Wi-Fi Country / Regulatory Domain picker dialog.
    RegDomainDialog,
    /// Wired/Wireless link Configure dialog.
    ConfigureDialog { profile_path: String },
    /// Network Troubleshooter (Diagnose) dialog.
    DiagnoseDialog { iface: String },
    /// Network Reset dialog (`--page reset`).
    ResetDialog,
    /// Hardware and connection properties text overview dialog.
    OverviewDialog,
    /// Keep-or-Revert countdown modal (when active connection changed).
    KeepDialog,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldId {
    ProxyScript,
    ProxyHost,
    ProxyPort,
    ProxyBypass,
    IpAddr,
    IpMask,
    IpGateway,
    IpDns1,
    IpDns2,
    ResetWord,
    WifiKey,
    WifiHiddenSsid,
    AdapterRename,
    ConfigMtu,
    ConfigMac,
    HotspotSsid,
    HotspotPw,
    AdvIpExtraAddr,
    AdvIpExtraMask,
    AdvIpRoute,
    AdvIpSearch,
    AdvIpMetric,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitAction {
    // Navigation & global
    NavPage(String),
    ReturnView,
    CloseWindow,
    MenuView,
    MenuHelp,

    // Status page
    OpenPrimaryProps,
    CopyLocalIp,
    OpenAdapters,
    OpenOverview,
    OpenDiagnosePrimary,
    OpenReset,

    // USB Tethering (iPhone & Android)
    UsbTetherConnect(String),
    UsbTetherDisconnect(String),
    UsbTrustIPhone,

    // Ethernet page
    EthSelect(String),
    EthBack,
    EthToggleMetered(String),
    EthEditIp(String, u8),
    EthCopyProps(String),
    EthCopyIp(String),
    EthAdvancedProps(String),

    // Wi-Fi page
    WifiToggleSwitch,
    WifiSelectRow(String),
    WifiToggleAutoConnect,
    WifiToggleShowKey,
    WifiConnect(String),
    WifiDisconnect(String),
    WifiHiddenConnect,
    WifiCycleHiddenSec,
    WifiCyclePowersave,
    WifiOpenHardware,
    WifiOpenKnown,
    WifiOpenRegDomain,
    RegDomainSelect(String),
    RegDomainApply,

    // Known networks & QR dialog
    KnownToggleAuto(String),
    KnownShowQr(String),
    KnownCopyPw,
    KnownForget(String),

    // Airplane page
    AirplaneToggleMain,
    AirplaneToggleWifi,
    AirplaneToggleWwan,

    // Hotspot page
    HotspotToggle,
    HotspotToggleShowPw,
    HotspotEditToggle,
    HotspotCycleBand,
    HotspotGenPw,
    HotspotSave,

    // VPN page
    VpnSelect(String),
    VpnToggleConnect(String),
    VpnOpenProps(String),
    VpnRemove(String),
    VpnToggleDnsLeak(String),
    VpnToggleAllowLan(String),
    VpnToggleAutoConnect(String),
    VpnToggleKillSwitch,
    VpnAddHint,

    // Proxy page
    ProxyToggleAuto,
    ProxyToggleManual,
    ProxyToggleLocal,
    ProxySave,
    ProxyUndo,

    // Adapters window
    AdapterSelect(String),
    AdapterToolDisable,
    AdapterToolDiagnose,
    AdapterToolRename,
    AdapterToolStatus,
    AdapterToolProps,

    // Status / Details / Diagnose / Overview dialogs
    StatusOpenDetails(String),
    StatusOpenProps(String),
    StatusDisable(String),
    StatusDiagnose(String),
    DetailsCopy,
    OverviewCopy,
    DiagnoseAgain(String),
    DiagnoseReconnect(String),

    // Properties / IP / Configure dialogs
    PropsSelectItem(usize),
    PropsToggleItem(usize),
    PropsOpenItem(usize),
    PropsOpenConfigure,
    PropsToggleAutoConnect,
    PropsToggleMetered,
    PropsOk,
    IpSetAuto(bool),
    IpSetDnsAuto(bool),
    IpToggleValidate,
    IpOpenAdvanced,
    IpOk,
    AdvIpAddAddr,
    AdvIpRemoveAddr(usize),
    AdvIpAddRoute,
    AdvIpRemoveRoute(usize),
    AdvIpOk,
    ConfigCycleSpeed,
    ConfigToggleWol,
    ConfigOk,

    // Reset & Keep dialogs
    ResetConfirm,
    KeepChanges,
    RevertChanges,

    // Text input focus
    FocusField(FieldId),
}

#[derive(Debug, Clone)]
pub struct HitZone {
    pub rect: Rect,
    pub action: HitAction,
    pub cursor: CursorKind,
}

#[derive(Debug, Clone)]
pub struct IpEditState {
    pub profile_path: String,
    pub fam: u8,
    pub form: IpForm,
    pub addr_text: String,
    pub mask_text: String,
    pub gw_text: String,
    pub dns1_text: String,
    pub dns2_text: String,
    pub validate_after: bool,
    pub problems: Vec<Problem>,
}

#[derive(Debug, Clone)]
pub struct PropsEditState {
    pub profile_path: String,
    pub selected_item: usize,
    pub ipv4_enabled: bool,
    pub ipv6_enabled: bool,
    pub lldp_enabled: bool,
    pub autoconnect: bool,
    pub metered: bool,
    pub mtu_text: String,
    pub mac_text: String,
    pub speed_idx: usize,
    pub wol_magic: bool,
    pub config_err: String,
}

#[derive(Debug, Clone)]
pub struct ProxyUiState {
    pub auto_on: bool,
    pub manual_on: bool,
    pub script: String,
    pub host: String,
    pub port: String,
    pub bypass: String,
    pub bypass_local: bool,
    pub script_err: String,
    pub host_err: String,
    pub bypass_err: String,
    pub status_msg: String,
    pub has_backup: bool,
}

impl ProxyUiState {
    pub fn from_config(cfg: &ProxyConfig) -> Self {
        Self {
            auto_on: cfg.mode == "auto",
            manual_on: cfg.mode == "manual",
            script: cfg.script.clone(),
            host: cfg.host.clone(),
            port: if cfg.port > 0 {
                cfg.port.to_string()
            } else {
                String::new()
            },
            bypass: cfg.bypass.join("; "),
            bypass_local: cfg.bypass_local,
            script_err: String::new(),
            host_err: String::new(),
            bypass_err: String::new(),
            status_msg: String::new(),
            has_backup: !proxy::backups().is_empty(),
        }
    }

    pub fn to_config(&self) -> ProxyConfig {
        let mode = if self.auto_on {
            "auto"
        } else if self.manual_on {
            "manual"
        } else {
            "none"
        };
        let bypass: Vec<String> = self
            .bypass
            .replace(',', ";")
            .split(';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        ProxyConfig {
            mode: mode.to_string(),
            host: self.host.trim().to_string(),
            port: self.port.trim().parse::<u16>().unwrap_or(0),
            script: self.script.trim().to_string(),
            bypass,
            bypass_local: self.bypass_local,
            gsettings: false,
            env_file: false,
        }
    }
}

pub struct UiState {
    pub snap: NetworkSnapshot,
    pub gate: Option<String>,
    pub view: ViewMode,
    pub view_stack: Vec<ViewMode>,

    // Settings persisted in ~/.config/nfua/network/settings.json
    pub start_page: String,
    pub adapters_view: String, // "tiles" | "details"
    pub show_hidden_adapters: bool,

    // Scroll & interaction
    pub scroll_y: i32,
    pub content_h: i32,
    pub viewport_h: i32,
    pub scroll_track: Rect,
    pub scroll_thumb: Option<Rect>,
    pub vscroll: Option<VScrollbar>,
    pub scroll_grab_offset: i32,
    pub scroll_dragging: bool,
    pub mouse_x: i32,
    pub mouse_y: i32,
    pub focused_field: Option<FieldId>,
    pub hits: Vec<HitZone>,
    pub menubar_rects: Vec<(i32, i32, i32, i32)>,

    // Page-specific transient state
    pub ip_copied_note: String,
    pub eth_detail_iface: Option<String>,
    pub wifi_expanded_ssid: Option<String>,
    pub wifi_auto_connect: bool,
    pub wifi_key_input: String,
    pub wifi_show_key: bool,
    pub wifi_hidden_ssid: String,
    pub wifi_hidden_sec_idx: usize,
    pub wifi_error: String,
    pub wifi_reg: Option<RegDomainInfo>,
    pub wifi_reg_helper: bool,
    pub wifi_reg_selected: String,
    pub known_selected_path: Option<String>,
    pub known_qr_info: Option<crate::actions::WifiPasswordInfo>,
    pub known_qr_matrix: Option<Vec<Vec<bool>>>,
    pub known_qr_err: String,
    pub hotspot_state: HotspotState,
    pub hotspot_show_pw: bool,
    pub hotspot_editing: bool,
    pub hotspot_ssid_input: String,
    pub hotspot_pw_input: String,
    pub hotspot_band_idx: usize,
    pub hotspot_pw_cached: String,
    pub hotspot_err: String,
    pub vpn_selected_uuid: Option<String>,
    pub vpn_status_msg: String,
    pub kill_switch: KillSwitchState,
    pub proxy_ui: ProxyUiState,
    pub adapter_selected_iface: Option<String>,
    pub adapter_renaming_iface: Option<String>,
    pub adapter_rename_buf: String,
    pub last_click_iface: Option<(String, Instant)>,

    // Dialog states
    pub diag_rows: Vec<DiagRow>,
    pub diag_checking: bool,
    pub props_edit: Option<PropsEditState>,
    pub ip_edit: Option<IpEditState>,
    pub adv_ip_extra_addr: String,
    pub adv_ip_extra_mask: String,
    pub adv_ip_route_input: String,
    pub adv_ip_search_text: String,
    pub adv_ip_metric_text: String,
    pub adv_ip_err: String,
    pub reset_word: String,
    pub pending: Option<PendingChange>,
    pub keep_left_secs: u32,
    pub status_started: Instant,
    pub toast_msg: String,
}

impl UiState {
    pub fn new(
        snap: NetworkSnapshot,
        gate: Option<String>,
        initial_view: ViewMode,
        start_page: String,
        adapters_view: String,
        show_hidden_adapters: bool,
    ) -> Self {
        let isolated = cfg!(test)
            || nfua_common_rs::paths::in_test()
            || std::env::var_os("NFUA_NETWORK_ISOLATED").is_some();
        let proxy_cfg = if isolated {
            ProxyConfig::default()
        } else {
            proxy::read()
        };
        let hotspot_state = crate::actions::hotspot_state(&snap);
        let wifi_reg = if !isolated && snap.devices.iter().any(|d| d.kind == "wifi") {
            Some(regdomain::read())
        } else {
            None
        };
        let first_vpn = snap
            .profiles
            .iter()
            .find(|p| p.kind == "vpn" || p.kind == "wireguard")
            .map(|p| p.uuid.clone());
        let first_adapter = model::visible_devices(&snap, show_hidden_adapters)
            .first()
            .map(|d| d.iface.clone());
        let mut st = Self {
            snap,
            gate,
            view: initial_view.clone(),
            view_stack: Vec::new(),
            start_page,
            adapters_view,
            show_hidden_adapters,
            scroll_y: 0,
            content_h: 0,
            viewport_h: 0,
            scroll_track: Rect::default(),
            scroll_thumb: None,
            vscroll: None,
            scroll_grab_offset: 0,
            scroll_dragging: false,
            mouse_x: -1,
            mouse_y: -1,
            focused_field: None,
            hits: Vec::new(),
            menubar_rects: Vec::new(),
            ip_copied_note: String::new(),
            eth_detail_iface: None,
            wifi_expanded_ssid: None,
            wifi_auto_connect: true,
            wifi_key_input: String::new(),
            wifi_show_key: false,
            wifi_hidden_ssid: String::new(),
            wifi_hidden_sec_idx: 0,
            wifi_error: String::new(),
            wifi_reg_selected: wifi_reg
                .as_ref()
                .and_then(|r| r.country.clone())
                .filter(|c| c != "00")
                .unwrap_or_else(|| "US".to_string()),
            wifi_reg,
            wifi_reg_helper: false,
            known_selected_path: None,
            known_qr_info: None,
            known_qr_matrix: None,
            known_qr_err: String::new(),
            hotspot_ssid_input: hotspot_state
                .profile
                .as_ref()
                .and_then(|p| p.ssid.clone())
                .unwrap_or_else(|| "NFUA-Hotspot".to_string()),
            hotspot_pw_input: String::new(),
            hotspot_band_idx: hotspot_state
                .profile
                .as_ref()
                .and_then(|p| wifi::BANDS.iter().position(|(b, _)| *b == p.band.as_str()))
                .unwrap_or(0),
            hotspot_pw_cached: String::new(),
            hotspot_err: String::new(),
            hotspot_editing: false,
            hotspot_state,
            hotspot_show_pw: false,
            vpn_selected_uuid: first_vpn,
            vpn_status_msg: String::new(),
            kill_switch: KillSwitchState::default(),
            proxy_ui: ProxyUiState::from_config(&proxy_cfg),
            adapter_selected_iface: first_adapter,
            adapter_renaming_iface: None,
            adapter_rename_buf: String::new(),
            last_click_iface: None,
            diag_rows: Vec::new(),
            diag_checking: false,
            props_edit: None,
            ip_edit: None,
            adv_ip_extra_addr: String::new(),
            adv_ip_extra_mask: String::new(),
            adv_ip_route_input: String::new(),
            adv_ip_search_text: String::new(),
            adv_ip_metric_text: String::new(),
            adv_ip_err: String::new(),
            reset_word: String::new(),
            pending: None,
            keep_left_secs: 30,
            status_started: Instant::now(),
            toast_msg: String::new(),
        };
        if let ViewMode::PropertiesDialog { ref profile_path } = initial_view {
            st.init_props_edit(profile_path);
        }
        if let ViewMode::DiagnoseDialog { ref iface } = initial_view {
            st.run_diagnose_sync(iface);
        }
        st
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn window_title(&self) -> String {
        match &self.view {
            ViewMode::Main { .. } => crate::consts::NAME.to_string(),
            ViewMode::Adapters => crate::consts::ADAPTERS_NAME.to_string(),
            ViewMode::StatusDialog { iface } => {
                let name = model::find_device(&self.snap, iface)
                    .map(|d| model::tile_name(&self.snap, d))
                    .unwrap_or_else(|| iface.clone());
                format!("{name} Status")
            }
            ViewMode::DetailsDialog { .. } => "Network Connection Details".to_string(),
            ViewMode::PropertiesDialog { profile_path } => {
                let name = model::find_profile(&self.snap, profile_path)
                    .map(|p| p.id.as_str())
                    .unwrap_or("Connection");
                format!("{name} Properties")
            }
            ViewMode::IpDialog { fam, .. } => {
                format!("Internet Protocol Version {fam} (TCP/IPv{fam}) Properties")
            }
            ViewMode::AdvancedIpDialog { fam, .. } => {
                format!("Advanced TCP/IPv{fam} Settings")
            }
            ViewMode::KnownNetworksDialog => "Manage known networks".to_string(),
            ViewMode::RegDomainDialog => "Wi-Fi country or region".to_string(),
            ViewMode::ConfigureDialog { profile_path } => {
                let name = model::find_profile(&self.snap, profile_path)
                    .map(|p| p.id.as_str())
                    .unwrap_or("Adapter");
                format!("{name} link settings")
            }
            ViewMode::DiagnoseDialog { .. } => "Network troubleshooter".to_string(),
            ViewMode::ResetDialog => "Network reset".to_string(),
            ViewMode::OverviewDialog => "Hardware and connection properties".to_string(),
            ViewMode::KeepDialog => "Keep these network settings?".to_string(),
        }
    }

    pub fn push_view(&mut self, next: ViewMode) {
        self.view_stack.push(self.view.clone());
        self.view = next;
        self.scroll_y = 0;
        self.scroll_dragging = false;
        self.focused_field = None;
        self.toast_msg.clear();
    }

    pub fn pop_view(&mut self) -> bool {
        if let Some(prev) = self.view_stack.pop() {
            self.view = prev;
            self.scroll_y = 0;
            self.scroll_dragging = false;
            self.focused_field = None;
            true
        } else {
            false
        }
    }

    pub fn init_props_edit(&mut self, profile_path: &str) {
        if let Some(p) = model::find_profile(&self.snap, profile_path) {
            let f4 = ipconf::form_of(&p.ipv4);
            let f6 = ipconf::form_of(&p.ipv6);
            let cur_key = if p.auto_negotiate {
                "auto".to_string()
            } else if p.link_speed > 0 && !p.link_duplex.is_empty() {
                format!("{}/{}", p.link_speed, p.link_duplex)
            } else {
                "leave".to_string()
            };
            let speed_idx = crate::consts::LINK_CHOICES
                .iter()
                .position(|(k, _)| *k == cur_key)
                .unwrap_or(0);
            self.props_edit = Some(PropsEditState {
                profile_path: p.path.clone(),
                selected_item: 0,
                ipv4_enabled: f4.enabled,
                ipv6_enabled: f6.enabled,
                lldp_enabled: p.lldp == 1,
                autoconnect: p.autoconnect,
                metered: matches!(
                    p.metered,
                    crate::consts::METERED_YES | crate::consts::METERED_GUESS_YES
                ),
                mtu_text: if p.mtu > 0 {
                    p.mtu.to_string()
                } else {
                    String::new()
                },
                mac_text: p.cloned_mac.clone(),
                speed_idx,
                wol_magic: (p.wake_on_lan & crate::consts::WOL_MAGIC) != 0,
                config_err: String::new(),
            });
        }
    }

    pub fn init_ip_edit(&mut self, profile_path: &str, fam: u8) {
        if let Some(p) = model::find_profile(&self.snap, profile_path) {
            let ip = if fam == 4 { &p.ipv4 } else { &p.ipv6 };
            let form = ipconf::form_of(ip);
            let (addr_text, mask_text) = if !form.auto {
                if let Some((a, pfx)) = form.addresses.first() {
                    let m = if fam == 4 {
                        model::prefix_to_mask(*pfx)
                    } else {
                        pfx.to_string()
                    };
                    (a.clone(), m)
                } else {
                    (String::new(), String::new())
                }
            } else {
                (String::new(), String::new())
            };
            let gw_text = if !form.auto {
                form.gateway.clone()
            } else {
                String::new()
            };
            let dns1_text = form.dns.first().cloned().unwrap_or_default();
            let dns2_text = form.dns.get(1).cloned().unwrap_or_default();
            self.ip_edit = Some(IpEditState {
                profile_path: p.path.clone(),
                fam,
                form,
                addr_text,
                mask_text,
                gw_text,
                dns1_text,
                dns2_text,
                validate_after: false,
                problems: Vec::new(),
            });
        }
    }

    pub fn run_diagnose_sync(&mut self, iface: &str) {
        let dev = model::find_device(&self.snap, iface);
        self.diag_rows = crate::diagnose::run(&self.snap, dev);
        self.diag_checking = false;
    }

    pub fn active_text_mut(&mut self) -> Option<&mut String> {
        let f = self.focused_field.clone()?;
        match f {
            FieldId::ProxyScript => Some(&mut self.proxy_ui.script),
            FieldId::ProxyHost => Some(&mut self.proxy_ui.host),
            FieldId::ProxyPort => Some(&mut self.proxy_ui.port),
            FieldId::ProxyBypass => Some(&mut self.proxy_ui.bypass),
            FieldId::IpAddr => self.ip_edit.as_mut().map(|e| &mut e.addr_text),
            FieldId::IpMask => self.ip_edit.as_mut().map(|e| &mut e.mask_text),
            FieldId::IpGateway => self.ip_edit.as_mut().map(|e| &mut e.gw_text),
            FieldId::IpDns1 => self.ip_edit.as_mut().map(|e| &mut e.dns1_text),
            FieldId::IpDns2 => self.ip_edit.as_mut().map(|e| &mut e.dns2_text),
            FieldId::ResetWord => Some(&mut self.reset_word),
            FieldId::WifiKey => Some(&mut self.wifi_key_input),
            FieldId::WifiHiddenSsid => Some(&mut self.wifi_hidden_ssid),
            FieldId::AdapterRename => Some(&mut self.adapter_rename_buf),
            FieldId::ConfigMtu => self.props_edit.as_mut().map(|e| &mut e.mtu_text),
            FieldId::ConfigMac => self.props_edit.as_mut().map(|e| &mut e.mac_text),
            FieldId::HotspotSsid => Some(&mut self.hotspot_ssid_input),
            FieldId::HotspotPw => Some(&mut self.hotspot_pw_input),
            FieldId::AdvIpExtraAddr => Some(&mut self.adv_ip_extra_addr),
            FieldId::AdvIpExtraMask => Some(&mut self.adv_ip_extra_mask),
            FieldId::AdvIpRoute => Some(&mut self.adv_ip_route_input),
            FieldId::AdvIpSearch => Some(&mut self.adv_ip_search_text),
            FieldId::AdvIpMetric => Some(&mut self.adv_ip_metric_text),
        }
    }

    pub fn hit_at(&self, x: i32, y: i32) -> Option<&HitZone> {
        self.hits.iter().rev().find(|h| h.rect.contains(x, y))
    }

    pub fn scroll_by(&mut self, delta_px: i32) {
        let max_scroll = (self.content_h - self.viewport_h).max(0);
        self.scroll_y = (self.scroll_y + delta_px).clamp(0, max_scroll);
    }

    pub fn update_snapshot(&mut self, snap: NetworkSnapshot) {
        self.hotspot_state = crate::actions::hotspot_state(&snap);
        if snap.devices.iter().any(|d| d.kind == "wifi") && self.wifi_reg.is_none() {
            self.wifi_reg = Some(regdomain::read());
        }
        self.snap = snap;
        if let Some(ref cur) = self.adapter_selected_iface {
            if model::find_device(&self.snap, cur).is_none() {
                self.adapter_selected_iface =
                    model::visible_devices(&self.snap, self.show_hidden_adapters)
                        .first()
                        .map(|d| d.iface.clone());
            }
        }
        let _ = wifi::PS_DEFAULT;
    }

    pub fn current_page_name(&self) -> String {
        match &self.view {
            ViewMode::Main { page } => format!("main:{page}"),
            ViewMode::Adapters => "adapters".to_string(),
            ViewMode::StatusDialog { iface } => format!("status:{iface}"),
            ViewMode::DetailsDialog { iface } => format!("details:{iface}"),
            ViewMode::PropertiesDialog { profile_path } => format!(
                "props:{}",
                profile_path.rsplit('/').next().unwrap_or("")
            ),
            ViewMode::IpDialog { fam, .. } => format!("ip{fam}"),
            ViewMode::AdvancedIpDialog { fam, .. } => format!("adv_ip{fam}"),
            ViewMode::KnownNetworksDialog => "known_wifi".to_string(),
            ViewMode::RegDomainDialog => "regdomain".to_string(),
            ViewMode::ConfigureDialog { .. } => "configure".to_string(),
            ViewMode::DiagnoseDialog { iface } => format!("diagnose:{iface}"),
            ViewMode::ResetDialog => "reset".to_string(),
            ViewMode::OverviewDialog => "overview".to_string(),
            ViewMode::KeepDialog => "keep".to_string(),
        }
    }
}
