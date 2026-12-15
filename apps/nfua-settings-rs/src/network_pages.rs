//! Real native Network & Internet subpages (`Ethernet`, `Wi-Fi`, `Airplane mode`,
//! `Mobile hotspot`, `VPN`, `Proxy`) for `nfua-settings-rs`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;
use nfua_common_rs::xcursor::CursorKind;
use serde::{Deserialize, Serialize};

use crate::assets::{fill_round_rect, stroke_round_rect};
use crate::backends;
use crate::l10n::tr_for;
use crate::render::{
    blend_rgb, draw_editable_text_contents, draw_live_toggle_block, draw_styled_btn,
    draw_styled_card, draw_styled_combo, draw_wrapped_dim, sc, AdvTheme, HitRect, Palette,
    RenderView, TextBoxGeom,
};
use crate::render_live::{draw_kv_card, draw_loading_card};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EthernetAdapter {
    pub iface: String,
    pub conn_name: String,
    pub conn_uuid: String,
    pub state: String,
    pub connected: bool,
    pub speed: String,
    pub ipv4: String,
    pub ipv6: String,
    pub gateway: String,
    pub dns: String,
    pub mac: String,
    pub driver: String,
    pub ipv4_method: String,
    pub metered: bool,
    pub profile: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiAp {
    pub ssid: String,
    pub signal: u8,
    pub security: String,
    pub in_use: bool,
    pub saved: bool,
    pub band: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WifiState {
    pub has_adapter: bool,
    pub iface: String,
    pub enabled: bool,
    pub networks: Vec<WifiAp>,
    pub saved_ssids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AirplaneState {
    pub airplane_on: bool,
    pub wifi_present: bool,
    pub wifi_on: bool,
    pub wifi_hard: bool,
    pub bt_present: bool,
    pub bt_on: bool,
    pub bt_hard: bool,
    pub wwan_present: bool,
    pub wwan_on: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotspotState {
    pub has_ap_adapter: bool,
    pub wifi_iface: String,
    pub active: bool,
    pub ssid: String,
    pub password: String,
    pub band: String,
    pub source_iface: String,
    pub available_sources: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnConn {
    pub name: String,
    pub uuid: String,
    pub vpn_type: String,
    pub active: bool,
    pub metered: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnState {
    pub connections: Vec<VpnConn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyState {
    pub auto_detect: bool,
    pub use_script: bool,
    pub script_url: String,
    pub manual_enabled: bool,
    pub host: String,
    pub port: String,
    pub bypass: String,
}

impl Default for ProxyState {
    fn default() -> Self {
        Self {
            auto_detect: false,
            use_script: false,
            script_url: String::new(),
            manual_enabled: false,
            host: String::new(),
            port: "8080".into(),
            bypass: "localhost, 127.0.0.0/8, ::1".into(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkFullState {
    pub ethernet: Vec<EthernetAdapter>,
    pub wifi: WifiState,
    pub airplane: AirplaneState,
    pub hotspot: HotspotState,
    pub vpn: VpnState,
    pub proxy: ProxyState,
}

#[derive(Debug, Clone)]
pub struct NetworkUiState {
    pub eth_edit_iface: Option<String>,
    pub eth_manual: bool,
    pub eth_ip: String,
    pub eth_gw: String,
    pub eth_dns: String,
    pub wifi_connect_ssid: Option<String>,
    pub wifi_pass: String,
    pub wifi_show_known: bool,
    pub hotspot_ssid: String,
    pub hotspot_pass: String,
    pub hotspot_band: String,
    pub hotspot_source: String,
    pub hotspot_synced: bool,
    pub vpn_add_open: bool,
    pub vpn_import_path: String,
    pub proxy_auto_detect: bool,
    pub proxy_use_script: bool,
    pub proxy_script_url: String,
    pub proxy_manual: bool,
    pub proxy_host: String,
    pub proxy_port: String,
    pub proxy_bypass: String,
    pub proxy_synced: bool,
}

impl Default for NetworkUiState {
    fn default() -> Self {
        Self {
            eth_edit_iface: None,
            eth_manual: false,
            eth_ip: String::new(),
            eth_gw: String::new(),
            eth_dns: String::new(),
            wifi_connect_ssid: None,
            wifi_pass: String::new(),
            wifi_show_known: false,
            hotspot_ssid: "NFUA-Hotspot".into(),
            hotspot_pass: String::new(),
            hotspot_band: "2.4 GHz".into(),
            hotspot_source: String::new(),
            hotspot_synced: false,
            vpn_add_open: false,
            vpn_import_path: String::new(),
            proxy_auto_detect: false,
            proxy_use_script: false,
            proxy_script_url: String::new(),
            proxy_manual: false,
            proxy_host: String::new(),
            proxy_port: "8080".into(),
            proxy_bypass: "localhost, 127.0.0.0/8, ::1".into(),
            proxy_synced: false,
        }
    }
}

impl NetworkUiState {
    pub fn sync_from_loaded(&mut self, full: &NetworkFullState) {
        if !self.hotspot_synced {
            self.hotspot_ssid = if full.hotspot.ssid.is_empty() {
                "NFUA-Hotspot".into()
            } else {
                full.hotspot.ssid.clone()
            };
            self.hotspot_pass = full.hotspot.password.clone();
            self.hotspot_band = if full.hotspot.band.is_empty() {
                "2.4 GHz".into()
            } else {
                full.hotspot.band.clone()
            };
            self.hotspot_source = full.hotspot.source_iface.clone();
            self.hotspot_synced = true;
        }
        if !self.proxy_synced {
            self.proxy_auto_detect = full.proxy.auto_detect;
            self.proxy_use_script = full.proxy.use_script;
            self.proxy_script_url = full.proxy.script_url.clone();
            self.proxy_manual = full.proxy.manual_enabled;
            self.proxy_host = full.proxy.host.clone();
            self.proxy_port = if full.proxy.port.is_empty() {
                "8080".into()
            } else {
                full.proxy.port.clone()
            };
            self.proxy_bypass = full.proxy.bypass.clone();
            self.proxy_synced = true;
        }
    }

    pub fn field_value(&self, key: &str) -> Option<&str> {
        match key {
            "net_field:eth_ip" => Some(&self.eth_ip),
            "net_field:eth_gw" => Some(&self.eth_gw),
            "net_field:eth_dns" => Some(&self.eth_dns),
            "net_field:wifi_pass" => Some(&self.wifi_pass),
            "net_field:hotspot_ssid" => Some(&self.hotspot_ssid),
            "net_field:hotspot_pass" => Some(&self.hotspot_pass),
            "net_field:vpn_import" => Some(&self.vpn_import_path),
            "net_field:proxy_script" => Some(&self.proxy_script_url),
            "net_field:proxy_host" => Some(&self.proxy_host),
            "net_field:proxy_port" => Some(&self.proxy_port),
            "net_field:proxy_bypass" => Some(&self.proxy_bypass),
            _ => None,
        }
    }

    pub fn set_field_value(&mut self, key: &str, val: String) {
        match key {
            "net_field:eth_ip" => self.eth_ip = val,
            "net_field:eth_gw" => self.eth_gw = val,
            "net_field:eth_dns" => self.eth_dns = val,
            "net_field:wifi_pass" => self.wifi_pass = val,
            "net_field:hotspot_ssid" => self.hotspot_ssid = val,
            "net_field:hotspot_pass" => self.hotspot_pass = val,
            "net_field:vpn_import" => self.vpn_import_path = val,
            "net_field:proxy_script" => self.proxy_script_url = val,
            "net_field:proxy_host" => self.proxy_host = val,
            "net_field:proxy_port" => self.proxy_port = val,
            "net_field:proxy_bypass" => self.proxy_bypass = val,
            _ => {}
        }
    }
}

pub trait NetworkBackend {
    fn load_full(&self) -> NetworkFullState;
    fn eth_connect(&self, iface: &str, connect: bool) -> Result<String, String>;
    fn eth_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String>;
    fn eth_set_profile(&self, uuid: &str, private: bool) -> Result<String, String>;
    fn eth_apply_ip(
        &self,
        uuid: &str,
        manual: bool,
        ip_cidr: &str,
        gw: &str,
        dns: &str,
    ) -> Result<String, String>;
    fn wifi_set_enabled(&self, on: bool) -> Result<String, String>;
    fn wifi_scan(&self) -> Result<String, String>;
    fn wifi_connect(&self, ssid: &str, password: Option<&str>) -> Result<String, String>;
    fn wifi_disconnect(&self, iface: &str) -> Result<String, String>;
    fn wifi_forget(&self, ssid: &str) -> Result<String, String>;
    fn airplane_set_all(&self, on: bool) -> Result<String, String>;
    fn radio_set(&self, kind: &str, on: bool) -> Result<String, String>;
    fn hotspot_set(
        &self,
        active: bool,
        iface: &str,
        ssid: &str,
        pass: &str,
        band: &str,
    ) -> Result<String, String>;
    fn vpn_toggle(&self, uuid: &str, connect: bool) -> Result<String, String>;
    fn vpn_remove(&self, uuid: &str) -> Result<String, String>;
    fn vpn_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String>;
    fn vpn_import(&self, path: &str) -> Result<String, String>;
    fn proxy_apply(&self, st: &ProxyState) -> Result<String, String>;
}

pub struct RealNetworkBackend;

fn is_gated() -> bool {
    cfg!(test) || backends::is_sandboxed() || paths::in_test() || paths::in_automation()
}

fn gate_err(action: &str) -> Result<String, String> {
    Err(format!(
        "Dry-run: blocked {action} in automation/test session."
    ))
}

fn run_cap(bin: &str, args: &[&str]) -> Option<(i32, String, String)> {
    let out = Command::new(bin).args(args).output().ok()?;
    Some((
        out.status.code().unwrap_or(1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn run_mut(bin: &str, args: &[&str], action: &str) -> Result<String, String> {
    if is_gated() {
        return gate_err(action);
    }
    let out = Command::new(bin)
        .args(args)
        .output()
        .map_err(|e| format!("{bin}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            err
        };
        Err(if msg.is_empty() {
            format!("{bin} failed")
        } else {
            msg
        })
    }
}

fn split_nmcli_terse(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ':' || next == '\\' {
                    cur.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        if c == ':' {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn read_sys_trim(path: &str) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn format_speed(mbps: i64) -> String {
    if mbps <= 0 {
        String::new()
    } else if mbps >= 1000 {
        format!("{:.1} Gbps", (mbps as f64) / 1000.0)
    } else {
        format!("{mbps} Mbps")
    }
}

pub fn parse_nmcli_ethernet(device_show: &str, con_show: &str) -> Vec<EthernetAdapter> {
    let mut conn_meta: HashMap<String, (String, String, String, bool, String)> = HashMap::new();
    for block in con_show.split("\n\n") {
        let mut uuid = String::new();
        let mut ctype = String::new();
        let mut dev = String::new();
        let mut method = String::from("auto");
        let mut metered = false;
        let mut zone = String::new();
        for l in block.lines() {
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            let v = v.trim();
            match k.trim() {
                "connection.uuid" => uuid = v.to_string(),
                "connection.type" => ctype = v.to_string(),
                "connection.interface-name" => dev = v.to_string(),
                "ipv4.method" => method = v.to_string(),
                "connection.metered" => metered = matches!(v, "yes" | "1" | "true"),
                "connection.zone" => zone = v.to_string(),
                _ => {}
            }
        }
        if !uuid.is_empty() && matches!(ctype.as_str(), "802-3-ethernet" | "ethernet") {
            let key = if dev.is_empty() { uuid.clone() } else { dev };
            conn_meta.insert(key, (uuid, method, zone, metered, ctype));
        }
    }

    let mut out = Vec::new();
    for block in device_show.split("\n\n") {
        let mut iface = String::new();
        let mut kind = String::new();
        let mut state_raw = String::new();
        let mut mac = String::new();
        let mut conn_name = String::new();
        let mut ipv4s = Vec::new();
        let mut ipv6s = Vec::new();
        let mut gws = Vec::new();
        let mut dnss = Vec::new();
        let mut driver = String::new();
        for l in block.lines() {
            let Some((k, v)) = l.split_once(':') else {
                continue;
            };
            let base_k = k.split('[').next().unwrap_or(k).trim();
            let v = v.trim();
            if v.is_empty() || v == "--" {
                continue;
            }
            match base_k {
                "GENERAL.DEVICE" => iface = v.to_string(),
                "GENERAL.TYPE" => kind = v.to_string(),
                "GENERAL.STATE" => state_raw = v.to_string(),
                "GENERAL.HWADDR" => mac = v.to_ascii_uppercase(),
                "GENERAL.CONNECTION" => conn_name = v.to_string(),
                "GENERAL.DRIVER" => driver = v.to_string(),
                "IP4.ADDRESS" => ipv4s.push(v.to_string()),
                "IP6.ADDRESS" => {
                    if !v.starts_with("fe80::") {
                        ipv6s.push(v.to_string());
                    }
                }
                "IP4.GATEWAY" => gws.push(v.to_string()),
                "IP4.DNS" => dnss.push(v.to_string()),
                _ => {}
            }
        }
        if iface.is_empty() || !matches!(kind.as_str(), "ethernet" | "802-3-ethernet") {
            continue;
        }
        let code: Option<i32> = state_raw
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok());
        let carrier = read_sys_trim(&format!("/sys/class/net/{iface}/carrier"));
        let connected = code == Some(100);
        let state = match code {
            Some(100) => "Connected".into(),
            Some(20) if carrier == "0" => "Cable unplugged".into(),
            Some(30) => "Disconnected".into(),
            _ => state_raw,
        };
        let speed = if connected || carrier == "1" {
            read_sys_trim(&format!("/sys/class/net/{iface}/speed"))
                .parse::<i64>()
                .ok()
                .map(format_speed)
                .unwrap_or_default()
        } else {
            String::new()
        };
        if mac.is_empty() {
            mac = read_sys_trim(&format!("/sys/class/net/{iface}/address")).to_ascii_uppercase();
        }
        let (conn_uuid, ipv4_method, zone, metered) = conn_meta
            .get(&iface)
            .map(|(u, m, z, mt, _)| (u.clone(), m.clone(), z.clone(), *mt))
            .unwrap_or_else(|| (String::new(), "auto".into(), String::new(), false));
        let profile = if zone.eq_ignore_ascii_case("trusted") || zone.eq_ignore_ascii_case("home") {
            "private".into()
        } else {
            "public".into()
        };
        out.push(EthernetAdapter {
            iface,
            conn_name,
            conn_uuid,
            state,
            connected,
            speed,
            ipv4: ipv4s.join(", "),
            ipv6: ipv6s.join(", "),
            gateway: gws.join(", "),
            dns: dnss.join(", "),
            mac,
            driver,
            ipv4_method,
            metered,
            profile,
        });
    }
    out
}

pub fn parse_nmcli_wifi(
    radio_out: &str,
    device_status: &str,
    wifi_list_out: &str,
    con_show_out: &str,
) -> WifiState {
    let enabled = radio_out.trim().eq_ignore_ascii_case("enabled");
    let mut iface = String::new();
    for l in device_status.lines() {
        let cols = split_nmcli_terse(l);
        if cols.len() >= 2 && cols[1] == "wifi" {
            iface = cols[0].clone();
            break;
        }
    }
    let mut saved_ssids = Vec::new();
    for l in con_show_out.lines() {
        let cols = split_nmcli_terse(l);
        if cols.len() >= 3 && matches!(cols[2].as_str(), "802-11-wireless" | "wifi") {
            let name = cols[0].clone();
            if !name.is_empty() && name != "Hotspot" && !saved_ssids.contains(&name) {
                saved_ssids.push(name);
            }
        }
    }
    let mut networks = Vec::new();
    for l in wifi_list_out.lines() {
        let cols = split_nmcli_terse(l);
        if cols.len() < 4 {
            continue;
        }
        let in_use = cols[0].trim() == "*";
        let ssid = cols[1].trim().to_string();
        if ssid.is_empty() {
            continue;
        }
        let signal = cols[2].trim().parse::<u8>().unwrap_or(0);
        let security = cols[3].trim().to_string();
        let chan = cols.get(4).map(|s| s.trim()).unwrap_or("");
        let band = match chan.parse::<u32>() {
            Ok(c) if c > 14 => "5 GHz".into(),
            Ok(_) => "2.4 GHz".into(),
            Err(_) => String::new(),
        };
        let saved = saved_ssids.iter().any(|s| s == &ssid);
        networks.push(WifiAp {
            ssid,
            signal,
            security,
            in_use,
            saved,
            band,
        });
    }
    networks.sort_by(|a, b| b.in_use.cmp(&a.in_use).then_with(|| b.signal.cmp(&a.signal)));
    networks.dedup_by(|a, b| a.ssid == b.ssid);

    WifiState {
        has_adapter: !iface.is_empty(),
        iface,
        enabled,
        networks,
        saved_ssids,
    }
}

pub fn parse_rfkill_and_nmcli(rfkill_json: &str, nmcli_radio_all: &str) -> AirplaneState {
    let mut st = AirplaneState::default();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(rfkill_json) {
        if let Some(arr) = v
            .get("rfkilldevices")
            .and_then(|d| d.as_array())
            .or_else(|| v.as_array())
        {
            for dev in arr {
                let kind = dev
                    .get("type")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let soft = dev
                    .get("soft")
                    .and_then(|x| x.as_str())
                    .map(|s| s == "blocked")
                    .unwrap_or(false);
                let hard = dev
                    .get("hard")
                    .and_then(|x| x.as_str())
                    .map(|s| s == "blocked")
                    .unwrap_or(false);
                match kind.as_str() {
                    "wlan" | "wifi" => {
                        st.wifi_present = true;
                        st.wifi_on = !soft && !hard;
                        st.wifi_hard = hard;
                    }
                    "bluetooth" => {
                        st.bt_present = true;
                        st.bt_on = !soft && !hard;
                        st.bt_hard = hard;
                    }
                    "wwan" => {
                        st.wwan_present = true;
                        st.wwan_on = !soft && !hard;
                    }
                    _ => {}
                }
            }
        }
    }
    for l in nmcli_radio_all.lines().skip(1) {
        let cols = l.split_whitespace().collect::<Vec<_>>();
        if cols.len() >= 4 {
            // WIFI-HW  WIFI  WWAN-HW  WWAN
            if cols[0].eq_ignore_ascii_case("enabled") {
                st.wifi_present = true;
                st.wifi_on = cols[1].eq_ignore_ascii_case("enabled");
            }
            if cols[2].eq_ignore_ascii_case("enabled") {
                st.wwan_present = true;
                st.wwan_on = cols[3].eq_ignore_ascii_case("enabled");
            }
        }
    }
    let any_present = st.wifi_present || st.bt_present || st.wwan_present;
    st.airplane_on = any_present
        && (!st.wifi_present || !st.wifi_on)
        && (!st.bt_present || !st.bt_on)
        && (!st.wwan_present || !st.wwan_on);
    st
}

pub fn parse_nmcli_vpn(con_show_out: &str) -> VpnState {
    let mut connections = Vec::new();
    for l in con_show_out.lines() {
        let cols = split_nmcli_terse(l);
        if cols.len() < 4 {
            continue;
        }
        let name = cols[0].trim().to_string();
        let uuid = cols[1].trim().to_string();
        let ctype = cols[2].trim().to_string();
        let state = cols[3].trim();
        if matches!(ctype.as_str(), "vpn" | "wireguard" | "tun") {
            connections.push(VpnConn {
                name,
                uuid,
                vpn_type: match ctype.as_str() {
                    "wireguard" => "WireGuard".into(),
                    "vpn" => "VPN".into(),
                    _ => ctype,
                },
                active: state.eq_ignore_ascii_case("activated"),
                metered: false,
            });
        }
    }
    VpnState { connections }
}

pub fn proxy_json_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("proxy.json")
}

pub fn proxy_env_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("environment.d")
        .join("60-nfua-proxy.conf")
}

fn strip_gv_quotes(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

pub fn load_proxy_from_paths(json_path: &Path, use_gsettings: bool) -> ProxyState {
    let mut st = ProxyState::default();
    if let Ok(raw) = fs::read_to_string(json_path) {
        if let Ok(parsed) = serde_json::from_str::<ProxyState>(&raw) {
            st = parsed;
        }
    }
    if use_gsettings && !is_gated() {
        let gget = |schema: &str, key: &str| -> Option<String> {
            let (rc, out, _) = run_cap("gsettings", &["get", schema, key])?;
            (rc == 0).then(|| out.trim().to_string())
        };
        if let Some(m) = gget("org.gnome.system.proxy", "mode") {
            let mode = strip_gv_quotes(&m);
            match mode.as_str() {
                "auto" => {
                    let url = gget("org.gnome.system.proxy", "autoconfig-url")
                        .map(|u| strip_gv_quotes(&u))
                        .unwrap_or_default();
                    st.use_script = !url.is_empty();
                    st.auto_detect = url.is_empty();
                    st.script_url = url;
                    st.manual_enabled = false;
                }
                "manual" => {
                    st.manual_enabled = true;
                    st.auto_detect = false;
                    st.use_script = false;
                    if let Some(h) = gget("org.gnome.system.proxy.http", "host") {
                        st.host = strip_gv_quotes(&h);
                    }
                    if let Some(p) = gget("org.gnome.system.proxy.http", "port") {
                        if let Ok(port) = p.trim().parse::<u16>() {
                            if port > 0 {
                                st.port = port.to_string();
                            }
                        }
                    }
                    if let Some(ign) = gget("org.gnome.system.proxy", "ignore-hosts") {
                        let inner = ign
                            .trim()
                            .strip_prefix('[')
                            .and_then(|s| s.strip_suffix(']'))
                            .unwrap_or("");
                        let items: Vec<String> = inner
                            .split(',')
                            .map(strip_gv_quotes)
                            .filter(|s| !s.is_empty())
                            .collect();
                        if !items.is_empty() {
                            st.bypass = items.join(", ");
                        }
                    }
                }
                "none" => {
                    st.auto_detect = false;
                    st.use_script = false;
                    st.manual_enabled = false;
                }
                _ => {}
            }
        }
    }
    st
}

pub fn save_proxy_to_paths(
    st: &ProxyState,
    json_path: &Path,
    env_path: &Path,
) -> Result<(), String> {
    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(st).map_err(|e| e.to_string())?;
    fs::write(json_path, format!("{json}\n")).map_err(|e| e.to_string())?;

    if let Some(parent) = env_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    if st.manual_enabled && !st.host.trim().is_empty() {
        let port = st.port.trim().parse::<u16>().unwrap_or(8080);
        let url = format!("http://{}:{port}/", st.host.trim());
        let no_proxy = st
            .bypass
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(
            "# Managed by nfua-settings-rs\nhttp_proxy={url}\nhttps_proxy={url}\nHTTP_PROXY={url}\nHTTPS_PROXY={url}\nno_proxy={no_proxy}\nNO_PROXY={no_proxy}\n"
        );
        fs::write(env_path, body).map_err(|e| e.to_string())?;
    } else if env_path.exists() {
        let _ = fs::remove_file(env_path);
    }
    Ok(())
}

impl NetworkBackend for RealNetworkBackend {
    fn load_full(&self) -> NetworkFullState {
        let dev_show = run_cap(
            "nmcli",
            &[
                "-t",
                "-f",
                "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,GENERAL.HWADDR,GENERAL.CONNECTION,GENERAL.DRIVER,IP4.ADDRESS,IP6.ADDRESS,IP4.GATEWAY,IP4.DNS",
                "device",
                "show",
            ],
        )
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o)
        .unwrap_or_default();

        let con_detail = run_cap(
            "nmcli",
            &[
                "-f",
                "connection.uuid,connection.type,connection.interface-name,ipv4.method,connection.metered,connection.zone",
                "con",
                "show",
            ],
        )
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o)
        .unwrap_or_default();

        let ethernet = parse_nmcli_ethernet(&dev_show, &con_detail);

        let radio_wifi = run_cap("nmcli", &["radio", "wifi"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default();
        let dev_status = run_cap("nmcli", &["-t", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device", "status"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default();
        let wifi_list = run_cap(
            "nmcli",
            &[
                "-t",
                "-f",
                "IN-USE,SSID,SIGNAL,SECURITY,CHAN",
                "device",
                "wifi",
                "list",
            ],
        )
        .filter(|(rc, _, _)| *rc == 0)
        .map(|(_, o, _)| o)
        .unwrap_or_default();
        let con_list = run_cap("nmcli", &["-t", "-f", "NAME,UUID,TYPE,STATE", "con", "show"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default();

        let wifi = parse_nmcli_wifi(&radio_wifi, &dev_status, &wifi_list, &con_list);

        let rfkill_json = run_cap("rfkill", &["--json"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default();
        let radio_all = run_cap("nmcli", &["radio", "all"])
            .filter(|(rc, _, _)| *rc == 0)
            .map(|(_, o, _)| o)
            .unwrap_or_default();
        let airplane = parse_rfkill_and_nmcli(&rfkill_json, &radio_all);

        let mut sources: Vec<String> = ethernet.iter().map(|e| e.iface.clone()).collect();
        if sources.is_empty() {
            sources.push("Automatic".into());
        }
        let hotspot = HotspotState {
            has_ap_adapter: wifi.has_adapter,
            wifi_iface: wifi.iface.clone(),
            active: con_list.lines().any(|l| {
                let cols = split_nmcli_terse(l);
                cols.first().is_some_and(|n| n == "Hotspot")
                    && cols.get(3).is_some_and(|s| s == "activated")
            }),
            ssid: "NFUA-Hotspot".into(),
            password: String::new(),
            band: "2.4 GHz".into(),
            source_iface: sources.first().cloned().unwrap_or_default(),
            available_sources: sources,
        };

        let vpn = parse_nmcli_vpn(&con_list);
        let proxy = load_proxy_from_paths(&proxy_json_path(), true);

        NetworkFullState {
            ethernet,
            wifi,
            airplane,
            hotspot,
            vpn,
            proxy,
        }
    }

    fn eth_connect(&self, iface: &str, connect: bool) -> Result<String, String> {
        let sub = if connect { "connect" } else { "disconnect" };
        run_mut("nmcli", &["device", sub, iface], "ethernet connect/disconnect")
    }

    fn eth_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String> {
        if uuid.is_empty() {
            return Err("No active connection profile on this interface.".into());
        }
        let val = if metered { "yes" } else { "no" };
        run_mut(
            "nmcli",
            &["con", "modify", uuid, "connection.metered", val],
            "ethernet metered toggle",
        )
    }

    fn eth_set_profile(&self, uuid: &str, private: bool) -> Result<String, String> {
        if uuid.is_empty() {
            return Err("No active connection profile on this interface.".into());
        }
        let zone = if private { "trusted" } else { "public" };
        run_mut(
            "nmcli",
            &["con", "modify", uuid, "connection.zone", zone],
            "ethernet zone change",
        )
    }

    fn eth_apply_ip(
        &self,
        uuid: &str,
        manual: bool,
        ip_cidr: &str,
        gw: &str,
        dns: &str,
    ) -> Result<String, String> {
        if uuid.is_empty() {
            return Err("No active connection profile on this interface.".into());
        }
        if manual {
            if ip_cidr.trim().is_empty() {
                return Err("Enter an IPv4 address with prefix (e.g. 198.51.100.50/24).".into());
            }
            let mut args = vec![
                "con",
                "modify",
                uuid,
                "ipv4.method",
                "manual",
                "ipv4.addresses",
                ip_cidr.trim(),
            ];
            if !gw.trim().is_empty() {
                args.push("ipv4.gateway");
                args.push(gw.trim());
            }
            if !dns.trim().is_empty() {
                args.push("ipv4.dns");
                args.push(dns.trim());
            }
            run_mut("nmcli", &args, "ethernet manual ipv4")?;
        } else {
            run_mut(
                "nmcli",
                &[
                    "con",
                    "modify",
                    uuid,
                    "ipv4.method",
                    "auto",
                    "ipv4.addresses",
                    "",
                    "ipv4.gateway",
                    "",
                    "ipv4.dns",
                    "",
                ],
                "ethernet dhcp ipv4",
            )?;
        }
        run_mut("nmcli", &["con", "up", uuid], "ethernet reactivate")
    }

    fn wifi_set_enabled(&self, on: bool) -> Result<String, String> {
        let val = if on { "on" } else { "off" };
        run_mut("nmcli", &["radio", "wifi", val], "wifi radio toggle")
    }

    fn wifi_scan(&self) -> Result<String, String> {
        run_mut("nmcli", &["device", "wifi", "rescan"], "wifi scan")
    }

    fn wifi_connect(&self, ssid: &str, password: Option<&str>) -> Result<String, String> {
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            run_mut(
                "nmcli",
                &["device", "wifi", "connect", ssid, "password", pw],
                "wifi connect",
            )
        } else {
            run_mut(
                "nmcli",
                &["device", "wifi", "connect", ssid],
                "wifi connect",
            )
        }
    }

    fn wifi_disconnect(&self, iface: &str) -> Result<String, String> {
        run_mut("nmcli", &["device", "disconnect", iface], "wifi disconnect")
    }

    fn wifi_forget(&self, ssid: &str) -> Result<String, String> {
        run_mut("nmcli", &["con", "delete", "id", ssid], "wifi forget")
    }

    fn airplane_set_all(&self, on: bool) -> Result<String, String> {
        let nm_val = if on { "off" } else { "on" };
        run_mut("nmcli", &["radio", "all", nm_val], "airplane radio all")?;
        let rf_val = if on { "block" } else { "unblock" };
        let _ = run_mut("rfkill", &[rf_val, "all"], "rfkill all");
        Ok(if on {
            "Airplane mode enabled".into()
        } else {
            "Airplane mode disabled".into()
        })
    }

    fn radio_set(&self, kind: &str, on: bool) -> Result<String, String> {
        match kind {
            "wifi" | "wwan" => {
                let val = if on { "on" } else { "off" };
                run_mut("nmcli", &["radio", kind, val], "radio toggle")
            }
            "bluetooth" => {
                let act = if on { "unblock" } else { "block" };
                run_mut("rfkill", &[act, "bluetooth"], "bluetooth rfkill")
            }
            _ => Err("Unknown radio type".into()),
        }
    }

    fn hotspot_set(
        &self,
        active: bool,
        iface: &str,
        ssid: &str,
        pass: &str,
        band: &str,
    ) -> Result<String, String> {
        if !active {
            return run_mut("nmcli", &["con", "down", "Hotspot"], "hotspot stop");
        }
        if iface.is_empty() {
            return Err("No Wi-Fi adapter with AP support detected.".into());
        }
        if ssid.trim().is_empty() {
            return Err("Enter a network name (SSID).".into());
        }
        if pass.len() < 8 {
            return Err("Hotspot password must be at least 8 characters.".into());
        }
        let nm_band = if band.contains('5') { "a" } else { "bg" };
        run_mut(
            "nmcli",
            &[
                "device",
                "wifi",
                "hotspot",
                "ifname",
                iface,
                "ssid",
                ssid.trim(),
                "band",
                nm_band,
                "password",
                pass,
            ],
            "hotspot start",
        )
    }

    fn vpn_toggle(&self, uuid: &str, connect: bool) -> Result<String, String> {
        let sub = if connect { "up" } else { "down" };
        run_mut("nmcli", &["con", sub, "uuid", uuid], "vpn toggle")
    }

    fn vpn_remove(&self, uuid: &str) -> Result<String, String> {
        run_mut("nmcli", &["con", "delete", "uuid", uuid], "vpn remove")
    }

    fn vpn_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String> {
        let val = if metered { "yes" } else { "no" };
        run_mut(
            "nmcli",
            &["con", "modify", uuid, "connection.metered", val],
            "vpn metered",
        )
    }

    fn vpn_import(&self, path: &str) -> Result<String, String> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err("Enter a path to an .ovpn or WireGuard .conf file.".into());
        }
        let lower = trimmed.to_ascii_lowercase();
        let vtype = if lower.ends_with(".conf") {
            "wireguard"
        } else if lower.ends_with(".ovpn") {
            "openvpn"
        } else {
            return Err("Supported VPN profiles: .ovpn (OpenVPN) or .conf (WireGuard).".into());
        };
        run_mut(
            "nmcli",
            &["con", "import", "type", vtype, "file", trimmed],
            "vpn import",
        )
    }

    fn proxy_apply(&self, st: &ProxyState) -> Result<String, String> {
        if is_gated() {
            return gate_err("proxy apply");
        }
        save_proxy_to_paths(st, &proxy_json_path(), &proxy_env_path())?;
        let mode = if st.manual_enabled {
            "manual"
        } else if st.auto_detect || st.use_script {
            "auto"
        } else {
            "none"
        };
        let _ = run_mut(
            "gsettings",
            &["set", "org.gnome.system.proxy", "mode", &format!("'{mode}'")],
            "gsettings proxy mode",
        );
        if mode == "auto" {
            let url = if st.use_script {
                st.script_url.trim()
            } else {
                ""
            };
            let _ = run_mut(
                "gsettings",
                &[
                    "set",
                    "org.gnome.system.proxy",
                    "autoconfig-url",
                    &format!("'{url}'"),
                ],
                "gsettings proxy script",
            );
        } else if mode == "manual" {
            let port = st.port.trim().parse::<u16>().unwrap_or(8080);
            let _ = run_mut(
                "gsettings",
                &[
                    "set",
                    "org.gnome.system.proxy.http",
                    "host",
                    &format!("'{}'", st.host.trim()),
                ],
                "gsettings proxy host",
            );
            let _ = run_mut(
                "gsettings",
                &[
                    "set",
                    "org.gnome.system.proxy.http",
                    "port",
                    &port.to_string(),
                ],
                "gsettings proxy port",
            );
        }
        Ok("Proxy settings saved".into())
    }
}

pub(crate) struct NetRenderCtx<'a> {
    pub surf: &'a mut ShmSurface,
    pub text: &'a mut TextEngine,
    pub hits: &'a mut Vec<HitRect>,
    pub text_boxes: &'a mut Vec<TextBoxGeom>,
    pub pal: &'a Palette,
    pub at: &'a AdvTheme,
    pub view: &'a RenderView<'a>,
    pub scale: f32,
}

fn draw_net_text_box(
    ctx: &mut NetRenderCtx<'_>,
    key: &str,
    val: &str,
    placeholder: &str,
    rect: [i32; 4],
) {
    let [x, y, w, h] = rect;
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let focused = ctx.view.focused_text_key == Some(key);
    let border = if focused {
        ctx.at.accent
    } else if ctx.view.hover_id == Some(key) {
        ctx.at.border
    } else {
        ctx.at.field_border
    };
    if ctx.at.modern {
        fill_round_rect(
            ctx.surf,
            x,
            y,
            w,
            h,
            ctx.at.r_input,
            ctx.at.field_bg,
            255,
        );
        stroke_round_rect(
            ctx.surf,
            x,
            y,
            w,
            h,
            ctx.at.r_input,
            if focused { 1.5 } else { 1.0 },
            border,
        );
    } else {
        ctx.surf.fill_rect(x, y, w, h, ctx.at.field_bg);
        ctx.surf.stroke_rect(x, y, w, h, s(1).max(1), border);
    }
    let tx = x + s(10);
    let text_max_x = x + w - s(8);
    let font_px = 13.5;
    let text_ink = theme::ensure_visible_on_bg(ctx.at.text, ctx.at.field_bg, 4.5);
    draw_editable_text_contents(
        ctx.surf,
        ctx.text,
        ctx.view,
        tx,
        text_max_x,
        y,
        h,
        font_px,
        ctx.scale,
        val,
        placeholder,
        focused,
        text_ink,
        ctx.at.dim,
        ctx.at.accent,
        ctx.at.accent_ink,
        ctx.at.text,
    );
    ctx.text_boxes.push(TextBoxGeom {
        key: key.into(),
        text_x: tx,
        font_px,
    });
    ctx.hits.push(HitRect {
        id: key.into(),
        x,
        y,
        w,
        h,
        cursor: CursorKind::Text,
    });
}

fn draw_section_label(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    label: &str,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let (a, _, lh) = ctx.text.line_metrics(15.0, ctx.scale, FontRole::UiBold);
    if y + lh > 0 && y < ph {
        ctx.surf.draw_text(
            ctx.text,
            x,
            y + a,
            x + w,
            label,
            15.0,
            ctx.scale,
            FontRole::UiBold,
            ctx.at.text,
        );
    }
    y + lh + s(8)
}

pub(crate) fn render_ethernet_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let loc = ctx.view.active_locale;
    let hover_id = ctx.view.hover_id;
    let Some(full) = ctx.view.network_full else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Reading Ethernet adapters (nmcli / sysfs)…"),
            ctx.scale,
        );
    };
    if full.ethernet.is_empty() {
        let rows = vec![(
            tr_for(loc, "Ethernet"),
            tr_for(loc, "No Ethernet adapters detected.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }
    let ui = ctx.view.net_ui;
    for a in &full.ethernet {
        let mut rows = vec![
            (
                tr_for(loc, "Adapter"),
                if a.conn_name.is_empty() {
                    a.iface.clone()
                } else {
                    format!("{} ({})", a.iface, a.conn_name)
                },
            ),
            (
                tr_for(loc, "Status"),
                if a.speed.is_empty() {
                    a.state.clone()
                } else {
                    format!("{} · {}", a.state, a.speed)
                },
            ),
        ];
        if !a.ipv4.is_empty() {
            rows.push((tr_for(loc, "IPv4 address"), a.ipv4.clone()));
        }
        if !a.ipv6.is_empty() {
            rows.push((tr_for(loc, "IPv6 address"), a.ipv6.clone()));
        }
        if !a.gateway.is_empty() {
            rows.push((tr_for(loc, "Default gateway"), a.gateway.clone()));
        }
        if !a.dns.is_empty() {
            rows.push((tr_for(loc, "DNS servers"), a.dns.clone()));
        }
        if !a.mac.is_empty() {
            rows.push((tr_for(loc, "MAC address"), a.mac.clone()));
        }
        if !a.driver.is_empty() {
            rows.push((tr_for(loc, "Driver"), a.driver.clone()));
        }
        y = draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);

        // Action row
        let bh = s(30);
        let mut bx = x;
        let conn_lbl = tr_for(loc, if a.connected { "Disconnect" } else { "Connect" });
        let bw1 = (ctx.text.measure_width(conn_lbl, 13.0, ctx.scale, FontRole::UiBold) + s(24))
            .max(s(96));
        if y + bh > 0 && y < ph {
            let hit_id = format!(
                "live:net_eth_{}:{}",
                if a.connected { "down" } else { "up" },
                a.iface
            );
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &hit_id,
                conn_lbl,
                bx,
                y,
                bw1,
                bh,
                !a.connected,
                true,
                hover_id,
                ctx.scale,
            );
        }
        bx += bw1 + s(8);
        let copy_lbl = tr_for(loc, "Copy properties");
        let bw2 = (ctx.text.measure_width(copy_lbl, 13.0, ctx.scale, FontRole::UiRegular) + s(22))
            .max(s(120));
        if y + bh > 0 && y < ph {
            let hit_id = format!("live:net_eth_copy:{}", a.iface);
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &hit_id,
                copy_lbl,
                bx,
                y,
                bw2,
                bh,
                false,
                true,
                hover_id,
                ctx.scale,
            );
        }
        bx += bw2 + s(8);
        let edit_lbl = tr_for(loc, "IP assignment");
        let bw3 = (ctx.text.measure_width(edit_lbl, 13.0, ctx.scale, FontRole::UiRegular) + s(22))
            .max(s(110));
        if y + bh > 0 && y < ph && !a.conn_uuid.is_empty() {
            let hit_id = format!("live:net_eth_edit:{}", a.iface);
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &hit_id,
                edit_lbl,
                bx,
                y,
                bw3,
                bh,
                false,
                true,
                hover_id,
                ctx.scale,
            );
        }
        y += bh + s(10);

        if !a.conn_uuid.is_empty() {
            let met_id = format!("live:net_eth_metered:{}", a.conn_uuid);
            y = draw_live_toggle_block(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.pal,
                loc,
                x,
                y,
                w,
                ph,
                &met_id,
                tr_for(loc, "Metered connection"),
                a.metered,
                tr_for(loc, "Set as metered connection to limit background data usage."),
                None,
                false,
                ctx.scale,
            );
            let prof_id = format!("live:net_eth_profile:{}", a.conn_uuid);
            let is_priv = a.profile == "private";
            y = draw_live_toggle_block(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.pal,
                loc,
                x,
                y,
                w,
                ph,
                &prof_id,
                tr_for(loc, "Private network profile"),
                is_priv,
                tr_for(loc, "Allow this device to be discoverable on your local network (Private vs Public)."),
                None,
                false,
                ctx.scale,
            );
        }

        if ui.eth_edit_iface.as_deref() == Some(a.iface.as_str()) {
            let card_h = s(if ui.eth_manual { 196 } else { 88 });
            if y + card_h > 0 && y < ph {
                draw_styled_card(
                    ctx.surf,
                    ctx.at,
                    x,
                    y,
                    w,
                    card_h,
                    ctx.at.card_bg,
                    ctx.at.border,
                );
            }
            let mut cy = y + s(12);
            let mode_lbl = if ui.eth_manual {
                tr_for(loc, "Manual (Static IPv4)")
            } else {
                tr_for(loc, "Automatic (DHCP)")
            };
            let mbw = s(200).min(w - s(24));
            if cy + s(28) > 0 && cy < ph {
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    "live:net_eth_mode_toggle",
                    mode_lbl,
                    x + s(12),
                    cy,
                    mbw,
                    s(28),
                    false,
                    true,
                    hover_id,
                    ctx.scale,
                );
            }
            cy += s(36);
            if ui.eth_manual {
                let fw = (w - s(24)).min(s(320));
                if cy + s(30) > 0 && cy < ph {
                    draw_net_text_box(
                        ctx,
                        "net_field:eth_ip",
                        &ui.eth_ip,
                        "IPv4/prefix (e.g. 198.51.100.50/24)",
                        [x + s(12), cy, fw, s(30)],
                    );
                }
                cy += s(36);
                if cy + s(30) > 0 && cy < ph {
                    draw_net_text_box(
                        ctx,
                        "net_field:eth_gw",
                        &ui.eth_gw,
                        "Gateway (e.g. 198.51.100.1)",
                        [x + s(12), cy, fw, s(30)],
                    );
                }
                cy += s(36);
                if cy + s(30) > 0 && cy < ph {
                    draw_net_text_box(
                        ctx,
                        "net_field:eth_dns",
                        &ui.eth_dns,
                        "DNS (e.g. 1.1.1.1, 8.8.8.8)",
                        [x + s(12), cy, fw, s(30)],
                    );
                }
                cy += s(38);
            }
            if cy + s(28) > 0 && cy < ph {
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    "live:net_eth_ip_save",
                    tr_for(loc, "Save"),
                    x + s(12),
                    cy,
                    s(88),
                    s(28),
                    true,
                    true,
                    hover_id,
                    ctx.scale,
                );
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    "live:net_eth_ip_cancel",
                    tr_for(loc, "Cancel"),
                    x + s(108),
                    cy,
                    s(88),
                    s(28),
                    false,
                    true,
                    hover_id,
                    ctx.scale,
                );
            }
            y += card_h + s(10);
        }
    }
    y
}

pub(crate) fn render_wifi_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let loc = ctx.view.active_locale;
    let hover_id = ctx.view.hover_id;
    let Some(full) = ctx.view.network_full else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Scanning Wi-Fi adapters and networks…"),
            ctx.scale,
        );
    };
    let wifi = &full.wifi;
    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_wifi_toggle",
        tr_for(loc, "Wi-Fi"),
        wifi.enabled && wifi.has_adapter,
        if wifi.has_adapter {
            tr_for(loc, "Turn Wi-Fi wireless radio on or off.")
        } else {
            tr_for(loc, "No Wi-Fi adapter detected on this PC.")
        },
        None,
        false,
        ctx.scale,
    );

    if !wifi.has_adapter {
        let rows = vec![(
            tr_for(loc, "Wi-Fi hardware"),
            tr_for(loc, "No Wi-Fi adapter detected").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }

    let bh = s(30);
    if y + bh > 0 && y < ph {
        draw_styled_btn(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.at,
            "live:net_wifi_scan",
            tr_for(loc, "Refresh / Scan"),
            x,
            y,
            s(132),
            bh,
            false,
            wifi.enabled,
            hover_id,
            ctx.scale,
        );
        draw_styled_btn(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.at,
            "live:net_wifi_known_toggle",
            tr_for(loc, "Manage known networks"),
            x + s(140),
            y,
            s(190),
            bh,
            false,
            true,
            hover_id,
            ctx.scale,
        );
    }
    y += bh + s(12);

    let ui = ctx.view.net_ui;
    if ui.wifi_show_known {
        y = draw_section_label(ctx, x, y, w, ph, tr_for(loc, "Known networks"));
        if wifi.saved_ssids.is_empty() {
            let rows = vec![(
                tr_for(loc, "Saved profiles"),
                tr_for(loc, "No saved Wi-Fi networks").into(),
            )];
            y = draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
        } else {
            for ssid in &wifi.saved_ssids {
                let rh = s(42);
                if y + rh > 0 && y < ph {
                    draw_styled_card(
                        ctx.surf,
                        ctx.at,
                        x,
                        y,
                        w,
                        rh,
                        ctx.at.card_bg,
                        ctx.at.border,
                    );
                    let (a, _, lh) = ctx.text.line_metrics(13.5, ctx.scale, FontRole::UiBold);
                    ctx.surf.draw_text(
                        ctx.text,
                        x + s(12),
                        y + (rh - lh) / 2 + a,
                        x + w - s(110),
                        ssid,
                        13.5,
                        ctx.scale,
                        FontRole::UiBold,
                        ctx.at.text,
                    );
                    let fid = format!("live:net_wifi_forget:{ssid}");
                    draw_styled_btn(
                        ctx.surf,
                        ctx.text,
                        ctx.hits,
                        ctx.at,
                        &fid,
                        tr_for(loc, "Forget"),
                        x + w - s(92),
                        y + s(6),
                        s(80),
                        s(30),
                        false,
                        true,
                        hover_id,
                        ctx.scale,
                    );
                }
                y += rh + s(6);
            }
        }
        y += s(6);
    }

    y = draw_section_label(ctx, x, y, w, ph, tr_for(loc, "Available networks"));
    if !wifi.enabled {
        let rows = vec![(
            tr_for(loc, "Wi-Fi"),
            tr_for(loc, "Turn on Wi-Fi to see available networks.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }
    if wifi.networks.is_empty() {
        let rows = vec![(
            tr_for(loc, "Networks"),
            tr_for(loc, "No Wi-Fi networks found nearby.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }

    for ap in &wifi.networks {
        let rh = s(54);
        if y + rh > 0 && y < ph {
            let bg = if ap.in_use {
                blend_rgb(ctx.at.accent, ctx.at.card_bg, 0.10)
            } else {
                ctx.at.card_bg
            };
            draw_styled_card(ctx.surf, ctx.at, x, y, w, rh, bg, ctx.at.border);
            let (a, _, _) = ctx.text.line_metrics(14.0, ctx.scale, FontRole::UiBold);
            let title = if ap.in_use {
                format!("{} · {}", ap.ssid, tr_for(loc, "Connected"))
            } else {
                ap.ssid.clone()
            };
            ctx.surf.draw_text(
                ctx.text,
                x + s(12),
                y + s(8) + a,
                x + w - s(190),
                &title,
                14.0,
                ctx.scale,
                FontRole::UiBold,
                ctx.at.text,
            );
            let sec_txt = if ap.security.is_empty() || ap.security == "--" {
                tr_for(loc, "Open")
            } else {
                ap.security.as_str()
            };
            let sub = if ap.band.is_empty() {
                format!("{}% · {sec_txt}", ap.signal)
            } else {
                format!("{}% · {} · {sec_txt}", ap.signal, ap.band)
            };
            let (sa, _, _) = ctx.text.line_metrics(12.0, ctx.scale, FontRole::UiRegular);
            ctx.surf.draw_text(
                ctx.text,
                x + s(12),
                y + s(29) + sa,
                x + w - s(190),
                &sub,
                12.0,
                ctx.scale,
                FontRole::UiRegular,
                ctx.at.dim,
            );
            let act_id = if ap.in_use {
                format!("live:net_wifi_disc:{}", wifi.iface)
            } else {
                format!("live:net_wifi_conn:{}", ap.ssid)
            };
            let act_lbl = tr_for(loc, if ap.in_use { "Disconnect" } else { "Connect" });
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &act_id,
                act_lbl,
                x + w - s(106),
                y + s(12),
                s(94),
                s(30),
                !ap.in_use,
                true,
                hover_id,
                ctx.scale,
            );
            if ap.saved && !ap.in_use {
                let fid = format!("live:net_wifi_forget:{}", ap.ssid);
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    &fid,
                    tr_for(loc, "Forget"),
                    x + w - s(188),
                    y + s(12),
                    s(74),
                    s(30),
                    false,
                    true,
                    hover_id,
                    ctx.scale,
                );
            }
        }
        y += rh + s(6);
        if ui.wifi_connect_ssid.as_deref() == Some(ap.ssid.as_str()) {
            let ph_h = s(78);
            if y + ph_h > 0 && y < ph {
                draw_styled_card(
                    ctx.surf,
                    ctx.at,
                    x,
                    y,
                    w,
                    ph_h,
                    ctx.at.card_bg,
                    ctx.at.accent,
                );
                let fw = (w - s(130)).max(s(160));
                draw_net_text_box(
                    ctx,
                    "net_field:wifi_pass",
                    &ui.wifi_pass,
                    tr_for(loc, "Enter network security key"),
                    [x + s(12), y + s(12), fw, s(30)],
                );
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    "live:net_wifi_pass_join",
                    tr_for(loc, "Connect"),
                    x + s(20) + fw,
                    y + s(12),
                    s(94),
                    s(30),
                    true,
                    true,
                    hover_id,
                    ctx.scale,
                );
                draw_styled_btn(
                    ctx.surf,
                    ctx.text,
                    ctx.hits,
                    ctx.at,
                    "live:net_wifi_pass_cancel",
                    tr_for(loc, "Cancel"),
                    x + s(12),
                    y + s(46),
                    s(80),
                    s(24),
                    false,
                    true,
                    hover_id,
                    ctx.scale,
                );
            }
            y += ph_h + s(6);
        }
    }
    y
}

pub(crate) fn render_airplane_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let loc = ctx.view.active_locale;
    let Some(full) = ctx.view.network_full else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Reading wireless radio states (rfkill / nmcli)…"),
            ctx.scale,
        );
    };
    let ap = &full.airplane;
    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_airplane_all",
        tr_for(loc, "Airplane mode"),
        ap.airplane_on,
        tr_for(loc, "Turn off all wireless communication (Wi-Fi, Bluetooth, mobile broadband)."),
        None,
        false,
        ctx.scale,
    );

    if !ap.wifi_present && !ap.bt_present && !ap.wwan_present {
        let rows = vec![(
            tr_for(loc, "Wireless devices"),
            tr_for(loc, "No wireless radios detected on this PC.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }

    y = draw_section_label(ctx, x, y, w, ph, tr_for(loc, "Wireless devices"));
    if ap.wifi_present {
        let desc = if ap.wifi_hard {
            tr_for(loc, "Blocked by hardware switch.")
        } else {
            tr_for(loc, "Toggle Wi-Fi wireless radio independently.")
        };
        y = draw_live_toggle_block(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.pal,
            loc,
            x,
            y,
            w,
            ph,
            "live:net_radio_wifi",
            tr_for(loc, "Wi-Fi"),
            ap.wifi_on,
            desc,
            None,
            false,
            ctx.scale,
        );
    }
    if ap.bt_present {
        let desc = if ap.bt_hard {
            tr_for(loc, "Blocked by hardware switch.")
        } else {
            tr_for(loc, "Toggle Bluetooth wireless radio independently.")
        };
        y = draw_live_toggle_block(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.pal,
            loc,
            x,
            y,
            w,
            ph,
            "live:net_radio_bluetooth",
            tr_for(loc, "Bluetooth"),
            ap.bt_on,
            desc,
            None,
            false,
            ctx.scale,
        );
    }
    if ap.wwan_present {
        y = draw_live_toggle_block(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.pal,
            loc,
            x,
            y,
            w,
            ph,
            "live:net_radio_wwan",
            tr_for(loc, "Cellular / WWAN"),
            ap.wwan_on,
            tr_for(loc, "Toggle mobile broadband radio independently."),
            None,
            false,
            ctx.scale,
        );
    }
    y
}

pub(crate) fn render_hotspot_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let loc = ctx.view.active_locale;
    let hover_id = ctx.view.hover_id;
    let Some(full) = ctx.view.network_full else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Checking Wi-Fi AP / hotspot capability…"),
            ctx.scale,
        );
    };
    let hs = &full.hotspot;
    let ui = ctx.view.net_ui;

    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_hotspot_toggle",
        tr_for(loc, "Share my Internet connection with other devices"),
        hs.active && hs.has_ap_adapter,
        if hs.has_ap_adapter {
            tr_for(loc, "Turn your PC into a Wi-Fi mobile hotspot.")
        } else {
            tr_for(loc, "No Wi-Fi adapter with AP/Hotspot support detected on this PC.")
        },
        None,
        false,
        ctx.scale,
    );

    if !hs.has_ap_adapter {
        let rows = vec![(
            tr_for(loc, "Mobile hotspot"),
            tr_for(loc, "Unavailable: a Wi-Fi adapter supporting AP mode is required.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }

    let card_h = s(228);
    if y + card_h > 0 && y < ph {
        draw_styled_card(
            ctx.surf,
            ctx.at,
            x,
            y,
            w,
            card_h,
            ctx.at.card_bg,
            ctx.at.border,
        );
    }
    let fw = (w - s(24)).min(s(340));
    let mut cy = y + s(12);
    let (la, _, lh) = ctx.text.line_metrics(12.5, ctx.scale, FontRole::UiBold);
    if cy + lh > 0 && cy < ph {
        ctx.surf.draw_text(
            ctx.text,
            x + s(12),
            cy + la,
            x + w - s(12),
            tr_for(loc, "Share my Internet connection from"),
            12.5,
            ctx.scale,
            FontRole::UiBold,
            ctx.at.text,
        );
    }
    cy += lh + s(4);
    if cy + s(30) > 0 && cy < ph {
        let cur_src = if ui.hotspot_source.is_empty() {
            hs.source_iface.as_str()
        } else {
            ui.hotspot_source.as_str()
        };
        draw_styled_combo(
            ctx.surf,
            ctx.text,
            ctx.at,
            x + s(12),
            cy,
            fw,
            s(30),
            cur_src,
            ctx.view.hover_id == Some("live:net_hotspot_source"),
            ctx.scale,
        );
        ctx.hits.push(HitRect {
            id: "live:net_hotspot_source".into(),
            x: x + s(12),
            y: cy,
            w: fw,
            h: s(30),
            cursor: CursorKind::Pointer,
        });
    }
    cy += s(38);
    if cy + s(30) > 0 && cy < ph {
        draw_net_text_box(
            ctx,
            "net_field:hotspot_ssid",
            &ui.hotspot_ssid,
            tr_for(loc, "Network name (SSID)"),
            [x + s(12), cy, fw, s(30)],
        );
    }
    cy += s(36);
    if cy + s(30) > 0 && cy < ph {
        draw_net_text_box(
            ctx,
            "net_field:hotspot_pass",
            &ui.hotspot_pass,
            tr_for(loc, "Network password (min 8 chars)"),
            [x + s(12), cy, fw, s(30)],
        );
    }
    cy += s(38);
    if cy + s(30) > 0 && cy < ph {
        draw_styled_combo(
            ctx.surf,
            ctx.text,
            ctx.at,
            x + s(12),
            cy,
            s(160),
            s(30),
            &ui.hotspot_band,
            ctx.view.hover_id == Some("live:net_hotspot_band"),
            ctx.scale,
        );
        ctx.hits.push(HitRect {
            id: "live:net_hotspot_band".into(),
            x: x + s(12),
            y: cy,
            w: s(160),
            h: s(30),
            cursor: CursorKind::Pointer,
        });
        draw_styled_btn(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.at,
            "live:net_hotspot_apply",
            tr_for(loc, "Save & Apply"),
            x + s(184),
            cy,
            s(120),
            s(30),
            true,
            true,
            hover_id,
            ctx.scale,
        );
    }
    y + card_h + s(10)
}

pub(crate) fn render_vpn_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let loc = ctx.view.active_locale;
    let hover_id = ctx.view.hover_id;
    let Some(full) = ctx.view.network_full else {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Reading VPN connections (nmcli)…"),
            ctx.scale,
        );
    };
    let ui = ctx.view.net_ui;
    let bh = s(32);
    if y + bh > 0 && y < ph {
        draw_styled_btn(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.at,
            "live:net_vpn_add_toggle",
            tr_for(loc, "Add a VPN connection"),
            x,
            y,
            s(190),
            bh,
            true,
            true,
            hover_id,
            ctx.scale,
        );
    }
    y += bh + s(10);

    if ui.vpn_add_open {
        let fh = s(88);
        if y + fh > 0 && y < ph {
            draw_styled_card(
                ctx.surf,
                ctx.at,
                x,
                y,
                w,
                fh,
                ctx.at.card_bg,
                ctx.at.accent,
            );
            let fw = (w - s(130)).max(s(180));
            draw_net_text_box(
                ctx,
                "net_field:vpn_import",
                &ui.vpn_import_path,
                tr_for(loc, "Path to .ovpn or WireGuard .conf file"),
                [x + s(12), y + s(12), fw, s(30)],
            );
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                "live:net_vpn_import",
                tr_for(loc, "Import"),
                x + s(20) + fw,
                y + s(12),
                s(92),
                s(30),
                true,
                true,
                hover_id,
                ctx.scale,
            );
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                "live:net_vpn_add_toggle",
                tr_for(loc, "Cancel"),
                x + s(12),
                y + s(48),
                s(84),
                s(28),
                false,
                true,
                hover_id,
                ctx.scale,
            );
        }
        y += fh + s(10);
    }

    if full.vpn.connections.is_empty() {
        let rows = vec![(
            tr_for(loc, "VPN connections"),
            tr_for(loc, "No VPN connections configured. Import an .ovpn or WireGuard .conf profile above.").into(),
        )];
        return draw_kv_card(ctx.surf, ctx.text, ctx.at, x, y, w, ph, &rows, ctx.scale);
    }

    for v in &full.vpn.connections {
        let rh = s(56);
        if y + rh > 0 && y < ph {
            draw_styled_card(
                ctx.surf,
                ctx.at,
                x,
                y,
                w,
                rh,
                ctx.at.card_bg,
                ctx.at.border,
            );
            let (a, _, _) = ctx.text.line_metrics(14.0, ctx.scale, FontRole::UiBold);
            ctx.surf.draw_text(
                ctx.text,
                x + s(12),
                y + s(8) + a,
                x + w - s(210),
                &v.name,
                14.0,
                ctx.scale,
                FontRole::UiBold,
                ctx.at.text,
            );
            let sub = format!(
                "{} · {}",
                v.vpn_type,
                tr_for(loc, if v.active { "Connected" } else { "Disconnected" })
            );
            let (sa, _, _) = ctx.text.line_metrics(12.0, ctx.scale, FontRole::UiRegular);
            ctx.surf.draw_text(
                ctx.text,
                x + s(12),
                y + s(30) + sa,
                x + w - s(210),
                &sub,
                12.0,
                ctx.scale,
                FontRole::UiRegular,
                ctx.at.dim,
            );
            let tid = format!(
                "live:net_vpn_{}:{}",
                if v.active { "down" } else { "up" },
                v.uuid
            );
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &tid,
                tr_for(loc, if v.active { "Disconnect" } else { "Connect" }),
                x + w - s(192),
                y + s(13),
                s(94),
                s(30),
                !v.active,
                true,
                hover_id,
                ctx.scale,
            );
            let rid = format!("live:net_vpn_rm:{}", v.uuid);
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                &rid,
                tr_for(loc, "Remove"),
                x + w - s(90),
                y + s(13),
                s(78),
                s(30),
                false,
                true,
                hover_id,
                ctx.scale,
            );
        }
        y += rh + s(8);
    }
    y
}

pub(crate) fn render_proxy_page(
    ctx: &mut NetRenderCtx<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
) -> i32 {
    let scale = ctx.scale;
    let s = |v: i32| sc(v, scale);
    let loc = ctx.view.active_locale;
    let hover_id = ctx.view.hover_id;
    if ctx.view.network_full.is_none() {
        return draw_loading_card(
            ctx.surf,
            ctx.text,
            ctx.at,
            x,
            y,
            w,
            ph,
            tr_for(loc, "Loading proxy settings…"),
            ctx.scale,
        );
    }
    let ui = ctx.view.net_ui;

    y = draw_section_label(ctx, x, y, w, ph, tr_for(loc, "Automatic proxy setup"));
    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_proxy_auto_detect",
        tr_for(loc, "Automatically detect settings"),
        ui.proxy_auto_detect,
        tr_for(loc, "Use Web Proxy Auto-Discovery (WPAD) when available."),
        None,
        false,
        ctx.scale,
    );
    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_proxy_use_script",
        tr_for(loc, "Use setup script"),
        ui.proxy_use_script,
        tr_for(loc, "Use an automatic configuration script (.pac) URL."),
        None,
        false,
        ctx.scale,
    );

    let fw = (w - s(24)).min(s(360));
    if ui.proxy_use_script {
        let bh = s(44);
        if y + bh > 0 && y < ph {
            draw_net_text_box(
                ctx,
                "net_field:proxy_script",
                &ui.proxy_script_url,
                "http://proxy.example.com/proxy.pac",
                [x, y, fw, s(30)],
            );
            draw_styled_btn(
                ctx.surf,
                ctx.text,
                ctx.hits,
                ctx.at,
                "live:net_proxy_save",
                tr_for(loc, "Save"),
                x + fw + s(8),
                y,
                s(88),
                s(30),
                true,
                true,
                hover_id,
                ctx.scale,
            );
        }
        y += bh + s(6);
    }

    y += s(8);
    y = draw_section_label(ctx, x, y, w, ph, tr_for(loc, "Manual proxy setup"));
    y = draw_live_toggle_block(
        ctx.surf,
        ctx.text,
        ctx.hits,
        ctx.pal,
        loc,
        x,
        y,
        w,
        ph,
        "live:net_proxy_manual",
        tr_for(loc, "Use a proxy server"),
        ui.proxy_manual,
        tr_for(loc, "Route HTTP/HTTPS traffic through a specific proxy server."),
        None,
        false,
        ctx.scale,
    );

    let card_h = s(174);
    if y + card_h > 0 && y < ph {
        draw_styled_card(
            ctx.surf,
            ctx.at,
            x,
            y,
            w,
            card_h,
            ctx.at.card_bg,
            ctx.at.border,
        );
    }
    let mut cy = y + s(12);
    let host_w = (w - s(130)).min(s(260));
    if cy + s(30) > 0 && cy < ph {
        draw_net_text_box(
            ctx,
            "net_field:proxy_host",
            &ui.proxy_host,
            tr_for(loc, "Address (e.g. 127.0.0.1)"),
            [x + s(12), cy, host_w, s(30)],
        );
        draw_net_text_box(
            ctx,
            "net_field:proxy_port",
            &ui.proxy_port,
            tr_for(loc, "Port"),
            [x + s(20) + host_w, cy, s(88), s(30)],
        );
    }
    cy += s(38);
    let (ba, _, blh) = ctx.text.line_metrics(12.0, ctx.scale, FontRole::UiRegular);
    if cy + blh > 0 && cy < ph {
        let lbl = tr_for(
            loc,
            "Don't use the proxy server for addresses beginning with:",
        );
        ctx.surf.draw_text(
            ctx.text,
            x + s(12),
            cy + ba,
            x + w - s(12),
            lbl,
            12.0,
            ctx.scale,
            FontRole::UiRegular,
            ctx.at.dim,
        );
    }
    cy += blh + s(4);
    if cy + s(30) > 0 && cy < ph {
        draw_net_text_box(
            ctx,
            "net_field:proxy_bypass",
            &ui.proxy_bypass,
            "localhost, 127.0.0.0/8, ::1",
            [x + s(12), cy, (w - s(24)).min(s(420)), s(30)],
        );
    }
    cy += s(38);
    if cy + s(30) > 0 && cy < ph {
        draw_styled_btn(
            ctx.surf,
            ctx.text,
            ctx.hits,
            ctx.at,
            "live:net_proxy_save",
            tr_for(loc, "Save"),
            x + s(12),
            cy,
            s(96),
            s(30),
            true,
            true,
            hover_id,
            ctx.scale,
        );
    }
    y += card_h + s(10);
    draw_wrapped_dim(
        ctx.surf,
        ctx.text,
        x,
        y,
        w,
        ph,
        tr_for(
            loc,
            "Applies to org.gnome.system.proxy and ~/.config/environment.d/60-nfua-proxy.conf.",
        ),
        12.0,
        ctx.pal.dim,
        ctx.scale,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockNetworkBackend {
        state: RefCell<NetworkFullState>,
    }

    impl MockNetworkBackend {
        fn sample() -> Self {
            Self {
                state: RefCell::new(NetworkFullState {
                    ethernet: vec![EthernetAdapter {
                        iface: "enp5s0".into(),
                        conn_name: "Wired connection 1".into(),
                        conn_uuid: "uuid-eth-1".into(),
                        state: "Connected".into(),
                        connected: true,
                        speed: "2.5 Gbps".into(),
                        ipv4: "192.168.1.50/24".into(),
                        ipv6: String::new(),
                        gateway: "192.168.1.1".into(),
                        dns: "1.1.1.1".into(),
                        mac: "AA:BB:CC:DD:EE:FF".into(),
                        driver: "r8169".into(),
                        ipv4_method: "auto".into(),
                        metered: false,
                        profile: "public".into(),
                    }],
                    wifi: WifiState {
                        has_adapter: true,
                        iface: "wlan0".into(),
                        enabled: true,
                        networks: vec![WifiAp {
                            ssid: "HomeNet".into(),
                            signal: 88,
                            security: "WPA2".into(),
                            in_use: true,
                            saved: true,
                            band: "5 GHz".into(),
                        }],
                        saved_ssids: vec!["HomeNet".into()],
                    },
                    airplane: AirplaneState {
                        airplane_on: false,
                        wifi_present: true,
                        wifi_on: true,
                        wifi_hard: false,
                        bt_present: true,
                        bt_on: true,
                        bt_hard: false,
                        wwan_present: false,
                        wwan_on: false,
                    },
                    hotspot: HotspotState {
                        has_ap_adapter: true,
                        wifi_iface: "wlan0".into(),
                        active: false,
                        ssid: "NFUA-Hotspot".into(),
                        password: String::new(),
                        band: "2.4 GHz".into(),
                        source_iface: "enp5s0".into(),
                        available_sources: vec!["enp5s0".into()],
                    },
                    vpn: VpnState {
                        connections: vec![VpnConn {
                            name: "wg0".into(),
                            uuid: "uuid-wg-1".into(),
                            vpn_type: "WireGuard".into(),
                            active: false,
                            metered: false,
                        }],
                    },
                    proxy: ProxyState::default(),
                }),
            }
        }
    }

    impl NetworkBackend for MockNetworkBackend {
        fn load_full(&self) -> NetworkFullState {
            self.state.borrow().clone()
        }
        fn eth_connect(&self, iface: &str, connect: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(a) = s.ethernet.iter_mut().find(|a| a.iface == iface) {
                a.connected = connect;
                a.state = if connect {
                    "Connected".into()
                } else {
                    "Disconnected".into()
                };
            }
            Ok("ok".into())
        }
        fn eth_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(a) = s.ethernet.iter_mut().find(|a| a.conn_uuid == uuid) {
                a.metered = metered;
            }
            Ok("ok".into())
        }
        fn eth_set_profile(&self, uuid: &str, private: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(a) = s.ethernet.iter_mut().find(|a| a.conn_uuid == uuid) {
                a.profile = if private {
                    "private".into()
                } else {
                    "public".into()
                };
            }
            Ok("ok".into())
        }
        fn eth_apply_ip(
            &self,
            uuid: &str,
            manual: bool,
            ip_cidr: &str,
            gw: &str,
            dns: &str,
        ) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(a) = s.ethernet.iter_mut().find(|a| a.conn_uuid == uuid) {
                a.ipv4_method = if manual { "manual".into() } else { "auto".into() };
                if manual {
                    a.ipv4 = ip_cidr.into();
                    a.gateway = gw.into();
                    a.dns = dns.into();
                }
            }
            Ok("ok".into())
        }
        fn wifi_set_enabled(&self, on: bool) -> Result<String, String> {
            self.state.borrow_mut().wifi.enabled = on;
            Ok("ok".into())
        }
        fn wifi_scan(&self) -> Result<String, String> {
            Ok("ok".into())
        }
        fn wifi_connect(&self, ssid: &str, _password: Option<&str>) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            for n in &mut s.wifi.networks {
                n.in_use = n.ssid == ssid;
            }
            Ok("ok".into())
        }
        fn wifi_disconnect(&self, _iface: &str) -> Result<String, String> {
            for n in &mut self.state.borrow_mut().wifi.networks {
                n.in_use = false;
            }
            Ok("ok".into())
        }
        fn wifi_forget(&self, ssid: &str) -> Result<String, String> {
            self.state
                .borrow_mut()
                .wifi
                .saved_ssids
                .retain(|x| x != ssid);
            Ok("ok".into())
        }
        fn airplane_set_all(&self, on: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            s.airplane.airplane_on = on;
            s.airplane.wifi_on = !on;
            s.airplane.bt_on = !on;
            Ok("ok".into())
        }
        fn radio_set(&self, kind: &str, on: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            match kind {
                "wifi" => s.airplane.wifi_on = on,
                "bluetooth" => s.airplane.bt_on = on,
                "wwan" => s.airplane.wwan_on = on,
                _ => {}
            }
            s.airplane.airplane_on = !s.airplane.wifi_on && !s.airplane.bt_on;
            Ok("ok".into())
        }
        fn hotspot_set(
            &self,
            active: bool,
            _iface: &str,
            ssid: &str,
            pass: &str,
            band: &str,
        ) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            s.hotspot.active = active;
            s.hotspot.ssid = ssid.into();
            s.hotspot.password = pass.into();
            s.hotspot.band = band.into();
            Ok("ok".into())
        }
        fn vpn_toggle(&self, uuid: &str, connect: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(v) = s.vpn.connections.iter_mut().find(|c| c.uuid == uuid) {
                v.active = connect;
            }
            Ok("ok".into())
        }
        fn vpn_remove(&self, uuid: &str) -> Result<String, String> {
            self.state
                .borrow_mut()
                .vpn
                .connections
                .retain(|c| c.uuid != uuid);
            Ok("ok".into())
        }
        fn vpn_set_metered(&self, uuid: &str, metered: bool) -> Result<String, String> {
            let mut s = self.state.borrow_mut();
            if let Some(v) = s.vpn.connections.iter_mut().find(|c| c.uuid == uuid) {
                v.metered = metered;
            }
            Ok("ok".into())
        }
        fn vpn_import(&self, path: &str) -> Result<String, String> {
            self.state.borrow_mut().vpn.connections.push(VpnConn {
                name: Path::new(path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("imported")
                    .into(),
                uuid: "uuid-new".into(),
                vpn_type: "WireGuard".into(),
                active: false,
                metered: false,
            });
            Ok("ok".into())
        }
        fn proxy_apply(&self, st: &ProxyState) -> Result<String, String> {
            self.state.borrow_mut().proxy = st.clone();
            Ok("ok".into())
        }
    }

    #[test]
    fn parsers_handle_ethernet_wifi_rfkill_vpn() {
        let dev_show = "\
GENERAL.DEVICE:enp5s0
GENERAL.TYPE:ethernet
GENERAL.STATE:100 (connected)
GENERAL.HWADDR:AA:BB:CC:DD:EE:FF
GENERAL.CONNECTION:Wired connection 1
GENERAL.DRIVER:r8169
IP4.ADDRESS[1]:192.168.1.50/24
IP4.GATEWAY:192.168.1.1
IP4.DNS[1]:1.1.1.1
";
        let con_show = "\
connection.uuid:1111-2222
connection.type:802-3-ethernet
connection.interface-name:enp5s0
ipv4.method:manual
connection.metered:yes
connection.zone:trusted
";
        let eth = parse_nmcli_ethernet(dev_show, con_show);
        assert_eq!(eth.len(), 1);
        assert!(eth[0].connected);
        assert_eq!(eth[0].ipv4, "192.168.1.50/24");
        assert_eq!(eth[0].ipv4_method, "manual");
        assert!(eth[0].metered);
        assert_eq!(eth[0].profile, "private");

        let wifi = parse_nmcli_wifi(
            "enabled",
            "wlan0:wifi:connected:HomeNet\n",
            "*:HomeNet:90:WPA2:36\n :GuestNet:45:--:6\n",
            "HomeNet:u1:802-11-wireless:activated\n",
        );
        assert!(wifi.has_adapter);
        assert!(wifi.enabled);
        assert_eq!(wifi.networks.len(), 2);
        assert!(wifi.networks[0].in_use);
        assert_eq!(wifi.networks[0].band, "5 GHz");
        assert!(wifi.networks[0].saved);

        let rf = r#"{"rfkilldevices":[{"type":"wlan","soft":"blocked","hard":"unblocked"},{"type":"bluetooth","soft":"blocked","hard":"unblocked"}]}"#;
        let ap = parse_rfkill_and_nmcli(rf, "");
        assert!(ap.airplane_on);
        assert!(ap.wifi_present && !ap.wifi_on);
        assert!(ap.bt_present && !ap.bt_on);

        let vpn = parse_nmcli_vpn("work-wg:u-wg:wireguard:activated\noffice:u-ovpn:vpn:disconnected\n");
        assert_eq!(vpn.connections.len(), 2);
        assert!(vpn.connections[0].active);
        assert_eq!(vpn.connections[0].vpn_type, "WireGuard");
    }

    #[test]
    fn mock_backend_mutations_never_touch_real_system() {
        let b = MockNetworkBackend::sample();
        b.eth_set_metered("uuid-eth-1", true).unwrap();
        b.eth_set_profile("uuid-eth-1", true).unwrap();
        b.airplane_set_all(true).unwrap();
        assert!(b.load_full().airplane.airplane_on);
        b.radio_set("wifi", true).unwrap();
        assert!(!b.load_full().airplane.airplane_on);
        b.hotspot_set(true, "wlan0", "MyHotspot", "secret123", "5 GHz")
            .unwrap();
        assert!(b.load_full().hotspot.active);
        b.vpn_toggle("uuid-wg-1", true).unwrap();
        assert!(b.load_full().vpn.connections[0].active);
        b.vpn_import("/tmp/test.conf").unwrap();
        assert_eq!(b.load_full().vpn.connections.len(), 2);
        assert!(RealNetworkBackend.airplane_set_all(true).is_err());
    }

    #[test]
    fn proxy_json_and_env_roundtrip_in_temp_dir() {
        let dir = std::env::temp_dir().join(format!("nfua_proxy_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jp = dir.join("proxy.json");
        let ep = dir.join("60-nfua-proxy.conf");
        let st = ProxyState {
            auto_detect: false,
            use_script: false,
            script_url: String::new(),
            manual_enabled: true,
            host: "10.0.0.2".into(),
            port: "3128".into(),
            bypass: "localhost, 10.0.0.0/8".into(),
        };
        save_proxy_to_paths(&st, &jp, &ep).unwrap();
        let loaded = load_proxy_from_paths(&jp, false);
        assert_eq!(loaded, st);
        let env_txt = fs::read_to_string(&ep).unwrap();
        assert!(env_txt.contains("http_proxy=http://10.0.0.2:3128/"));
        let _ = fs::remove_dir_all(&dir);
    }
}
