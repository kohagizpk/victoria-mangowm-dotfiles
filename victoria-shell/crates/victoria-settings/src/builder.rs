//! Bar builder ("Bar & Clock"): the three zones of the draft layout, the
//! module catalog, reordering by keyboard or drag, chip options and the live
//! preview. Everything here edits only the draft; Apply commits it.

use std::path::Path;

use victoria_common::config::{
    template_placeholders, BarLayout, Chip, Module, SeparatorStyle, Settings, Zone,
    MAX_CHIPS_PER_ZONE,
};
use victoria_common::layout::{layout_zones, Measure, ZoneMetrics};

/// What a module does, for the catalog.
pub fn describe(m: Module) -> &'static str {
    match m {
        Module::Tags => "Mango tags of the output; click to switch",
        Module::Mic => "Microphone volume and mute",
        Module::Audio => "Speaker volume; scroll to adjust",
        Module::Cpu => "Processor usage",
        Module::Memory => "Memory in use",
        Module::Temperature => "CPU temperature (hwmon)",
        Module::Network => "Connection, address and traffic",
        Module::Battery => "Battery charge and state",
        Module::Keyboard => "Active keyboard layout",
        Module::Mpris => "Now playing (MPRIS players)",
        Module::Cava => "Audio visualizer (CAVA)",
        Module::Clock => "Time and date; opens the calendar",
        Module::Weather => "Local weather (needs a city)",
        Module::Recording => "Screen recording indicator",
        Module::Notifications => "Notification count and do not disturb",
        Module::Focus => "Title of the focused window",
        Module::Tray => "Status icons of running apps",
        Module::ControlCenter => "Opens the control center",
        Module::Settings => "Opens Victoria Settings",
        Module::Power => "Session menu (asks first)",
        Module::Separator => "A line or a space between chips",
    }
}

pub fn title(m: Module) -> &'static str {
    match m {
        Module::Tags => "Tags",
        Module::Mic => "Microphone",
        Module::Audio => "Volume",
        Module::Cpu => "CPU",
        Module::Memory => "Memory",
        Module::Temperature => "Temperature",
        Module::Network => "Network",
        Module::Battery => "Battery",
        Module::Keyboard => "Keyboard layout",
        Module::Mpris => "Media",
        Module::Cava => "Visualizer",
        Module::Clock => "Clock",
        Module::Weather => "Weather",
        Module::Recording => "Recording",
        Module::Notifications => "Notifications",
        Module::Focus => "Window title",
        Module::Tray => "Tray",
        Module::ControlCenter => "Control center",
        Module::Settings => "Settings",
        Module::Power => "Power",
        Module::Separator => "Separator",
    }
}

pub fn icon(m: Module) -> &'static str {
    match m {
        Module::Tags => "\u{f0c9}",
        Module::Mic => "\u{f130}",
        Module::Audio => "\u{f028}",
        Module::Cpu => "\u{f4bc}",
        Module::Memory => "\u{efc5}",
        Module::Temperature => "\u{f2c9}",
        Module::Network => "\u{f0928}",
        Module::Battery => "\u{f0079}",
        Module::Keyboard => "\u{f030c}",
        Module::Mpris => "\u{f04b}",
        Module::Cava => "\u{f080}",
        Module::Clock => "\u{f017}",
        Module::Weather => "\u{f0599}",
        Module::Recording => "\u{f03d}",
        Module::Notifications => "\u{f009a}",
        Module::Focus => "\u{f2d0}",
        Module::Tray => "\u{f00a}",
        Module::ControlCenter => "\u{f1de}",
        Module::Settings => "\u{f013}",
        Module::Power => "\u{f011}",
        Module::Separator => "│",
    }
}

/// Text the preview shows for a chip.
pub fn sample(c: &Chip, s: &Settings) -> String {
    let i = icon(c.module);
    match c.module {
        Module::Tags => "1 2 3 4 5".into(),
        Module::Mic => format!("{i} 60%"),
        Module::Audio => format!("{i} 48%"),
        Module::Cpu => format!("{i} 12%"),
        Module::Memory => format!("{i} 4.2GB"),
        Module::Temperature => format!("{i}  52°C"),
        Module::Network => format!("{i} wlan0"),
        Module::Battery => format!("{i} 87%"),
        Module::Keyboard => format!("{i} US"),
        Module::Mpris => format!("{i} Artist – Title"),
        Module::Cava => "▂▄▆█▆▃▁▂".into(),
        Module::Clock => {
            let mut t = if s.clock_24h {
                "21:42".to_owned()
            } else {
                "9:42".to_owned()
            };
            if s.clock_seconds {
                t.push_str(":07");
            }
            if !s.clock_24h {
                t.push_str(" PM");
            }
            t
        }
        Module::Weather => format!("{i} 24°C"),
        Module::Recording => format!("{i} 00:12"),
        Module::Notifications => format!("{i} 2"),
        Module::Focus => "Victoria Settings".into(),
        Module::Tray => "\u{f0e7} \u{f1d7} \u{f1bc}".into(),
        _ => i.into(),
    }
}

/// Why a module may show nothing on this machine.
pub fn hardware_warning(m: Module, root: &Path) -> Option<&'static str> {
    let any = |dir: &str, prefix: &str| {
        std::fs::read_dir(root.join(dir.trim_start_matches('/')))
            .map(|d| {
                d.flatten()
                    .any(|e| e.file_name().to_string_lossy().starts_with(prefix))
            })
            .unwrap_or(false)
    };
    let have = |bin: &str| {
        std::env::var_os("PATH").is_some_and(|p| {
            std::env::split_paths(&p).any(|d| {
                let f = d.join(bin);
                std::fs::metadata(&f).is_ok_and(|m| m.is_file())
            })
        })
    };
    match m {
        Module::Battery if !any("/sys/class/power_supply", "BAT") => {
            Some("No battery found on this computer")
        }
        Module::Temperature if !any("/sys/class/hwmon", "hwmon") => {
            Some("No temperature sensor found")
        }
        Module::Cava if !have("cava") => Some("Install cava to see the visualizer"),
        Module::Recording if !have("wf-recorder") => Some("Install wf-recorder to record"),
        Module::Weather => Some("Shows data only after you set a city in the control center"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Select(usize),
    /// Space on a chip: enter (or confirm) reordering.
    Reorder,
    Up,
    Down,
    ToZone(Zone),
    Toggle,
    Remove,
    OpenCatalog,
    Add(Module),
    CloseCatalog,
    Preset,
    Tooltip,
    Style,
    Width(i32),
    Interval(i64),
    EditFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reorder {
    pub id: String,
    pub origin: (Zone, usize),
}

#[derive(Debug, Default)]
pub struct Builder {
    /// Selected chip ID.
    pub selected: Option<String>,
    pub reorder: Option<Reorder>,
    pub catalog: bool,
    /// Pointer drag: chip ID and the drop target under the pointer.
    pub drag: Option<(String, Option<(Zone, usize)>)>,
}

pub fn find(l: &BarLayout, id: &str) -> Option<(Zone, usize)> {
    Zone::ALL
        .into_iter()
        .find_map(|z| l.zone(z).iter().position(|c| c.id == id).map(|i| (z, i)))
}

pub fn chip<'a>(l: &'a BarLayout, id: &str) -> Option<&'a Chip> {
    find(l, id).map(|(z, i)| &l.zone(z)[i])
}

pub fn chip_mut<'a>(l: &'a mut BarLayout, id: &str) -> Option<&'a mut Chip> {
    let (z, i) = find(l, id)?;
    l.zone_mut(z).get_mut(i)
}

/// Chips in reading order with their zone and index (focus order).
pub fn ordered(l: &BarLayout) -> Vec<(Zone, usize, &Chip)> {
    Zone::ALL
        .into_iter()
        .flat_map(|z| l.zone(z).iter().enumerate().map(move |(i, c)| (z, i, c)))
        .collect()
}

/// A new ID unique across the three zones: the module name, then `-2`, `-3`….
pub fn new_id(l: &BarLayout, m: Module) -> String {
    let base = m.as_str().replace('_', "-");
    if find(l, &base).is_none() {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|id| find(l, id).is_none())
        .expect("an unused id")
}

/// Move a chip to `zone` at `index` (clamped); the chip keeps its ID and options.
pub fn move_to(l: &mut BarLayout, id: &str, zone: Zone, index: usize) -> bool {
    let Some((z, i)) = find(l, id) else {
        return false;
    };
    if z != zone && l.zone(zone).len() >= MAX_CHIPS_PER_ZONE {
        return false;
    }
    let c = l.zone_mut(z).remove(i);
    let list = l.zone_mut(zone);
    let index = index.min(list.len());
    list.insert(index, c);
    true
}

/// Up/down inside the zone; past either end the chip moves to the
/// neighbouring zone (end of the previous one, start of the next one).
pub fn shift(l: &mut BarLayout, id: &str, dir: i32) -> bool {
    let Some((z, i)) = find(l, id) else {
        return false;
    };
    let zi = Zone::ALL.iter().position(|x| *x == z).unwrap_or(0) as i32;
    if dir < 0 {
        if i > 0 {
            l.zone_mut(z).swap(i, i - 1);
            true
        } else if zi > 0 {
            let to = Zone::ALL[(zi - 1) as usize];
            let end = l.zone(to).len();
            move_to(l, id, to, end)
        } else {
            false
        }
    } else if i + 1 < l.zone(z).len() {
        l.zone_mut(z).swap(i, i + 1);
        true
    } else if zi < 2 {
        move_to(l, id, Zone::ALL[(zi + 1) as usize], 0)
    } else {
        false
    }
}

pub fn add(l: &mut BarLayout, m: Module, zone: Zone, after: Option<usize>) -> Option<String> {
    if l.zone(zone).len() >= MAX_CHIPS_PER_ZONE {
        return None;
    }
    let id = new_id(l, m);
    let mut c = Chip::new(id.clone(), m);
    if m == Module::Separator {
        c.options.style = Some(SeparatorStyle::Line);
    }
    let list = l.zone_mut(zone);
    let at = after.map(|i| i + 1).unwrap_or(list.len()).min(list.len());
    list.insert(at, c);
    Some(id)
}

impl Builder {
    /// Apply an operation to the draft settings. Returns a status message.
    pub fn op(&mut self, s: &mut Settings, op: Op) -> Option<String> {
        let l = &mut s.bar_layout;
        let sel = self.selected.clone();
        match op {
            Op::Select(i) => {
                if let Some((_, _, c)) = ordered(l).get(i) {
                    self.selected = Some(c.id.clone());
                }
            }
            Op::Reorder => match (&self.reorder, &sel) {
                (Some(_), _) => {
                    self.reorder = None;
                    return Some("Position kept".into());
                }
                (None, Some(id)) => {
                    let origin = find(l, id)?;
                    self.reorder = Some(Reorder {
                        id: id.clone(),
                        origin,
                    });
                    return Some(
                        "Reorder: ↑ ↓ move, ← → change zone, Space keeps, Esc cancels".into(),
                    );
                }
                _ => {}
            },
            Op::Up | Op::Down => {
                let id = sel?;
                if !shift(l, &id, if op == Op::Up { -1 } else { 1 }) {
                    return Some("Already at the edge of the bar".into());
                }
            }
            Op::ToZone(z) => {
                let id = sel?;
                let end = l.zone(z).len();
                if find(l, &id).is_some_and(|(cz, _)| cz == z) {
                    return None;
                }
                if !move_to(l, &id, z, end) {
                    return Some(format!("The {} zone is full", z.as_str()));
                }
            }
            Op::Toggle => {
                let id = sel?;
                let c = chip_mut(l, &id)?;
                c.enabled = !c.enabled;
                if c.module == Module::Mpris && c.enabled {
                    s.enable_mpris = true;
                }
            }
            Op::Remove => {
                let id = sel?;
                let (z, i) = find(l, &id)?;
                l.zone_mut(z).remove(i);
                self.reorder = None;
                let next = l
                    .zone(z)
                    .get(i)
                    .or_else(|| l.zone(z).get(i.wrapping_sub(1)))
                    .map(|c| c.id.clone());
                self.selected = next;
                return Some(format!("Removed {id}"));
            }
            Op::OpenCatalog => self.catalog = true,
            Op::CloseCatalog => self.catalog = false,
            Op::Add(m) => {
                let (zone, after) = sel
                    .as_deref()
                    .and_then(|id| find(l, id))
                    .map(|(z, i)| (z, Some(i)))
                    .unwrap_or((Zone::Right, None));
                self.catalog = false;
                match add(l, m, zone, after) {
                    Some(id) => {
                        if m == Module::Mpris {
                            s.enable_mpris = true;
                        }
                        self.selected = Some(id.clone());
                        return Some(format!("Added {} to {}", title(m), zone.as_str()));
                    }
                    None => return Some(format!("The {} zone is full", zone.as_str())),
                }
            }
            Op::Preset => {
                *l = BarLayout::preset();
                let snapshot = s.clone();
                if !snapshot.enable_mpris {
                    for z in Zone::ALL {
                        for c in s.bar_layout.zone_mut(z) {
                            if c.module == Module::Mpris {
                                c.enabled = false;
                            }
                        }
                    }
                }
                self.selected = None;
                self.reorder = None;
                return Some("Preset restored in the draft; Apply to keep it".into());
            }
            Op::Tooltip => {
                let c = chip_mut(l, &sel?)?;
                c.options.tooltip = Some(!c.options.tooltip.unwrap_or(true));
            }
            Op::Style => {
                let c = chip_mut(l, &sel?)?;
                c.options.style = Some(match c.options.style {
                    Some(SeparatorStyle::Space) => SeparatorStyle::Line,
                    _ => SeparatorStyle::Space,
                });
            }
            Op::Width(d) => {
                let c = chip_mut(l, &sel?)?;
                let w = c
                    .options
                    .width
                    .unwrap_or(if c.module == Module::Separator { 9 } else { 0 })
                    as i32;
                let w = (w + d).clamp(0, 512);
                c.options.width = (w > 0).then_some(w as u32);
            }
            Op::Interval(d) => {
                let c = chip_mut(l, &sel?)?;
                let floor = c.module.interval_floor_ms()? as i64;
                let step = if c.module == Module::Weather {
                    5 * 60_000
                } else if c.module == Module::Cava {
                    10
                } else {
                    500
                };
                let cur = c.interval_ms()? as i64;
                let next = (cur + d * step).clamp(floor.max(50), 86_400_000);
                c.options.interval_ms = Some(next as u64);
            }
            Op::EditFormat => {}
        }
        None
    }

    /// Esc in reorder mode: put the chip back where it started.
    pub fn cancel_reorder(&mut self, s: &mut Settings) -> bool {
        match self.reorder.take() {
            Some(r) => {
                move_to(&mut s.bar_layout, &r.id, r.origin.0, r.origin.1);
                true
            }
            None => false,
        }
    }

    /// Finish a pointer drag at the given target.
    pub fn drop(&mut self, s: &mut Settings) -> bool {
        match self.drag.take() {
            Some((id, Some((zone, mut index)))) => {
                if let Some((z, i)) = find(&s.bar_layout, &id) {
                    if z == zone && i < index {
                        index -= 1;
                    }
                }
                self.selected = Some(id.clone());
                move_to(&mut s.bar_layout, &id, zone, index)
            }
            _ => false,
        }
    }
}

/// Check a format template against the module's placeholders.
pub fn check_format(m: Module, text: &str) -> Result<(), String> {
    if text.chars().count() > 120 {
        return Err("at most 120 characters".into());
    }
    let allowed = m
        .placeholders()
        .ok_or_else(|| format!("{} has no text format", title(m)))?;
    for name in template_placeholders(text)? {
        if !allowed.contains(&name.as_str()) {
            return Err(format!(
                "unknown {{{name}}}; use {}",
                allowed
                    .iter()
                    .map(|a| format!("{{{a}}}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
    }
    Ok(())
}

/// One chip of the preview, in logical pixels relative to the bar.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewChip {
    pub x: f64,
    pub w: f64,
    pub label: String,
    pub separator: Option<SeparatorStyle>,
    pub selected: bool,
    pub elided: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub chips: Vec<PreviewChip>,
    /// Chips with no room even after eliding (offered in the overflow menu).
    pub hidden: usize,
}

/// Lay the enabled chips out like the bar does: same zone algorithm, same
/// overflow rules, never overlapping zones.
pub fn preview(
    s: &Settings,
    selected: Option<&str>,
    width: f64,
    mut measure: impl FnMut(&str) -> f64,
) -> Preview {
    let mut measures: [Vec<Measure>; 3] = Default::default();
    let mut labels: [Vec<(String, &Chip)>; 3] = Default::default();
    for (zi, z) in Zone::ALL.into_iter().enumerate() {
        for c in s.bar_layout.zone(z).iter().filter(|c| c.enabled) {
            let label = if c.module == Module::Separator {
                String::new()
            } else {
                sample(c, s)
            };
            let natural = if c.module == Module::Separator {
                0.0
            } else {
                measure(&label)
            };
            let elidable = matches!(c.module, Module::Mpris | Module::Focus | Module::Network);
            let fixed = match (c.module, c.options.width) {
                (Module::Separator, w) => Some(w.unwrap_or(9) as f64),
                (_, Some(w)) => Some(w as f64),
                _ => None,
            };
            measures[zi].push(Measure {
                natural,
                min: if elidable { natural.min(48.0) } else { 0.0 },
                fixed,
            });
            labels[zi].push((label, c));
        }
    }
    let placed = layout_zones(
        [&measures[0], &measures[1], &measures[2]],
        ZoneMetrics {
            width,
            padding: 6.0,
            spacing: 4.0,
            min_spacing: 1.0,
            chip_padding: 7.0,
        },
    );
    let mut chips = Vec::new();
    let mut hidden = 0;
    for zi in 0..3 {
        for (p, (label, c)) in placed[zi].iter().zip(&labels[zi]) {
            if p.hidden {
                hidden += 1;
                continue;
            }
            chips.push(PreviewChip {
                x: p.x,
                w: p.w,
                label: label.clone(),
                separator: (c.module == Module::Separator)
                    .then(|| c.options.style.unwrap_or(SeparatorStyle::Line)),
                selected: selected == Some(c.id.as_str()),
                elided: p.elided,
            });
        }
    }
    Preview { chips, hidden }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(l: &BarLayout, z: Zone) -> Vec<&str> {
        l.zone(z).iter().map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn reorder_between_zones_and_cancel() {
        let mut s = Settings::default();
        let mut b = Builder {
            selected: Some("cpu".into()),
            ..Default::default()
        };
        b.op(&mut s, Op::Reorder).unwrap();
        b.op(&mut s, Op::Down);
        b.op(&mut s, Op::Down);
        b.op(&mut s, Op::Down);
        // cpu was 7th of 8 in left: down past memory, then into center start.
        assert_eq!(ids(&s.bar_layout, Zone::Center), vec!["tray", "cpu"]);
        assert!(b.cancel_reorder(&mut s));
        assert_eq!(s.bar_layout, BarLayout::preset());
        b.op(&mut s, Op::ToZone(Zone::Right));
        assert_eq!(ids(&s.bar_layout, Zone::Right).last(), Some(&"cpu"));
        b.op(&mut s, Op::Up);
        assert_eq!(ids(&s.bar_layout, Zone::Right)[8], "cpu");
        assert!(find(&s.bar_layout, "cpu").is_some_and(|(z, _)| z == Zone::Right));
        assert!(victoria_common::config::validate_settings(&s.to_value()).is_empty());
    }

    #[test]
    fn add_toggle_remove_keep_ids_unique() {
        let mut s = Settings::default();
        let mut b = Builder {
            selected: Some("clock".into()),
            ..Default::default()
        };
        b.op(&mut s, Op::Add(Module::Separator));
        b.op(&mut s, Op::Add(Module::Clock));
        let right = ids(&s.bar_layout, Zone::Right);
        assert!(right.contains(&"clock-2") && right.contains(&"separator-4"));
        b.selected = Some("tray".into());
        b.op(&mut s, Op::Toggle);
        assert!(!chip(&s.bar_layout, "tray").unwrap().enabled);
        assert!(
            find(&s.bar_layout, "tray").is_some(),
            "disabled keeps position"
        );
        b.op(&mut s, Op::Remove);
        assert!(find(&s.bar_layout, "tray").is_none());
        assert!(victoria_common::config::validate_settings(&s.to_value()).is_empty());
        s.enable_mpris = true;
        b.op(&mut s, Op::Preset);
        assert_eq!(s.bar_layout, BarLayout::preset());
        s.enable_mpris = false;
        b.op(&mut s, Op::Preset);
        assert!(
            !chip(&s.bar_layout, "mpris").unwrap().enabled,
            "preset keeps MPRIS off"
        );
    }

    #[test]
    fn options_respect_floors() {
        let mut s = Settings::default();
        let mut b = Builder {
            selected: Some("cpu".into()),
            ..Default::default()
        };
        for _ in 0..10 {
            b.op(&mut s, Op::Interval(-1));
        }
        assert_eq!(
            chip(&s.bar_layout, "cpu").unwrap().options.interval_ms,
            Some(1000)
        );
        b.selected = Some("separator".into());
        b.op(&mut s, Op::Style);
        b.op(&mut s, Op::Width(3));
        let sep = chip(&s.bar_layout, "separator").unwrap();
        assert_eq!(sep.options.style, Some(SeparatorStyle::Space));
        assert_eq!(sep.options.width, Some(12));
        assert!(check_format(Module::Cpu, "{icon} {usage}%").is_ok());
        assert!(check_format(Module::Cpu, "{celsius}").is_err());
        assert!(check_format(Module::Power, "x").is_err());
        assert!(victoria_common::config::validate_settings(&s.to_value()).is_empty());
    }

    #[test]
    fn drag_drop_and_mpris_sync() {
        let mut s = Settings::default();
        let mut b = Builder {
            drag: Some(("tags".into(), Some((Zone::Center, 1)))),
            ..Default::default()
        };
        assert!(b.drop(&mut s));
        assert_eq!(ids(&s.bar_layout, Zone::Center), vec!["tray", "tags"]);
        s.enable_mpris = false;
        b.selected = Some("mpris".into());
        b.op(&mut s, Op::Toggle);
        assert!(!chip(&s.bar_layout, "mpris").unwrap().enabled);
        b.op(&mut s, Op::Toggle);
        assert!(s.enable_mpris, "enabling the chip turns MPRIS on");
    }

    #[test]
    fn preview_never_overlaps() {
        let s = Settings::default();
        for width in [320.0, 600.0, 1400.0] {
            let p = preview(&s, Some("clock"), width, |t| t.chars().count() as f64 * 7.0);
            let mut spans: Vec<(f64, f64)> = p.chips.iter().map(|c| (c.x, c.x + c.w)).collect();
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            for w in spans.windows(2) {
                assert!(w[0].1 <= w[1].0 + 0.01, "{width}: {spans:?}");
            }
            assert!(spans.iter().all(|s| s.0 >= 0.0 && s.1 <= width));
        }
    }
}
