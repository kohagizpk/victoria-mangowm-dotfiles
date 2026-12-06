//! Collectors on demand.
//!
//! The set of consumers is computed from the enabled chips of `bar_layout`
//! (all outputs share one collector) plus the leases of connected panels.
//! A resource starts on the 0 → 1 transition and on 1 → 0 its timers are
//! removed, FDs closed, D-Bus match rules dropped and children reaped.
//!
//! Telemetry never forks: `/proc/stat`, `/proc/meminfo`, hwmon,
//! `/proc/net/dev` plus an rtnetlink socket for links and IPv4 addresses,
//! `power_supply` with kobject uevents. One timer per interval in use.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{json, Value};
use smithay_client_toolkit::reexports::calloop::{
    generic::Generic,
    timer::{TimeoutAction, Timer},
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use victoria_common::config::{BarLayout, Module, Quick};
use victoria_common::ipc::Topic;

use crate::App;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resource {
    Mango,
    Audio,
    Cpu,
    Memory,
    Temperature,
    Network,
    Battery,
    Clock,
    Weather,
    Cava,
    Mpris,
    Tray,
}

impl Resource {
    pub const ALL: [Resource; 12] = [
        Resource::Mango,
        Resource::Audio,
        Resource::Cpu,
        Resource::Memory,
        Resource::Temperature,
        Resource::Network,
        Resource::Battery,
        Resource::Clock,
        Resource::Weather,
        Resource::Cava,
        Resource::Mpris,
        Resource::Tray,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Resource::Mango => "mango",
            Resource::Audio => "audio",
            Resource::Cpu => "cpu",
            Resource::Memory => "memory",
            Resource::Temperature => "temperature",
            Resource::Network => "network",
            Resource::Battery => "battery",
            Resource::Clock => "clock",
            Resource::Weather => "weather",
            Resource::Cava => "cava",
            Resource::Mpris => "mpris",
            Resource::Tray => "tray",
        }
    }

    /// Periodic resources sampled by an interval timer.
    pub fn periodic(self) -> bool {
        matches!(
            self,
            Resource::Cpu | Resource::Memory | Resource::Temperature | Resource::Network
        )
    }
}

pub fn module_resource(m: Module) -> Option<Resource> {
    Some(match m {
        Module::Tags | Module::Keyboard | Module::Focus => Resource::Mango,
        Module::Mic | Module::Audio => Resource::Audio,
        Module::Cpu => Resource::Cpu,
        Module::Memory => Resource::Memory,
        Module::Temperature => Resource::Temperature,
        Module::Network => Resource::Network,
        Module::Battery => Resource::Battery,
        Module::Clock => Resource::Clock,
        Module::Weather => Resource::Weather,
        Module::Cava => Resource::Cava,
        Module::Mpris => Resource::Mpris,
        Module::Tray => Resource::Tray,
        _ => return None,
    })
}

pub fn topic_resource(t: Topic) -> Option<Resource> {
    Some(match t {
        Topic::Audio => Resource::Audio,
        Topic::Weather => Resource::Weather,
        Topic::Media => Resource::Mpris,
        Topic::Tray => Resource::Tray,
        Topic::Monitors | Topic::Clients => Resource::Mango,
        _ => return None,
    })
}

/// Everything that decides demand.
pub struct DemandInput<'a> {
    pub layout: &'a BarLayout,
    pub enable_mpris: bool,
    pub quick: &'a Quick,
    pub leases: &'a HashMap<Topic, usize>,
    /// Outputs that currently show a bar (0 = headless: nothing visible).
    pub outputs: usize,
}

/// Consumers per resource. The PiP watcher is a permanent consumer of Mango.
pub fn demand(input: &DemandInput<'_>) -> BTreeMap<Resource, usize> {
    let mut out: BTreeMap<Resource, usize> = BTreeMap::new();
    *out.entry(Resource::Mango).or_insert(0) += 1;
    for chip in input.layout.enabled_chips() {
        let Some(r) = module_resource(chip.module) else {
            continue;
        };
        let allowed = match r {
            Resource::Mpris => input.enable_mpris,
            Resource::Weather => input.quick.weather_active(),
            // CAVA only for a visible chip.
            Resource::Cava => input.outputs > 0,
            _ => true,
        };
        if allowed {
            *out.entry(r).or_insert(0) += 1;
        }
    }
    for (topic, n) in input.leases {
        if *n == 0 {
            continue;
        }
        let Some(r) = topic_resource(*topic) else {
            continue;
        };
        if (r == Resource::Mpris && !input.enable_mpris)
            || (r == Resource::Weather && !input.quick.weather_active())
        {
            continue;
        }
        *out.entry(r).or_insert(0) += n;
    }
    out
}

/// Refcounted resource set.
#[derive(Debug, Default)]
pub struct Refcount {
    counts: BTreeMap<Resource, usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Transitions {
    pub start: Vec<Resource>,
    pub stop: Vec<Resource>,
}

impl Refcount {
    pub fn apply(&mut self, new: BTreeMap<Resource, usize>) -> Transitions {
        let mut t = Transitions::default();
        let keys: BTreeSet<Resource> = self.counts.keys().chain(new.keys()).copied().collect();
        for r in keys {
            let old = self.counts.get(&r).copied().unwrap_or(0);
            let now = new.get(&r).copied().unwrap_or(0);
            if old == 0 && now > 0 {
                t.start.push(r);
            } else if old > 0 && now == 0 {
                t.stop.push(r);
            }
        }
        self.counts = new.into_iter().filter(|(_, n)| *n > 0).collect();
        t
    }

    pub fn count(&self, r: Resource) -> usize {
        self.counts.get(&r).copied().unwrap_or(0)
    }

    pub fn active(&self, r: Resource) -> bool {
        self.count(r) > 0
    }
}

// ---------------------------------------------------------------------------
// Readers (pure parts are unit tested)
// ---------------------------------------------------------------------------

/// `(idle, total)` jiffies from the aggregate `cpu` line.
pub fn parse_proc_stat(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    if values.len() < 4 {
        return None;
    }
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    // guest and guest_nice are already counted in user/nice.
    let total: u64 = values.iter().take(8).sum();
    Some((idle, total))
}

pub fn cpu_usage(prev: (u64, u64), now: (u64, u64)) -> f64 {
    let didle = now.0.saturating_sub(prev.0) as f64;
    let dtotal = now.1.saturating_sub(prev.1) as f64;
    if dtotal <= 0.0 {
        0.0
    } else {
        ((dtotal - didle) / dtotal * 100.0).clamp(0.0, 100.0)
    }
}

/// `(total, available)` in KiB.
pub fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
    let mut total = None;
    let mut avail = None;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        match it.next() {
            Some("MemTotal:") => total = it.next().and_then(|v| v.parse().ok()),
            Some("MemAvailable:") => avail = it.next().and_then(|v| v.parse().ok()),
            _ => {}
        }
        if total.is_some() && avail.is_some() {
            break;
        }
    }
    Some((total?, avail?))
}

/// Pick the CPU temperature input: preferred drivers first (coretemp,
/// k10temp, zenpower), then their Package/Tdie/Tctl label, else temp1.
pub fn find_hwmon(root: &Path) -> Option<PathBuf> {
    let mut candidates: Vec<(usize, PathBuf)> = Vec::new();
    let entries = fs::read_dir(root).ok()?;
    let mut dirs: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    dirs.sort();
    for dir in dirs {
        let name = fs::read_to_string(dir.join("name")).unwrap_or_default();
        let name = name.trim();
        let rank = match name {
            "coretemp" | "k10temp" | "zenpower" => 0,
            "cpu_thermal" | "acpitz" | "thinkpad" => 2,
            _ => 3,
        };
        let mut inputs: Vec<(usize, PathBuf)> = Vec::new();
        for i in 1..=32 {
            let input = dir.join(format!("temp{i}_input"));
            if !input.exists() {
                continue;
            }
            let label = fs::read_to_string(dir.join(format!("temp{i}_label"))).unwrap_or_default();
            let label = label.trim().to_lowercase();
            let lrank = if label.starts_with("package") || label == "tdie" || label == "tctl" {
                0
            } else if i == 1 {
                1
            } else {
                2
            };
            inputs.push((lrank, input));
        }
        inputs.sort();
        if let Some((lrank, input)) = inputs.into_iter().next() {
            candidates.push((rank * 10 + lrank, input));
        }
    }
    candidates.sort();
    candidates.into_iter().next().map(|(_, p)| p)
}

pub fn read_millicelsius(path: &Path) -> Option<f64> {
    let text = fs::read_to_string(path).ok()?;
    text.trim().parse::<f64>().ok().map(|v| v / 1000.0)
}

/// `(rx_bytes, tx_bytes)` of an interface from `/proc/net/dev`.
pub fn parse_net_dev(text: &str, ifname: &str) -> Option<(u64, u64)> {
    for line in text.lines().skip(2) {
        let (name, rest) = line.split_once(':')?;
        if name.trim() != ifname {
            continue;
        }
        let v: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        if v.len() >= 9 {
            return Some((v[0], v[8]));
        }
    }
    None
}

/// Capacity and status of the first battery.
pub fn read_battery(root: &Path) -> Option<(u8, String)> {
    let mut entries: Vec<PathBuf> = fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for dir in entries {
        let kind = fs::read_to_string(dir.join("type")).unwrap_or_default();
        if kind.trim() != "Battery" {
            continue;
        }
        let capacity = fs::read_to_string(dir.join("capacity"))
            .ok()?
            .trim()
            .parse::<u8>()
            .ok()?;
        let status = fs::read_to_string(dir.join("status"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        return Some((capacity.min(100), status));
    }
    None
}

pub fn human_rate(bytes_per_s: f64) -> String {
    const UNITS: [&str; 4] = ["B", "K", "M", "G"];
    let mut v = bytes_per_s.max(0.0);
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if v < 10.0 && i > 0 {
        format!("{v:.1}{}", UNITS[i])
    } else {
        format!("{:.0}{}", v, UNITS[i])
    }
}

// ---------------------------------------------------------------------------
// rtnetlink (links and IPv4 addresses) without nmcli/ip
// ---------------------------------------------------------------------------

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const RTMGRP_LINK: u32 = 1;
const RTMGRP_IPV4_IFADDR: u32 = 0x10;
const IFLA_IFNAME: u16 = 3;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFF_UP: u32 = 1;
const IFF_RUNNING: u32 = 0x40;
const IFF_LOOPBACK: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtEvent {
    Link {
        index: u32,
        name: String,
        up: bool,
        loopback: bool,
    },
    LinkGone {
        index: u32,
    },
    Addr {
        index: u32,
        addr: [u8; 4],
    },
    AddrGone {
        index: u32,
        addr: [u8; 4],
    },
    Done,
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn attrs(b: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 4 <= b.len() {
        let Some(len) = u16_at(b, i).map(|l| l as usize) else {
            break;
        };
        let Some(kind) = u16_at(b, i + 2) else { break };
        if len < 4 || i + len > b.len() {
            break;
        }
        out.push((kind & 0x3fff, &b[i + 4..i + len]));
        i += align4(len);
    }
    out
}

/// Parse a buffer of netlink messages.
pub fn parse_rtnl(buf: &[u8]) -> Vec<RtEvent> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 16 <= buf.len() {
        let Some(len) = u32_at(buf, i).map(|l| l as usize) else {
            break;
        };
        let Some(kind) = u16_at(buf, i + 4) else {
            break;
        };
        if len < 16 || i + len > buf.len() {
            break;
        }
        let payload = &buf[i + 16..i + len];
        match kind {
            NLMSG_DONE => out.push(RtEvent::Done),
            RTM_NEWLINK | RTM_DELLINK if payload.len() >= 16 => {
                let index = u32_at(payload, 4).unwrap_or(0);
                let flags = u32_at(payload, 8).unwrap_or(0);
                if kind == RTM_DELLINK {
                    out.push(RtEvent::LinkGone { index });
                } else {
                    let name = attrs(&payload[16..])
                        .into_iter()
                        .find(|(k, _)| *k == IFLA_IFNAME)
                        .map(|(_, v)| String::from_utf8_lossy(v).trim_end_matches('\0').to_owned())
                        .unwrap_or_default();
                    out.push(RtEvent::Link {
                        index,
                        name,
                        up: flags & IFF_UP != 0 && flags & IFF_RUNNING != 0,
                        loopback: flags & IFF_LOOPBACK != 0,
                    });
                }
            }
            RTM_NEWADDR | RTM_DELADDR if payload.len() >= 8 => {
                let family = payload[0];
                let index = u32_at(payload, 4).unwrap_or(0);
                if family == 2 {
                    let list = attrs(&payload[8..]);
                    let pick = list
                        .iter()
                        .find(|(k, _)| *k == IFA_LOCAL)
                        .or_else(|| list.iter().find(|(k, _)| *k == IFA_ADDRESS));
                    if let Some((_, v)) = pick {
                        if v.len() == 4 {
                            let addr = [v[0], v[1], v[2], v[3]];
                            out.push(if kind == RTM_NEWADDR {
                                RtEvent::Addr { index, addr }
                            } else {
                                RtEvent::AddrGone { index, addr }
                            });
                        }
                    }
                }
            }
            _ => {}
        }
        i += align4(len);
    }
    out
}

fn rtnl_request(kind: u16, seq: u32) -> Vec<u8> {
    // nlmsghdr (16) + rtgenmsg padded to 4 (family AF_UNSPEC / AF_INET).
    let mut msg = Vec::with_capacity(20);
    msg.extend_from_slice(&20u32.to_ne_bytes());
    msg.extend_from_slice(&kind.to_ne_bytes());
    msg.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    msg.extend_from_slice(&seq.to_ne_bytes());
    msg.extend_from_slice(&0u32.to_ne_bytes());
    let family: u8 = if kind == RTM_GETADDR { 2 } else { 0 };
    msg.extend_from_slice(&[family, 0, 0, 0]);
    msg
}

fn netlink_socket(protocol: Option<rustix::net::Protocol>, groups: u32) -> io::Result<OwnedFd> {
    use rustix::net::{netlink::SocketAddrNetlink, AddressFamily, SocketFlags, SocketType};
    let fd = rustix::net::socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        protocol,
    )?;
    rustix::net::bind(&fd, &SocketAddrNetlink::new(0, groups))?;
    Ok(fd)
}

/// Interfaces as seen through rtnetlink.
#[derive(Debug, Default, Clone)]
pub struct NetState {
    pub links: BTreeMap<u32, (String, bool, bool)>,
    pub addrs: BTreeMap<u32, Vec<[u8; 4]>>,
    /// Test roots for `/sys/class/net` and `/proc/net/route`.
    pub sysfs: Option<PathBuf>,
    pub routes: Option<PathBuf>,
}

/// What kind of link an interface is, for the bar's network chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkClass {
    Wired,
    Wireless,
    Other,
}

fn is_wireless_link(dir: &Path) -> bool {
    dir.join("wireless").exists() || dir.join("phy80211").exists()
}

/// Classify through sysfs: Wi-Fi has `wireless/`; a bridge (`br0` carrying
/// `eth0` for libvirt) is as wired as its physical ports; names are the
/// fallback when sysfs is silent.
pub fn link_class(sys: &Path, name: &str) -> LinkClass {
    let dir = sys.join(name);
    if is_wireless_link(&dir) {
        return LinkClass::Wireless;
    }
    if let Ok(ports) = std::fs::read_dir(dir.join("brif")) {
        let mut best = LinkClass::Other;
        for port in ports.flatten() {
            let port = port.file_name();
            let port = port.to_string_lossy();
            let pdir = sys.join(&*port);
            let class = if is_wireless_link(&pdir) {
                LinkClass::Wireless
            } else if port.starts_with('e') || pdir.join("device").exists() {
                // Physical NIC; taps (vnet*) and veths have no `device`.
                LinkClass::Wired
            } else {
                LinkClass::Other
            };
            best = best.min(class);
        }
        return best;
    }
    if name.starts_with('e') {
        LinkClass::Wired
    } else if name.starts_with('w') {
        LinkClass::Wireless
    } else {
        LinkClass::Other
    }
}

/// Interface of the default route with the lowest metric (`/proc/net/route`).
pub fn default_route(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 8 && f[1] == "00000000" && f[7] == "00000000")
                .then(|| (f[6].parse::<u32>().unwrap_or(u32::MAX), f[0].to_owned()))
        })
        .min()
        .map(|(_, n)| n)
}

impl NetState {
    pub fn apply(&mut self, ev: &RtEvent) {
        match ev {
            RtEvent::Link {
                index,
                name,
                up,
                loopback,
            } => {
                self.links.insert(*index, (name.clone(), *up, *loopback));
            }
            RtEvent::LinkGone { index } => {
                self.links.remove(index);
                self.addrs.remove(index);
            }
            RtEvent::Addr { index, addr } => {
                let list = self.addrs.entry(*index).or_default();
                if !list.contains(addr) {
                    list.push(*addr);
                }
            }
            RtEvent::AddrGone { index, addr } => {
                if let Some(list) = self.addrs.get_mut(index) {
                    list.retain(|a| a != addr);
                }
            }
            RtEvent::Done => {}
        }
    }

    fn sys(&self) -> PathBuf {
        self.sysfs
            .clone()
            .unwrap_or_else(|| PathBuf::from("/sys/class/net"))
    }

    /// Whether `iface` is a Wi-Fi link (sysfs, then its name).
    pub fn wireless(&self, iface: &str) -> bool {
        link_class(&self.sys(), iface) == LinkClass::Wireless
    }

    /// The primary connection: an up, non-loopback link with an IPv4
    /// address. Wired links (also bridges over a physical NIC) beat Wi-Fi,
    /// which beats anything else; ties go to the default route.
    pub fn primary(&self) -> Option<(String, [u8; 4])> {
        let sys = self.sys();
        let routes = std::fs::read_to_string(
            self.routes
                .clone()
                .unwrap_or_else(|| PathBuf::from("/proc/net/route")),
        )
        .unwrap_or_default();
        let default = default_route(&routes);
        let mut best: Option<((LinkClass, bool), String, [u8; 4])> = None;
        for (index, (name, up, loopback)) in &self.links {
            if !up || *loopback {
                continue;
            }
            let Some(addr) = self.addrs.get(index).and_then(|l| l.first()) else {
                continue;
            };
            let rank = (link_class(&sys, name), default.as_deref() != Some(name));
            if best.as_ref().map_or(true, |(r, _, _)| rank < *r) {
                best = Some((rank, name.clone(), *addr));
            }
        }
        best.map(|(_, n, a)| (n, a))
    }
}

// ---------------------------------------------------------------------------
// Runtime state
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Telemetry {
    cpu_prev: Option<(u64, u64)>,
    pub cpu: Option<f64>,
    pub memory: Option<(u64, u64)>,
    hwmon: Option<PathBuf>,
    pub temperature: Option<f64>,
    pub net: NetState,
    net_prev: Option<(String, u64, u64, Instant)>,
    pub net_rates: Option<(f64, f64)>,
    /// NetworkManager connection of the primary interface (SSID/profile).
    pub net_name: Option<crate::nm::NetName>,
    net_asked: Option<(String, [u8; 4])>,
    pub battery: Option<(u8, String)>,
    pub cava: String,
    pub weather: Option<WeatherReading>,
    pub weather_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WeatherReading {
    pub city: String,
    pub text: String,
    pub at: SystemTime,
    pub fetched: Instant,
}

/// Counters exposed by `status` for the acceptance tests.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Counters {
    pub timers: usize,
    pub fds: usize,
    pub children: usize,
}

#[derive(Default)]
pub struct Collectors {
    pub refs: Refcount,
    pub data: Telemetry,
    /// interval (ms) → (timer, resources sampled by it)
    timers: HashMap<u64, (RegistrationToken, Vec<Resource>)>,
    netlink: Option<RegistrationToken>,
    net_retry: Option<RegistrationToken>,
    net_failures: u32,
    uevent: Option<RegistrationToken>,
    clock: Option<RegistrationToken>,
    weather_timer: Option<RegistrationToken>,
    weather_child: Option<(u32, RegistrationToken)>,
    weather_backoff: Duration,
    cava: Option<(u32, RegistrationToken)>,
    pub started: BTreeMap<Resource, u64>,
    pub stopped: BTreeMap<Resource, u64>,
}

impl Collectors {
    pub fn counters(&self) -> BTreeMap<&'static str, Counters> {
        let mut out = BTreeMap::new();
        for r in Resource::ALL {
            let mut c = Counters::default();
            for (_, list) in self.timers.values() {
                if list.contains(&r) {
                    c.timers += 1;
                }
            }
            match r {
                Resource::Network => c.fds += self.netlink.is_some() as usize,
                Resource::Battery => c.fds += self.uevent.is_some() as usize,
                Resource::Clock => c.timers += self.clock.is_some() as usize,
                Resource::Weather => {
                    c.timers += self.weather_timer.is_some() as usize;
                    c.children += self.weather_child.is_some() as usize;
                    c.fds += self.weather_child.is_some() as usize;
                }
                Resource::Cava => {
                    c.children += self.cava.is_some() as usize;
                    c.fds += self.cava.is_some() as usize;
                }
                _ => {}
            }
            out.insert(r.as_str(), c);
        }
        out
    }

    pub fn status(&self) -> Value {
        let counters = self.counters();
        let mut map = serde_json::Map::new();
        for r in Resource::ALL {
            map.insert(
                r.as_str().into(),
                json!({
                    "consumers": self.refs.count(r),
                    "active": self.refs.active(r),
                    "started": self.started.get(&r).copied().unwrap_or(0),
                    "stopped": self.stopped.get(&r).copied().unwrap_or(0),
                    "counters": counters.get(r.as_str()),
                }),
            );
        }
        Value::Object(map)
    }
}

/// Recompute demand and apply the transitions.
pub fn refresh_demand(app: &mut App) {
    let leases = app.server.leases();
    let input = DemandInput {
        layout: &app.settings.bar_layout,
        enable_mpris: app.settings.enable_mpris,
        quick: &app.quick,
        leases: &leases,
        outputs: app.bars.len(),
    };
    let new = demand(&input);
    let wanted_intervals = intervals(&app.settings.bar_layout);
    let t = app.collectors.refs.apply(new);
    for r in &t.stop {
        stop(app, *r);
        *app.collectors.stopped.entry(*r).or_insert(0) += 1;
    }
    for r in &t.start {
        start(app, *r);
        *app.collectors.started.entry(*r).or_insert(0) += 1;
    }
    reconcile_timers(app, &wanted_intervals);
    if !t.start.is_empty() || !t.stop.is_empty() {
        app.bar_changed();
    }
}

/// Effective interval per periodic resource (the shortest chip interval).
pub fn intervals(layout: &BarLayout) -> BTreeMap<Resource, u64> {
    let mut out = BTreeMap::new();
    for chip in layout.enabled_chips() {
        let Some(r) = module_resource(chip.module) else {
            continue;
        };
        if !r.periodic() {
            continue;
        }
        if let Some(ms) = chip.interval_ms() {
            let e = out.entry(r).or_insert(ms);
            *e = (*e).min(ms);
        }
    }
    out
}

fn reconcile_timers(app: &mut App, intervals: &BTreeMap<Resource, u64>) {
    let mut groups: BTreeMap<u64, Vec<Resource>> = BTreeMap::new();
    for (r, ms) in intervals {
        if app.collectors.refs.active(*r) {
            groups.entry(*ms).or_default().push(*r);
        }
    }
    let handle = app.handle.clone();
    let existing: Vec<u64> = app.collectors.timers.keys().copied().collect();
    for ms in existing {
        let keep = groups.get(&ms) == app.collectors.timers.get(&ms).map(|(_, l)| l);
        if !keep {
            if let Some((token, _)) = app.collectors.timers.remove(&ms) {
                handle.remove(token);
            }
        }
    }
    for (ms, list) in groups {
        if app.collectors.timers.contains_key(&ms) {
            continue;
        }
        sample(app, &list);
        let period = Duration::from_millis(ms);
        let list2 = list.clone();
        if let Ok(token) =
            handle.insert_source(Timer::from_duration(period), move |_, _, app: &mut App| {
                sample(app, &list2);
                app.bar_changed();
                TimeoutAction::ToDuration(period)
            })
        {
            app.collectors.timers.insert(ms, (token, list));
        }
    }
}

fn sample(app: &mut App, list: &[Resource]) {
    let d = &mut app.collectors.data;
    for r in list {
        match r {
            Resource::Cpu => {
                let now = fs::read_to_string("/proc/stat")
                    .ok()
                    .and_then(|t| parse_proc_stat(&t));
                if let (Some(prev), Some(cur)) = (d.cpu_prev, now) {
                    d.cpu = Some(cpu_usage(prev, cur));
                }
                if now.is_none() {
                    d.cpu = None;
                }
                d.cpu_prev = now;
            }
            Resource::Memory => {
                d.memory = fs::read_to_string("/proc/meminfo")
                    .ok()
                    .and_then(|t| parse_meminfo(&t));
            }
            Resource::Temperature => {
                if d.hwmon.is_none() {
                    d.hwmon = find_hwmon(Path::new("/sys/class/hwmon"));
                }
                d.temperature = d.hwmon.as_deref().and_then(read_millicelsius);
            }
            Resource::Network => {
                let primary = d.net.primary();
                d.net_rates = None;
                if let Some((name, _)) = primary {
                    let now = Instant::now();
                    let counters = fs::read_to_string("/proc/net/dev")
                        .ok()
                        .and_then(|t| parse_net_dev(&t, &name));
                    if let Some((rx, tx)) = counters {
                        if let Some((pname, prx, ptx, at)) = &d.net_prev {
                            let dt = now.duration_since(*at).as_secs_f64();
                            if *pname == name && dt > 0.0 {
                                d.net_rates = Some((
                                    rx.saturating_sub(*prx) as f64 / dt,
                                    tx.saturating_sub(*ptx) as f64 / dt,
                                ));
                            }
                        }
                        d.net_prev = Some((name, rx, tx, now));
                    }
                }
            }
            _ => {}
        }
    }
}

fn start(app: &mut App, r: Resource) {
    let handle = app.handle.clone();
    match r {
        Resource::Mango => crate::mango::start(app, &handle),
        Resource::Audio => app.audio.start(),
        Resource::Mpris => app
            .dbus
            .send(crate::DbusCmd::Media(crate::media::MediaCmd::Enable(true))),
        Resource::Tray => app
            .dbus
            .send(crate::DbusCmd::Tray(crate::tray::TrayCmd::Enable(true))),
        Resource::Network => start_netlink(app, &handle),
        Resource::Battery => start_battery(app, &handle),
        Resource::Clock => schedule_clock(app),
        Resource::Weather => schedule_weather(app, Duration::ZERO),
        Resource::Cava => start_cava(app, &handle),
        Resource::Cpu | Resource::Memory | Resource::Temperature => {}
    }
}

fn stop(app: &mut App, r: Resource) {
    let handle = app.handle.clone();
    match r {
        Resource::Mango => crate::mango::stop(app, &handle),
        Resource::Audio => app.audio.stop(),
        Resource::Mpris => app
            .dbus
            .send(crate::DbusCmd::Media(crate::media::MediaCmd::Enable(false))),
        Resource::Tray => app
            .dbus
            .send(crate::DbusCmd::Tray(crate::tray::TrayCmd::Enable(false))),
        Resource::Network => {
            if let Some(t) = app.collectors.netlink.take() {
                handle.remove(t);
            }
            if let Some(t) = app.collectors.net_retry.take() {
                handle.remove(t);
            }
            app.collectors.net_failures = 0;
            app.collectors.data.net = NetState::default();
            app.collectors.data.net_prev = None;
            app.collectors.data.net_rates = None;
            app.collectors.data.net_name = None;
            app.collectors.data.net_asked = None;
        }
        Resource::Battery => {
            if let Some(t) = app.collectors.uevent.take() {
                handle.remove(t);
            }
            app.collectors.data.battery = None;
        }
        Resource::Clock => {
            if let Some(t) = app.collectors.clock.take() {
                handle.remove(t);
            }
        }
        Resource::Weather => {
            if let Some(t) = app.collectors.weather_timer.take() {
                handle.remove(t);
            }
            if let Some((pid, t)) = app.collectors.weather_child.take() {
                handle.remove(t);
                crate::terminate(pid);
            }
            app.collectors.weather_backoff = Duration::ZERO;
        }
        Resource::Cava => {
            if let Some((pid, t)) = app.collectors.cava.take() {
                handle.remove(t);
                crate::terminate(pid);
            }
            app.collectors.data.cava.clear();
        }
        Resource::Cpu => {
            app.collectors.data.cpu = None;
            app.collectors.data.cpu_prev = None;
        }
        Resource::Memory => app.collectors.data.memory = None,
        Resource::Temperature => app.collectors.data.temperature = None,
    }
}

fn start_netlink(app: &mut App, handle: &LoopHandle<'static, App>) {
    let Ok(fd) = netlink_socket(None, RTMGRP_LINK | RTMGRP_IPV4_IFADDR) else {
        return;
    };
    let kernel = rustix::net::netlink::SocketAddrNetlink::new(0, 0);
    // Dump links first, then addresses (one dump at a time per socket).
    let _ = rustix::net::sendto(
        &fd,
        &rtnl_request(RTM_GETLINK, 1),
        rustix::net::SendFlags::empty(),
        &kernel,
    );
    let mut addr_requested = false;
    let source = Generic::new(fd, Interest::READ, Mode::Level);
    app.collectors.netlink = handle
        .insert_source(source, move |_, fd, app: &mut App| {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match rustix::io::read(fd.as_fd(), &mut buf) {
                    Ok(0) => return Ok(PostAction::Continue),
                    Ok(n) => {
                        for ev in parse_rtnl(&buf[..n]) {
                            if ev == RtEvent::Done && !addr_requested {
                                addr_requested = true;
                                let kernel = rustix::net::netlink::SocketAddrNetlink::new(0, 0);
                                let _ = rustix::net::sendto(
                                    fd.as_fd(),
                                    &rtnl_request(RTM_GETADDR, 2),
                                    rustix::net::SendFlags::empty(),
                                    &kernel,
                                );
                            }
                            app.collectors.data.net.apply(&ev);
                        }
                        lookup_net_name(app);
                        app.bar_changed();
                    }
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(rustix::io::Errno::NOBUFS) => return Ok(PostAction::Continue),
                    Err(_) => return Ok(PostAction::Remove),
                }
            }
        })
        .ok();
}

/// Ask NetworkManager for the connection name when the primary link or its
/// address changes (one D-Bus round trip, no fork, no polling).
fn lookup_net_name(app: &mut App) {
    let d = &mut app.collectors.data;
    let primary = d.net.primary();
    if primary == d.net_asked {
        return;
    }
    if let Some(t) = app.collectors.net_retry.take() {
        app.handle.remove(t);
        app.collectors.net_failures = 0;
    }
    d.net_asked = primary.clone();
    match primary {
        Some((iface, _)) => {
            if d.net_name.as_ref().map(|n| &n.iface) != Some(&iface) {
                d.net_name = None;
            }
            app.dbus
                .send(crate::DbusCmd::Net(crate::nm::NetCmd::Lookup(iface)));
        }
        None => d.net_name = None,
    }
}

pub fn net_name_result(app: &mut App, iface: String, found: Option<crate::nm::NetName>) {
    let d = &mut app.collectors.data;
    if d.net.primary().map(|(n, _)| n) != Some(iface) {
        return;
    }
    if found.is_none() && app.collectors.net_retry.is_none() {
        let delay = Duration::from_secs(2 << app.collectors.net_failures.min(5));
        app.collectors.net_failures = app.collectors.net_failures.saturating_add(1);
        app.collectors.net_retry = app
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, app| {
                app.collectors.net_retry = None;
                app.collectors.data.net_asked = None;
                lookup_net_name(app);
                TimeoutAction::Drop
            })
            .ok();
    } else if found.is_some() {
        app.collectors.net_failures = 0;
        if let Some(t) = app.collectors.net_retry.take() {
            app.handle.remove(t);
        }
    }
    if d.net_name != found {
        d.net_name = found;
        app.bar_changed();
    }
}

fn start_battery(app: &mut App, handle: &LoopHandle<'static, App>) {
    let root = Path::new("/sys/class/power_supply");
    app.collectors.data.battery = read_battery(root);
    // Desktop without a battery: nothing to listen to.
    if app.collectors.data.battery.is_none() {
        return;
    }
    let Ok(fd) = netlink_socket(Some(rustix::net::netlink::KOBJECT_UEVENT), 1) else {
        return;
    };
    let source = Generic::new(fd, Interest::READ, Mode::Level);
    app.collectors.uevent = handle
        .insert_source(source, |_, fd, app: &mut App| {
            let mut buf = vec![0u8; 8192];
            let mut relevant = false;
            loop {
                match rustix::io::read(fd.as_fd(), &mut buf) {
                    Ok(n) if n > 0 => {
                        if String::from_utf8_lossy(&buf[..n]).contains("SUBSYSTEM=power_supply") {
                            relevant = true;
                        }
                    }
                    Ok(_) | Err(rustix::io::Errno::AGAIN) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return Ok(PostAction::Remove),
                }
            }
            if relevant {
                app.collectors.data.battery = read_battery(Path::new("/sys/class/power_supply"));
                app.bar_changed();
            }
            Ok(PostAction::Continue)
        })
        .ok();
}

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub weekday: u32,
}

/// Local wall-clock time; `tzset` first so a time zone change is seen.
pub fn local_now() -> LocalTime {
    extern "C" {
        fn tzset();
    }
    // SAFETY: tzset/localtime_r are thread-safe with a caller-owned struct.
    unsafe {
        tzset();
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        LocalTime {
            year: tm.tm_year + 1900,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
            weekday: tm.tm_wday as u32,
        }
    }
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Values for the clock placeholders.
pub fn clock_value(t: &LocalTime, key: &str, h24: bool) -> Option<String> {
    Some(match key {
        "hour" => {
            if h24 {
                format!("{:02}", t.hour)
            } else {
                let h = t.hour % 12;
                format!("{:02}", if h == 0 { 12 } else { h })
            }
        }
        "minute" => format!("{:02}", t.minute),
        "second" => format!("{:02}", t.second),
        "day" => format!("{:02}", t.day),
        "month" => format!("{:02}", t.month),
        "year" => format!("{:04}", t.year),
        "weekday" => WEEKDAYS[(t.weekday % 7) as usize].into(),
        "ampm" => {
            if h24 {
                String::new()
            } else if t.hour < 12 {
                "AM".into()
            } else {
                "PM".into()
            }
        }
        _ => return None,
    })
}

/// Default clock text for the settings.
pub fn default_clock_format(seconds: bool, h24: bool) -> &'static str {
    match (seconds, h24) {
        (true, true) => "{hour}:{minute}:{second}",
        (false, true) => "{hour}:{minute}",
        (true, false) => "{hour}:{minute}:{second} {ampm}",
        (false, false) => "{hour}:{minute} {ampm}",
    }
}

fn clock_needs_seconds(app: &App) -> bool {
    app.settings.clock_seconds
        || app.settings.bar_layout.enabled_chips().any(|c| {
            c.module == Module::Clock
                && c.options
                    .format
                    .as_deref()
                    .is_some_and(|f| f.contains("{second}"))
        })
}

/// Deadline to the next second or minute boundary of the wall clock.
pub fn next_tick(now: SystemTime, seconds: bool) -> Duration {
    let since = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let ms = since.as_millis() as u64;
    let period = if seconds { 1000 } else { 60_000 };
    Duration::from_millis(period - ms % period + 5)
}

pub fn schedule_clock(app: &mut App) {
    if let Some(t) = app.collectors.clock.take() {
        app.handle.remove(t);
    }
    let delay = next_tick(SystemTime::now(), clock_needs_seconds(app));
    app.collectors.clock = app
        .handle
        .insert_source(Timer::from_duration(delay), |_, _, app: &mut App| {
            app.bar_changed();
            // A wall-clock jump is corrected at the next boundary.
            let delay = next_tick(SystemTime::now(), clock_needs_seconds(app));
            TimeoutAction::ToDuration(delay)
        })
        .ok();
}

// ---------------------------------------------------------------------------
// Weather: consent (weatherOn), a valid city and a visible chip
// ---------------------------------------------------------------------------

pub const WEATHER_CACHE: Duration = Duration::from_secs(30 * 60);
pub const WEATHER_TIMEOUT_S: u32 = 3;

/// Next backoff after a failure: 1 min, doubling, at most 60 min.
pub fn next_backoff(current: Duration) -> Duration {
    if current.is_zero() {
        Duration::from_secs(60)
    } else {
        (current * 2).min(Duration::from_secs(3600))
    }
}

fn weather_url(city: &str) -> String {
    let mut out = String::from("https://wttr.in/");
    for b in city.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out.push_str("?format=%25c+%25t");
    out
}

fn schedule_weather(app: &mut App, delay: Duration) {
    if let Some(t) = app.collectors.weather_timer.take() {
        app.handle.remove(t);
    }
    // A cached reading for this city is reused for 30 minutes.
    let city = app.quick.weather_city.trim().to_owned();
    let mut delay = delay;
    if let Some(w) = &app.collectors.data.weather {
        if w.city == city {
            let age = w.fetched.elapsed();
            if age < WEATHER_CACHE {
                delay = delay.max(WEATHER_CACHE - age);
            }
        }
    }
    app.collectors.weather_timer = app
        .handle
        .insert_source(Timer::from_duration(delay), |_, _, app: &mut App| {
            app.collectors.weather_timer = None;
            fetch_weather(app);
            TimeoutAction::Drop
        })
        .ok();
}

fn fetch_weather(app: &mut App) {
    if !app.quick.weather_active() || app.collectors.weather_child.is_some() {
        return;
    }
    let city = app.quick.weather_city.trim().to_owned();
    let child = Command::new("curl")
        .args([
            "-fsS",
            "--max-time",
            &WEATHER_TIMEOUT_S.to_string(),
            "--proto",
            "=https",
        ])
        .arg(weather_url(&city))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        weather_failed(app, "curl is not installed");
        return;
    };
    let pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let fd: OwnedFd = stdout.into();
    let _ = rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK);
    app.children.insert(pid, crate::ChildKind::Weather);
    let mut out = Vec::new();
    let token = app.handle.insert_source(
        Generic::new(fd, Interest::READ, Mode::Level),
        move |_, fd, app: &mut App| {
            let mut buf = [0u8; 1024];
            loop {
                match rustix::io::read(fd.as_fd(), &mut buf) {
                    Ok(0) => {
                        app.collectors.weather_child = None;
                        let text = String::from_utf8_lossy(&out).trim().to_owned();
                        if text.is_empty() || text.len() > 64 || text.contains("Unknown location") {
                            weather_failed(app, "no reading");
                        } else {
                            app.collectors.data.weather = Some(WeatherReading {
                                city: city.clone(),
                                text,
                                at: SystemTime::now(),
                                fetched: Instant::now(),
                            });
                            app.collectors.data.weather_error = None;
                            app.collectors.weather_backoff = Duration::ZERO;
                            app.publish(Topic::Weather, app.topic_snapshot(Topic::Weather));
                            app.bar_changed();
                            if app.collectors.refs.active(Resource::Weather) {
                                schedule_weather(app, WEATHER_CACHE);
                            }
                        }
                        return Ok(PostAction::Remove);
                    }
                    Ok(n) => {
                        if out.len() < 4096 {
                            out.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => {
                        app.collectors.weather_child = None;
                        weather_failed(app, "read error");
                        return Ok(PostAction::Remove);
                    }
                }
            }
        },
    );
    if let Ok(token) = token {
        app.collectors.weather_child = Some((pid, token));
    }
}

fn weather_failed(app: &mut App, why: &str) {
    app.collectors.data.weather_error = Some(why.to_owned());
    app.publish(Topic::Weather, app.topic_snapshot(Topic::Weather));
    app.collectors.weather_backoff = next_backoff(app.collectors.weather_backoff);
    let delay = app.collectors.weather_backoff;
    if app.collectors.refs.active(Resource::Weather) {
        schedule_weather(app, delay);
    }
    app.bar_changed();
}

// ---------------------------------------------------------------------------
// CAVA: one child, 20 fps, raw ASCII output
// ---------------------------------------------------------------------------

pub const CAVA_BARS: usize = 8;
const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

pub fn cava_config() -> String {
    format!(
        "[general]\nframerate = 20\nbars = {CAVA_BARS}\nsleep_timer = 1\n\n[input]\nmethod = pulse\nsource = auto\n\n[output]\nmethod = raw\nraw_target = /dev/stdout\ndata_format = ascii\nascii_max_range = 7\nbar_delimiter = 59\nframe_delimiter = 10\n"
    )
}

/// One CAVA frame ("0;3;7;…;") as block characters.
pub fn cava_frame(line: &str) -> String {
    line.split(';')
        .filter(|s| !s.trim().is_empty())
        .take(CAVA_BARS)
        .map(|s| BLOCKS[s.trim().parse::<usize>().unwrap_or(0).min(7)])
        .collect()
}

fn start_cava(app: &mut App, handle: &LoopHandle<'static, App>) {
    let dir = victoria_common::paths::runtime_dir();
    let config = dir.join("cava.conf");
    if fs::create_dir_all(&dir).is_err()
        || victoria_common::atomic::write_atomic(&config, cava_config().as_bytes(), 0o600).is_err()
    {
        return;
    }
    let child = Command::new("cava")
        .arg("-p")
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return };
    let pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let fd: OwnedFd = stdout.into();
    let _ = rustix::fs::fcntl_setfl(&fd, rustix::fs::OFlags::NONBLOCK);
    app.children.insert(pid, crate::ChildKind::Cava);
    let mut buf: Vec<u8> = Vec::new();
    let token = handle.insert_source(
        Generic::new(fd, Interest::READ, Mode::Level),
        move |_, fd, app: &mut App| {
            let mut chunk = [0u8; 4096];
            let mut latest = None;
            loop {
                match rustix::io::read(fd.as_fd(), &mut chunk) {
                    Ok(0) => {
                        app.collectors.cava = None;
                        app.collectors.data.cava.clear();
                        app.bar_changed();
                        return Ok(PostAction::Remove);
                    }
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buf.drain(..=pos).collect();
                            latest = Some(cava_frame(&String::from_utf8_lossy(&line)));
                        }
                        if buf.len() > 4096 {
                            buf.clear();
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return Ok(PostAction::Remove),
                }
            }
            // Only the newest frame matters (coalesced).
            if let Some(frame) = latest {
                if frame != app.collectors.data.cava {
                    app.collectors.data.cava = frame;
                    app.bar_changed();
                }
            }
            Ok(PostAction::Continue)
        },
    );
    if let Ok(token) = token {
        app.collectors.cava = Some((pid, token));
    }
}

pub fn child_exited(app: &mut App, pid: u32, kind: crate::ChildKind) {
    match kind {
        crate::ChildKind::Cava => {
            if app.collectors.cava.as_ref().is_some_and(|(p, _)| *p == pid) {
                if let Some((_, t)) = app.collectors.cava.take() {
                    app.handle.remove(t);
                }
                app.collectors.data.cava.clear();
            }
        }
        // stdout EOF normally handles it; this is a crash without output.
        crate::ChildKind::Weather
            if app
                .collectors
                .weather_child
                .as_ref()
                .is_some_and(|(p, _)| *p == pid) =>
        {
            if let Some((_, t)) = app.collectors.weather_child.take() {
                app.handle.remove(t);
                weather_failed(app, "curl failed");
            }
        }
        _ => {}
    }
}

/// The city changed or weather was toggled: reschedule.
pub fn weather_settings_changed(app: &mut App) {
    if app.collectors.refs.active(Resource::Weather) {
        schedule_weather(app, Duration::ZERO);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victoria_common::config::{Chip, Settings};

    fn input<'a>(
        layout: &'a BarLayout,
        quick: &'a Quick,
        leases: &'a HashMap<Topic, usize>,
        mpris: bool,
    ) -> DemandInput<'a> {
        DemandInput {
            layout,
            enable_mpris: mpris,
            quick,
            leases,
            outputs: 2,
        }
    }

    #[test]
    fn refcount_zero_one_zero() {
        let quick = Quick::default();
        let mut leases = HashMap::new();
        let mut layout = BarLayout::default();
        let mut rc = Refcount::default();
        let t = rc.apply(demand(&input(&layout, &quick, &leases, false)));
        assert_eq!(
            t.start,
            vec![Resource::Mango],
            "PiP watcher always consumes Mango"
        );
        // Two CPU chips (two outputs share the collector): one start.
        layout.left.push(Chip::new("cpu", Module::Cpu));
        layout.right.push(Chip::new("cpu-2", Module::Cpu));
        let t = rc.apply(demand(&input(&layout, &quick, &leases, false)));
        assert_eq!(t.start, vec![Resource::Cpu]);
        assert_eq!(rc.count(Resource::Cpu), 2);
        // Removing one chip: still running.
        layout.right.clear();
        let t = rc.apply(demand(&input(&layout, &quick, &leases, false)));
        assert!(t.start.is_empty() && t.stop.is_empty());
        // Disabling the last: stop.
        layout.left[0].enabled = false;
        let t = rc.apply(demand(&input(&layout, &quick, &leases, false)));
        assert_eq!(t.stop, vec![Resource::Cpu]);
        // A mixer lease starts audio; releasing it stops it.
        leases.insert(Topic::Audio, 1);
        assert_eq!(
            rc.apply(demand(&input(&layout, &quick, &leases, false)))
                .start,
            vec![Resource::Audio]
        );
        leases.insert(Topic::Audio, 0);
        assert_eq!(
            rc.apply(demand(&input(&layout, &quick, &leases, false)))
                .stop,
            vec![Resource::Audio]
        );
    }

    #[test]
    fn mpris_off_means_no_consumer_at_all() {
        let quick = Quick::default();
        let mut leases = HashMap::new();
        leases.insert(Topic::Media, 1);
        let layout = BarLayout::preset();
        let d = demand(&input(&layout, &quick, &leases, false));
        assert!(!d.contains_key(&Resource::Mpris));
        let d = demand(&input(&layout, &quick, &leases, true));
        assert_eq!(d.get(&Resource::Mpris), Some(&2));
    }

    #[test]
    fn weather_needs_consent_city_and_chip() {
        let mut quick = Quick::default();
        let leases = HashMap::new();
        let mut layout = BarLayout::default();
        layout.right.push(Chip::new("weather", Module::Weather));
        assert!(!demand(&input(&layout, &quick, &leases, false)).contains_key(&Resource::Weather));
        quick.weather_on = true; // legacy state without a city
        assert!(!demand(&input(&layout, &quick, &leases, false)).contains_key(&Resource::Weather));
        quick.weather_city = "Recife".into();
        assert!(demand(&input(&layout, &quick, &leases, false)).contains_key(&Resource::Weather));
    }

    #[test]
    fn intervals_shortest_with_floor() {
        let mut layout = BarLayout::default();
        let mut a = Chip::new("cpu", Module::Cpu);
        a.options.interval_ms = Some(5000);
        let mut b = Chip::new("cpu-2", Module::Cpu);
        b.options.interval_ms = Some(100);
        layout.left = vec![a, b, Chip::new("mem", Module::Memory)];
        let i = intervals(&layout);
        assert_eq!(i.get(&Resource::Cpu), Some(&1000));
        assert_eq!(i.get(&Resource::Memory), Some(&2000));
        let s = Settings::default();
        assert!(intervals(&s.bar_layout).contains_key(&Resource::Network));
    }

    #[test]
    fn proc_parsers() {
        let stat = "cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 1 2 3 4\n";
        let a = parse_proc_stat(stat).unwrap();
        assert_eq!(a, (800, 1000));
        let b = (900, 1200);
        assert!((cpu_usage(a, b) - 50.0).abs() < 1e-9);
        let mem = "MemTotal:       16000000 kB\nMemFree: 1 kB\nMemAvailable:    4000000 kB\n";
        assert_eq!(parse_meminfo(mem), Some((16_000_000, 4_000_000)));
        let dev = "Inter-|   Receive\n face |bytes\n    lo: 10 1 0 0 0 0 0 0 10 1 0 0 0 0 0 0\n  eno1: 5000 10 0 0 0 0 0 0 7000 9 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(dev, "eno1"), Some((5000, 7000)));
        assert_eq!(parse_net_dev(dev, "wlan0"), None);
        assert_eq!(human_rate(512.0), "512B");
        assert_eq!(human_rate(2048.0), "2.0K");
    }

    #[test]
    fn hwmon_selection_prefers_package() {
        let root = std::env::temp_dir().join(format!("victoria-hwmon-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |dir: &str, name: &str, temps: &[(u32, &str, &str)]| {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("name"), name).unwrap();
            for (i, label, value) in temps {
                fs::write(d.join(format!("temp{i}_input")), value).unwrap();
                if !label.is_empty() {
                    fs::write(d.join(format!("temp{i}_label")), label).unwrap();
                }
            }
        };
        mk("hwmon0", "nvme", &[(1, "Composite", "40000")]);
        mk(
            "hwmon1",
            "coretemp",
            &[(1, "Core 0", "50000"), (2, "Package id 0", "55000")],
        );
        let picked = find_hwmon(&root).unwrap();
        assert!(picked.ends_with("hwmon1/temp2_input"));
        assert_eq!(read_millicelsius(&picked), Some(55.0));
        fs::remove_dir_all(root).unwrap();
    }

    fn nlmsg(kind: u16, payload: &[u8]) -> Vec<u8> {
        let len = 16 + payload.len();
        let mut m = Vec::new();
        m.extend_from_slice(&(len as u32).to_ne_bytes());
        m.extend_from_slice(&kind.to_ne_bytes());
        m.extend_from_slice(&0u16.to_ne_bytes());
        m.extend_from_slice(&0u32.to_ne_bytes());
        m.extend_from_slice(&0u32.to_ne_bytes());
        m.extend_from_slice(payload);
        while m.len() % 4 != 0 {
            m.push(0);
        }
        m
    }

    fn rtattr(kind: u16, data: &[u8]) -> Vec<u8> {
        let mut a = Vec::new();
        a.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
        a.extend_from_slice(&kind.to_ne_bytes());
        a.extend_from_slice(data);
        while a.len() % 4 != 0 {
            a.push(0);
        }
        a
    }

    #[test]
    fn rtnetlink_parsing_and_primary() {
        let mut link = vec![0u8, 0, 0, 0];
        link.extend_from_slice(&2u32.to_ne_bytes()); // index
        link.extend_from_slice(&(IFF_UP | IFF_RUNNING).to_ne_bytes());
        link.extend_from_slice(&0u32.to_ne_bytes());
        link.extend(rtattr(IFLA_IFNAME, b"eno1\0"));
        let mut addr = vec![2u8, 24, 0, 0];
        addr.extend_from_slice(&2u32.to_ne_bytes());
        addr.extend(rtattr(IFA_LOCAL, &[192, 168, 0, 10]));
        let mut buf = nlmsg(RTM_NEWLINK, &link);
        buf.extend(nlmsg(RTM_NEWADDR, &addr));
        buf.extend(nlmsg(NLMSG_DONE, &[0, 0, 0, 0]));
        let events = parse_rtnl(&buf);
        assert_eq!(events.len(), 3);
        let mut st = NetState::default();
        for e in &events {
            st.apply(e);
        }
        assert_eq!(st.primary(), Some(("eno1".into(), [192, 168, 0, 10])));
        st.apply(&RtEvent::AddrGone {
            index: 2,
            addr: [192, 168, 0, 10],
        });
        assert_eq!(st.primary(), None);
    }

    #[test]
    fn wired_bridge_beats_wifi() {
        let dir = std::env::temp_dir().join(format!("victoria-net-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sys = dir.join("net");
        for d in [
            "br0/bridge",
            "br0/brif/eth0",
            "eth0/device",
            "wlan0/wireless",
            "virbr0/brif/vnet0",
            "vnet0",
        ] {
            std::fs::create_dir_all(sys.join(d)).unwrap();
        }
        std::fs::write(
            dir.join("route"),
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
             wlan0\t00000000\t0164A8C0\t0003\t0\t0\t600\t00000000\n\
             br0\t00000000\t0164A8C0\t0003\t0\t0\t425\t00000000\n",
        )
        .unwrap();
        let mut st = NetState {
            sysfs: Some(sys.clone()),
            routes: Some(dir.join("route")),
            ..Default::default()
        };
        for (i, name, addr) in [
            (2, "eth0", None),
            (3, "wlan0", Some([192, 168, 1, 20])),
            (4, "br0", Some([192, 168, 100, 10])),
            (5, "virbr0", Some([192, 168, 122, 1])),
        ] {
            st.links.insert(i, (name.into(), true, false));
            if let Some(a) = addr {
                st.addrs.insert(i, vec![a]);
            }
        }
        assert_eq!(link_class(&sys, "br0"), LinkClass::Wired);
        assert_eq!(link_class(&sys, "virbr0"), LinkClass::Other);
        assert_eq!(st.primary(), Some(("br0".into(), [192, 168, 100, 10])));
        assert!(!st.wireless("br0"));
        assert!(st.wireless("wlan0"));
        // Without the cable only Wi-Fi is left.
        st.links.remove(&4);
        assert_eq!(st.primary(), Some(("wlan0".into(), [192, 168, 1, 20])));
        assert_eq!(default_route("Iface\tDestination\n"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clock_formatting_and_deadlines() {
        let t = LocalTime {
            year: 2026,
            month: 12,
            day: 6,
            hour: 0,
            minute: 5,
            second: 9,
            weekday: 0,
        };
        let f = |fmt: &str, h24| {
            victoria_common::config::render_template(fmt, |k| clock_value(&t, k, h24))
        };
        assert_eq!(f(default_clock_format(true, true), true), "00:05:09");
        assert_eq!(f(default_clock_format(false, false), false), "12:05 AM");
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_250);
        assert_eq!(next_tick(now, true), Duration::from_millis(755));
        assert_eq!(
            next_tick(now, false),
            Duration::from_millis(60_000 - 40_250 + 5)
        );
    }

    #[test]
    fn weather_backoff_and_url() {
        assert_eq!(next_backoff(Duration::ZERO), Duration::from_secs(60));
        assert_eq!(
            next_backoff(Duration::from_secs(60)),
            Duration::from_secs(120)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(3000)),
            Duration::from_secs(3600)
        );
        assert_eq!(
            weather_url("São Paulo"),
            "https://wttr.in/S%C3%A3o+Paulo?format=%25c+%25t"
        );
        assert!(!weather_url("x;rm -rf /").contains(';'));
    }

    #[test]
    fn cava_frames() {
        assert_eq!(cava_frame("0;3;7;9;1;0;0;0;\n"), "▁▄██▂▁▁▁");
        assert!(cava_config().contains("framerate = 20"));
    }
}
