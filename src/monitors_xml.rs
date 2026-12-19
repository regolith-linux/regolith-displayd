//! GNOME's display configuration file, monitors.xml, shared with the X11
//! session.
//!
//! GNOME (and gnome-flashback in Regolith's X11 session) keeps the layout of
//! each set of monitors in `$XDG_CONFIG_HOME/monitors.xml`, with system-wide
//! defaults in `monitors.xml` under each of `$XDG_CONFIG_DIRS`. This module
//! reads those files to find the configuration of the connected monitors,
//! turns it into sway commands, and records the layouts kept in this session
//! in the user's file, so that the X11 session shows them too.
//!
//! The rules (precedence, validity and the conversion of physical layouts to
//! sway's logical one) are this daemon's own; they follow GNOME's file format
//! and identify monitors as GNOME does.

use crate::edid;
use crate::modes::supported_scales;
use crate::monitor::{Monitor, MonitorApply, MonitorTransform};
use log::{info, warn};
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// A monitor as GNOME identifies it: connector, vendor, product and serial.
pub type MonitorSpec = (String, String, String, String);

const FILE_NAME: &str = "monitors.xml";

/// How close a size or position divided by a scale must come to a whole
/// number to count as one.
const WHOLE_TOLERANCE: f64 = 0.001;

/// How close two scales must be to count as the same.
const SCALE_EPSILON: f64 = 1e-6;

// ---------------------------------------------------------------------------
// Monitor identity

/// How GNOME identifies `monitor`: from the EDID the kernel exposes for its
/// connector, else as GetCurrentState reports it (outputs without an EDID,
/// such as headless and some virtual ones).
pub fn spec_of(monitor: &Monitor) -> MonitorSpec {
    edid::monitor_spec(monitor.connector()).unwrap_or_else(|| monitor.description().clone())
}

/// A connected monitor: sway's name for its output and GNOME's identity.
#[derive(Debug, Clone)]
pub struct Connected {
    pub connector: String,
    pub spec: MonitorSpec,
}

/// The connected `monitors`, each with GNOME's identity.
pub fn connected(monitors: &[Monitor]) -> Vec<Connected> {
    monitors
        .iter()
        .map(|monitor| Connected {
            connector: monitor.connector().to_string(),
            spec: spec_of(monitor),
        })
        .collect()
}

/// The identities of `connected`, sorted: the key a configuration must have
/// to apply to them.
pub fn key_of(connected: &[Connected]) -> Vec<MonitorSpec> {
    let mut key: Vec<MonitorSpec> = connected.iter().map(|c| c.spec.clone()).collect();
    key.sort();
    key.dedup();
    key
}

// ---------------------------------------------------------------------------
// The file

/// An XML element: its name, attributes, text and child elements, and where it
/// is in the file.
#[derive(Debug, Default, Clone)]
struct Element {
    name: String,
    attributes: Vec<(String, String)>,
    text: String,
    children: Vec<Element>,
    span: (usize, usize),
}

impl Element {
    fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().rev().find(|child| child.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// A well-formed file: its text, its root element, and where the root's end
/// tag starts (None for an empty root element).
struct Document {
    source: String,
    root: Element,
    root_end: Option<usize>,
}

fn open_element(start: &BytesStart, at: usize) -> Result<Element, String> {
    let name = std::str::from_utf8(start.name().as_ref())
        .map_err(|e| e.to_string())?
        .to_string();
    let mut attributes = Vec::new();
    for attribute in start.attributes() {
        let attribute = attribute.map_err(|e| e.to_string())?;
        let key = std::str::from_utf8(attribute.key.as_ref())
            .map_err(|e| e.to_string())?
            .to_string();
        let value = attribute
            .unescape_value()
            .map_err(|e| e.to_string())?
            .into_owned();
        attributes.push((key, value));
    }
    Ok(Element {
        name,
        attributes,
        span: (at, at),
        ..Element::default()
    })
}

/// Parse `source` as an XML document, or say why it isn't well-formed.
fn parse_document(source: &str) -> Result<Document, String> {
    let mut reader = Reader::from_str(source);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut root_end = None;
    let outside = |what: &str| Err(format!("{what} outside the root element"));
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .map_err(|e| format!("at byte {}: {e}", reader.error_position()))?;
        let end = reader.buffer_position() as usize;
        let text = match event {
            Event::Start(element) => {
                if stack.is_empty() && root.is_some() {
                    return outside("an element");
                }
                stack.push(open_element(&element, start)?);
                continue;
            }
            Event::Empty(element) => {
                let mut element = open_element(&element, start)?;
                element.span.1 = end;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None if root.is_some() => return outside("an element"),
                    None => root = Some(element),
                }
                continue;
            }
            Event::End(_) => {
                let mut element = stack.pop().ok_or("unexpected end tag")?;
                element.span.1 = end;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => {
                        root = Some(element);
                        root_end = Some(start);
                    }
                }
                continue;
            }
            Event::Text(text) => text.decode().map_err(|e| e.to_string())?.into_owned(),
            Event::CData(text) => text.decode().map_err(|e| e.to_string())?.into_owned(),
            Event::GeneralRef(reference) => match reference.resolve_char_ref() {
                Ok(Some(c)) => c.to_string(),
                Ok(None) => {
                    let name = reference.decode().map_err(|e| e.to_string())?;
                    resolve_xml_entity(&name)
                        .ok_or_else(|| format!("unknown entity &{name};"))?
                        .to_string()
                }
                Err(e) => return Err(e.to_string()),
            },
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => continue,
        };
        match stack.last_mut() {
            Some(element) => element.text.push_str(&text),
            None if text.trim().is_empty() => {}
            None => return outside("text"),
        }
    }
    if !stack.is_empty() {
        return Err(String::from("unclosed element at the end of the file"));
    }
    let root = root.ok_or("no root element")?;
    Ok(Document {
        source: source.to_string(),
        root,
        root_end,
    })
}

/// Why a file is not used, unless it is simply missing.
enum Unusable {
    Missing,
    Invalid(String),
}

/// Read `path` as a version 2 monitors.xml file.
fn load(path: &Path) -> Result<Document, Unusable> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(Unusable::Missing),
        Err(e) => return Err(Unusable::Invalid(format!("cannot read it: {e}"))),
    };
    let source =
        String::from_utf8(bytes).map_err(|_| Unusable::Invalid("not UTF-8 text".into()))?;
    let document = parse_document(source.strip_prefix('\u{feff}').unwrap_or(&source))
        .map_err(|e| Unusable::Invalid(format!("not well-formed XML: {e}")))?;
    if document.root.name != "monitors" {
        return Err(Unusable::Invalid(format!(
            "the root element is <{}>, not <monitors>",
            document.root.name
        )));
    }
    match document.root.attribute("version") {
        Some("2") => Ok(document),
        Some(version) => Err(Unusable::Invalid(format!(
            "version {version} is not supported"
        ))),
        None => Err(Unusable::Invalid("no version".into())),
    }
}

/// The user's file, `$XDG_CONFIG_HOME/monitors.xml` (`~/.config` by default).
pub fn user_file() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| crate::home_dir().map(|home| home.join(".config")))?;
    Some(dir.join(FILE_NAME))
}

/// The system files, `monitors.xml` in each of `$XDG_CONFIG_DIRS`
/// (`/etc/xdg` by default), in that order.
pub fn system_files() -> Vec<PathBuf> {
    let dirs = std::env::var("XDG_CONFIG_DIRS").unwrap_or_default();
    if dirs.is_empty() {
        return vec![Path::new("/etc/xdg").join(FILE_NAME)];
    }
    dirs.split(':')
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(FILE_NAME))
        .collect()
}

// ---------------------------------------------------------------------------
// Configurations

#[derive(Debug, Clone, PartialEq)]
struct FileMode {
    width: i32,
    height: i32,
    rate: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct FileLogicalMonitor {
    x: i32,
    y: i32,
    scale: f64,
    primary: bool,
    transform: u32,
    spec: MonitorSpec,
    mode: FileMode,
}

#[derive(Debug, Clone, PartialEq)]
struct Layout {
    physical: bool,
    logical: Vec<FileLogicalMonitor>,
    disabled: Vec<MonitorSpec>,
}

/// A `<configuration>` of a file: the monitors it is for, if all of them
/// are fully identified, its layout or why it is invalid, and where it is.
struct Configuration {
    key: Option<Vec<MonitorSpec>>,
    layout: Result<Layout, String>,
    span: (usize, usize),
}

fn text_of<'a>(parent: &'a Element, name: &str) -> Result<&'a str, String> {
    parent
        .child(name)
        .map(|element| element.text.trim())
        .ok_or_else(|| format!("no <{name}> in <{}>", parent.name))
}

fn number<T: std::str::FromStr>(parent: &Element, name: &str) -> Result<T, String> {
    let text = text_of(parent, name)?;
    text.parse()
        .map_err(|_| format!("<{name}> is not a valid number: {text:?}"))
}

fn yes_no(parent: &Element, name: &str) -> Result<bool, String> {
    match parent.child(name).map(|element| element.text.trim()) {
        None | Some("no") => Ok(false),
        Some("yes") => Ok(true),
        Some(other) => Err(format!("<{name}> is neither yes nor no: {other:?}")),
    }
}

/// A `<monitorspec>`: all four fields, taken as written.
fn parse_spec(element: &Element) -> Result<MonitorSpec, String> {
    let field = |name: &str| {
        element
            .child(name)
            .map(|field| field.text.clone())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("incomplete monitor spec: no <{name}>"))
    };
    Ok((
        field("connector")?,
        field("vendor")?,
        field("product")?,
        field("serial")?,
    ))
}

/// GNOME's rotations and sway's quarter turns: GNOME's rotations turn the
/// picture counter-clockwise and sway's clockwise, so `left` is sway's "270"
/// and `right` its "90". `flipped` flips before turning, in both.
const ROTATIONS: [(&str, &str); 4] = [
    ("normal", ""),
    ("left", "270"),
    ("upside_down", "180"),
    ("right", "90"),
];

/// sway's name for GNOME's `rotation`, flipped or not.
fn sway_transform(rotation: &str, flipped: bool) -> Option<String> {
    let (_, turn) = ROTATIONS.iter().find(|(name, _)| *name == rotation)?;
    Some(match (flipped, turn.is_empty()) {
        (false, true) => String::from("normal"),
        (false, false) => turn.to_string(),
        (true, true) => String::from("flipped"),
        (true, false) => format!("flipped-{turn}"),
    })
}

/// GNOME's rotation, and whether it is flipped, for sway's transform `sway`.
fn gnome_transform(sway: &str) -> (&'static str, bool) {
    let (flipped, turn) = match sway.strip_prefix("flipped") {
        Some(turn) => (true, turn.strip_prefix('-').unwrap_or(turn)),
        None => (false, if sway == "normal" { "" } else { sway }),
    };
    let rotation = ROTATIONS
        .iter()
        .find(|(_, t)| *t == turn)
        .map_or("normal", |(name, _)| *name);
    (rotation, flipped)
}

/// The transform of a logical monitor, numbered as [`MonitorTransform`]:
/// the one whose sway name shows the picture GNOME shows.
fn parse_transform(logical: &Element) -> Result<u32, String> {
    let Some(transform) = logical.child("transform") else {
        return Ok(MonitorTransform::Normal as u32);
    };
    let rotation = transform
        .child("rotation")
        .map_or("normal", |r| r.text.trim());
    let sway = sway_transform(rotation, yes_no(transform, "flipped")?)
        .ok_or_else(|| format!("unknown rotation {rotation:?}"))?;
    Ok(MonitorTransform::from_sway(&Some(sway)) as u32)
}

fn parse_logical_monitor(logical: &Element) -> Result<FileLogicalMonitor, String> {
    let x = number(logical, "x")?;
    let y = number(logical, "y")?;
    let scale = match logical.child("scale") {
        None => 1.0,
        Some(_) => number::<f64>(logical, "scale")?,
    };
    if !scale.is_finite() || scale <= 0.0 {
        return Err(format!("invalid scale {scale}"));
    }
    let primary = yes_no(logical, "primary")?;
    let transform = parse_transform(logical)?;
    let monitors: Vec<&Element> = logical.children_named("monitor").collect();
    let monitor = match monitors.as_slice() {
        [] => return Err(String::from("a logical monitor without a monitor")),
        [monitor] => *monitor,
        _ => {
            return Err(String::from(
                "a logical monitor on several monitors (mirroring)",
            ))
        }
    };
    let spec = parse_spec(
        monitor
            .child("monitorspec")
            .ok_or("a monitor without a <monitorspec>")?,
    )?;
    let mode = monitor.child("mode").ok_or("a monitor without a <mode>")?;
    let mode = FileMode {
        width: number(mode, "width")?,
        height: number(mode, "height")?,
        rate: number(mode, "rate")?,
    };
    if mode.width <= 0 || mode.height <= 0 || !mode.rate.is_finite() || mode.rate < 0.0 {
        return Err(format!(
            "invalid mode {}x{}@{}",
            mode.width, mode.height, mode.rate
        ));
    }
    Ok(FileLogicalMonitor {
        x,
        y,
        scale,
        primary,
        transform,
        spec,
        mode,
    })
}

fn parse_layout(configuration: &Element) -> Result<Layout, String> {
    let physical = match configuration.child("layoutmode").map(|m| m.text.trim()) {
        None | Some("physical") => true,
        Some("logical") => false,
        Some(other) => return Err(format!("unknown layout mode {other:?}")),
    };
    let logical = configuration
        .children_named("logicalmonitor")
        .map(parse_logical_monitor)
        .collect::<Result<Vec<_>, _>>()?;
    if logical.is_empty() {
        return Err(String::from("no logical monitor"));
    }
    let mut disabled = Vec::new();
    for block in configuration.children_named("disabled") {
        for spec in block.children_named("monitorspec") {
            disabled.push(parse_spec(spec)?);
        }
    }
    for (i, monitor) in logical.iter().enumerate() {
        if logical[..i].iter().any(|other| other.spec == monitor.spec) {
            return Err(format!("monitor {:?} is used twice", monitor.spec));
        }
        if disabled.contains(&monitor.spec) {
            return Err(format!(
                "monitor {:?} is both enabled and disabled",
                monitor.spec
            ));
        }
    }
    Ok(Layout {
        physical,
        logical,
        disabled,
    })
}

/// The monitors `configuration` is for, if every one of them is fully
/// identified: those of its logical monitors and the disabled ones.
fn key_of_configuration(configuration: &Element) -> Option<Vec<MonitorSpec>> {
    let mut specs = Vec::new();
    for logical in configuration.children_named("logicalmonitor") {
        for monitor in logical.children_named("monitor") {
            specs.push(parse_spec(monitor.child("monitorspec")?).ok()?);
        }
    }
    for block in configuration.children_named("disabled") {
        for spec in block.children_named("monitorspec") {
            specs.push(parse_spec(spec).ok()?);
        }
    }
    specs.sort();
    specs.dedup();
    Some(specs)
}

fn configurations(document: &Document) -> Vec<Configuration> {
    document
        .root
        .children_named("configuration")
        .map(|element| Configuration {
            key: key_of_configuration(element),
            layout: parse_layout(element),
            span: element.span,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// From a configuration to sway's layout

/// A logical monitor, ready for sway: the output, its mode, scale, transform
/// and position in sway's logical layout, and whether it is primary.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub connector: String,
    pub width: i32,
    pub height: i32,
    pub rate: f64,
    pub scale: f64,
    pub transform: u32,
    pub x: i32,
    pub y: i32,
    pub primary: bool,
}

/// A configuration for the connected monitors: the outputs to switch on and
/// the outputs to switch off.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub enabled: Vec<Placement>,
    pub disabled: Vec<String>,
}

impl Plan {
    /// The sway commands that apply the plan: the outputs it uses first, so
    /// that some output stays on all along, then the others switched off.
    pub fn sway_commands(&self) -> Vec<String> {
        let mut commands: Vec<String> = self
            .enabled
            .iter()
            .map(|p| {
                let mode = if p.rate > 0.0 {
                    format!("{}x{}@{:.3}Hz", p.width, p.height, p.rate)
                } else {
                    format!("{}x{}", p.width, p.height)
                };
                let transform =
                    MonitorTransform::from_u32(p.transform).unwrap_or(MonitorTransform::Normal);
                format!(
                    "output \"{}\" enable mode {mode} position {} {} scale {} transform {}",
                    p.connector,
                    p.x,
                    p.y,
                    p.scale,
                    transform.to_sway()
                )
            })
            .collect();
        commands.extend(
            self.disabled
                .iter()
                .map(|connector| format!("output \"{connector}\" disable")),
        );
        commands
    }

    /// The output marked primary.
    pub fn primary(&self) -> Option<&str> {
        self.enabled
            .iter()
            .find(|p| p.primary)
            .map(|p| p.connector.as_str())
    }
}

/// `value` rounded to the nearest whole number, halves away from zero.
fn round(value: f64) -> i32 {
    value.round() as i32
}

fn is_whole(value: f64) -> bool {
    (value - value.round()).abs() <= WHOLE_TOLERANCE
}

/// A logical monitor during the conversion: its position, its size in
/// physical pixels (the mode, turned) and its scale.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Item {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
}

impl Item {
    fn logical_width(&self) -> i32 {
        round(f64::from(self.width) / self.scale)
    }

    fn logical_height(&self) -> i32 {
        round(f64::from(self.height) / self.scale)
    }

    fn logical_rect(&self) -> (i32, i32, i32, i32) {
        (
            self.x,
            self.y,
            self.x.saturating_add(self.logical_width()),
            self.y.saturating_add(self.logical_height()),
        )
    }

    /// Position and size along one axis (x for `horizontal`, y otherwise),
    /// physical and logical.
    fn along(&self, horizontal: bool) -> (i32, i32, i32) {
        if horizontal {
            (self.x, self.width, self.logical_width())
        } else {
            (self.y, self.height, self.logical_height())
        }
    }

    fn set_along(&mut self, horizontal: bool, value: i32) {
        if horizontal {
            self.x = value;
        } else {
            self.y = value;
        }
    }
}

/// Step 0: a scale that doesn't divide the mode into whole logical pixels
/// becomes the closest scale GetCurrentState offers for the mode (the
/// smaller one on a tie).
fn snap_scale(scale: f64, mode: &FileMode, width: i32, height: i32) -> f64 {
    if is_whole(f64::from(width) / scale) && is_whole(f64::from(height) / scale) {
        return scale;
    }
    supported_scales(mode.width, mode.height)
        .into_iter()
        .fold(None, |best: Option<f64>, candidate| match best {
            Some(b) if (b - scale).abs() <= (candidate - scale).abs() => Some(b),
            _ => Some(candidate),
        })
        .unwrap_or(scale)
}

/// Step 3 or 4: the monitors form one chain along the axis from 0, each
/// starting where the previous one ends (physical sizes). Each is then placed
/// after the previous one in logical sizes, centred across the axis on it.
fn line(items: &mut [Item], horizontal: bool) -> bool {
    let mut order: Vec<usize> = Vec::new();
    let mut next = 0i64;
    for _ in 0..items.len() {
        let found = (0..items.len())
            .find(|i| !order.contains(i) && i64::from(items[*i].along(horizontal).0) == next);
        let Some(i) = found else { break };
        order.push(i);
        next += i64::from(items[i].along(horizontal).1);
    }
    if order.len() != items.len() {
        return false;
    }
    let mut position = 0;
    let mut previous: Option<Item> = None;
    for &i in &order {
        let item = &mut items[i];
        let logical = item.along(horizontal).2;
        item.set_along(horizontal, position);
        if let Some(previous) = previous {
            let (before, _, before_size) = previous.along(!horizontal);
            let size = item.along(!horizontal).2;
            let across =
                before + round(f64::from(before_size) / 2.0) - round(f64::from(size) / 2.0);
            item.set_along(!horizontal, across);
        }
        position += logical;
        previous = Some(*item);
    }
    true
}

/// Step 5 or 6: an edge of the first monitor that every monitor touches with
/// one of its edges across the axis is the baseline. Monitors before it are
/// moved to end on it in logical size (unless their scale is 1), and the
/// monitors on each side are packed along the axis from 0, in order of their
/// position.
fn baseline(items: &mut [Item], horizontal: bool) -> bool {
    let across = !horizontal;
    let first = items[0].along(across);
    let touches = |line: i32| {
        items
            .iter()
            .all(|m| m.along(across).0 == line || m.along(across).0 + m.along(across).1 == line)
    };
    let Some(base) = [first.0, first.0 + first.1]
        .into_iter()
        .find(|&line| touches(line))
    else {
        return false;
    };
    for item in items.iter_mut() {
        let (start, _, logical) = item.along(across);
        if start != base && (item.scale - 1.0).abs() > SCALE_EPSILON {
            item.set_along(across, base - logical);
        }
    }
    for before in [true, false] {
        let mut side: Vec<usize> = (0..items.len())
            .filter(|&i| (items[i].along(across).0 != base) == before)
            .collect();
        side.sort_by_key(|&i| items[i].along(horizontal).0);
        let mut position = 0;
        for i in side {
            let logical = items[i].along(horizontal).2;
            items[i].set_along(horizontal, position);
            position += logical;
        }
    }
    true
}

/// Convert a physical layout to sway's logical one. Returns the positions,
/// in the order of `items`, after the scales of `items` were snapped.
fn convert_physical(items: &mut [Item]) {
    let first_scale = items[0].scale;
    let uniform = items
        .iter()
        .all(|m| (m.scale - first_scale).abs() <= SCALE_EPSILON);
    if uniform
        && items.iter().all(|m| {
            is_whole(f64::from(m.x) / first_scale) && is_whole(f64::from(m.y) / first_scale)
        })
    {
        for item in items.iter_mut() {
            item.x = round(f64::from(item.x) / first_scale);
            item.y = round(f64::from(item.y) / first_scale);
        }
    } else if check_shape(&items.iter().map(Item::logical_rect).collect::<Vec<_>>()).is_ok() {
        // Already a valid logical layout.
    } else if !(line(items, true)
        || line(items, false)
        || baseline(items, true)
        || baseline(items, false))
    {
        let mut x = 0;
        for item in items.iter_mut() {
            item.x = x;
            item.y = 0;
            x += item.logical_width();
        }
    }
    let min_x = items.iter().map(|m| m.x).min().unwrap_or(0);
    let min_y = items.iter().map(|m| m.y).min().unwrap_or(0);
    for item in items.iter_mut() {
        item.x -= min_x;
        item.y -= min_y;
    }
}

/// The layout checks of Apply, without the primary: no negative position, no
/// overlap, connected through shared edges, starting at (0, 0).
fn check_shape(rects: &[(i32, i32, i32, i32)]) -> Result<(), &'static str> {
    crate::check_layout_shape(rects)
}

/// Turn `layout` into a plan for `connected`, or say why it can't be applied.
fn plan(layout: &Layout, connected: &[Connected]) -> Result<Plan, String> {
    let connector_of = |spec: &MonitorSpec| {
        connected
            .iter()
            .find(|c| &c.spec == spec)
            .map(|c| c.connector.clone())
            .ok_or_else(|| format!("monitor {spec:?} is not connected"))
    };
    let mut items = Vec::new();
    for monitor in &layout.logical {
        let (mut width, mut height) = (monitor.mode.width, monitor.mode.height);
        if monitor.transform % 2 == 1 {
            std::mem::swap(&mut width, &mut height);
        }
        let scale = if layout.physical {
            snap_scale(monitor.scale, &monitor.mode, width, height)
        } else {
            monitor.scale
        };
        items.push(Item {
            x: monitor.x,
            y: monitor.y,
            width,
            height,
            scale,
        });
    }
    if layout.physical {
        convert_physical(&mut items);
    }
    let rects: Vec<_> = items.iter().map(Item::logical_rect).collect();
    let primaries = layout.logical.iter().filter(|m| m.primary).count();
    crate::check_layout(&rects, primaries).map_err(String::from)?;
    let mut enabled = Vec::new();
    for (monitor, item) in layout.logical.iter().zip(&items) {
        enabled.push(Placement {
            connector: connector_of(&monitor.spec)?,
            width: monitor.mode.width,
            height: monitor.mode.height,
            rate: (monitor.mode.rate * 1000.0).round() / 1000.0,
            scale: item.scale,
            transform: monitor.transform,
            x: item.x,
            y: item.y,
            primary: monitor.primary,
        });
    }
    let disabled = layout
        .disabled
        .iter()
        .map(connector_of)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Plan { enabled, disabled })
}

// ---------------------------------------------------------------------------
// The files together: stores and the policy

/// Where configurations come from: the system files or the user's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Store {
    System,
    User,
}

/// The order the stores are searched in without a stores policy: the user's
/// file beats the system files.
const DEFAULT_STORES: [Store; 2] = [Store::User, Store::System];

/// Every file there is to consider: the system files in directory order and
/// the user's file, each with its path; and the stores policy in effect, if
/// any (the stores it names, in its order).
struct Files {
    system: Vec<(PathBuf, Document)>,
    user: Option<(PathBuf, Result<Document, Unusable>)>,
    stores: Option<Vec<Store>>,
}

impl Files {
    /// Read every file, logging the ones that are passed over.
    fn read() -> Files {
        let mut system = Vec::new();
        for path in system_files() {
            match load(&path) {
                Ok(document) => system.push((path, document)),
                Err(Unusable::Missing) => {}
                Err(Unusable::Invalid(why)) => warn!("Ignoring {}: {why}", path.display()),
            }
        }
        let user = user_file().map(|path| {
            let document = load(&path);
            if let Err(Unusable::Invalid(why)) = &document {
                warn!("Ignoring {}: {why}", path.display());
            }
            (path, document)
        });
        let mut files = Files {
            system,
            user,
            stores: None,
        };
        files.stores = files.stores_policy();
        files
    }

    /// The files that are used, in the order a policy is looked for: the
    /// system files, then the user's file.
    fn documents(&self) -> impl Iterator<Item = (&Path, &Document)> {
        self.system
            .iter()
            .map(|(path, document)| (path.as_path(), document))
            .chain(self.user.iter().filter_map(|(path, document)| {
                document
                    .as_ref()
                    .ok()
                    .map(|document| (path.as_path(), document))
            }))
    }

    /// The stores the policy that counts names, in its order: the first
    /// `<policy>` met in the files that are used counts, and only through its
    /// `<stores>` list; any later `<policy>` is passed over.
    fn stores_policy(&self) -> Option<Vec<Store>> {
        let mut counting: Option<(&Path, &Element)> = None;
        for (path, document) in self.documents() {
            for policy in document.root.children_named("policy") {
                match counting {
                    None => counting = Some((path, policy)),
                    Some((first, _)) => warn!(
                        "Ignoring the <policy> at byte {} of {}: the one in {} counts",
                        policy.span.0,
                        path.display(),
                        first.display()
                    ),
                }
            }
        }
        let (path, policy) = counting?;
        let list = policy.children_named("stores").next()?;
        let mut stores = Vec::new();
        for store in list.children_named("store") {
            let named = match store.text.trim() {
                "system" => Store::System,
                "user" => Store::User,
                other => {
                    warn!(
                        "Disregarding <store>{other}</store> in the policy of {}",
                        path.display()
                    );
                    continue;
                }
            };
            if !stores.contains(&named) {
                stores.push(named);
            }
        }
        info!("Stores policy of {}: {stores:?}", path.display());
        Some(stores)
    }

    /// The files to search, best first: the stores in the policy's order (or
    /// the user's file before the system files), the system files in
    /// directory order. A store the policy leaves out is not searched.
    fn search_order(&self) -> Vec<(&Path, &Document)> {
        let stores = self.stores.as_deref().unwrap_or(&DEFAULT_STORES);
        let mut order = Vec::new();
        for store in stores {
            match store {
                Store::System => order.extend(
                    self.system
                        .iter()
                        .map(|(path, document)| (path.as_path(), document)),
                ),
                Store::User => order.extend(self.user.iter().filter_map(|(path, document)| {
                    document
                        .as_ref()
                        .ok()
                        .map(|document| (path.as_path(), document))
                })),
            }
        }
        order
    }

    /// Whether a kept layout may be written to the user's file: not when a
    /// stores policy leaves the user's store out.
    fn user_writable(&self) -> bool {
        match &self.stores {
            None => true,
            Some(stores) => stores.contains(&Store::User),
        }
    }
}

/// The configuration to apply to the `connected` monitors, if any: the last
/// valid one for exactly those monitors in the user's file, else in the
/// first system file that has one, unless a stores policy orders or limits
/// the stores otherwise. Invalid configurations are skipped.
pub fn find_configuration(connected: &[Connected]) -> Option<Plan> {
    let key = key_of(connected);
    let files = Files::read();
    for (path, document) in files.search_order() {
        for configuration in configurations(document).iter().rev() {
            if configuration.key.as_ref() != Some(&key) {
                continue;
            }
            match configuration
                .layout
                .as_ref()
                .map_err(String::clone)
                .and_then(|layout| plan(layout, connected))
            {
                Ok(plan) => {
                    info!(
                        "Using the configuration at byte {} of {}",
                        configuration.span.0,
                        path.display()
                    );
                    return Some(plan);
                }
                Err(why) => warn!(
                    "Skipping the configuration at byte {} of {}: {why}",
                    configuration.span.0,
                    path.display()
                ),
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Recording kept layouts for the X11 session

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            c => escaped.push(c),
        }
    }
    escaped
}

fn write_spec(out: &mut String, indent: &str, spec: &MonitorSpec) {
    out.push_str(&format!("{indent}<monitorspec>\n"));
    for (name, value) in [
        ("connector", &spec.0),
        ("vendor", &spec.1),
        ("product", &spec.2),
        ("serial", &spec.3),
    ] {
        out.push_str(&format!("{indent}  <{name}>{}</{name}>\n", escape(value)));
    }
    out.push_str(&format!("{indent}</monitorspec>\n"));
}

/// What GNOME records about a monitor besides its layout and mode, kept from
/// the configurations a kept layout replaces: `<underscanning>`,
/// `<rgbrange>`, `<colormode>` and `<maxbpc>` of the `<monitor>`, and
/// `<presentation>` of its `<logicalmonitor>`. None where nothing is carried.
#[derive(Debug, Default, Clone, PartialEq)]
struct Carried {
    underscanning: Option<bool>,
    rgbrange: Option<&'static str>,
    colormode: Option<&'static str>,
    maxbpc: Option<u32>,
    presentation: Option<bool>,
}

fn parse_yes_no(text: &str) -> Option<bool> {
    match text.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

fn parse_one_of(text: &str, values: &[&'static str]) -> Option<&'static str> {
    values.iter().copied().find(|value| *value == text.trim())
}

fn parse_maxbpc(text: &str) -> Option<u32> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl Carried {
    /// Take each element `element` holds, overriding what an earlier one
    /// gave; a value that doesn't parse leaves nothing to carry.
    fn take_from_monitor(&mut self, monitor: &Element) {
        if let Some(e) = monitor.child("underscanning") {
            self.underscanning = parse_yes_no(&e.text);
        }
        if let Some(e) = monitor.child("rgbrange") {
            self.rgbrange = parse_one_of(&e.text, &["auto", "full", "limited"]);
        }
        if let Some(e) = monitor.child("colormode") {
            self.colormode = parse_one_of(&e.text, &["default", "bt2100"]);
        }
        if let Some(e) = monitor.child("maxbpc") {
            self.maxbpc = parse_maxbpc(&e.text);
        }
    }

    fn take_from_logical(&mut self, logical: &Element) {
        if let Some(e) = logical.child("presentation") {
            self.presentation = parse_yes_no(&e.text);
        }
    }

    /// What the `replaced` configurations, in file order, carry for the
    /// monitor `spec`: each element from the last one that has it.
    fn of(spec: &MonitorSpec, replaced: &[&Element]) -> Carried {
        let mut carried = Carried::default();
        for configuration in replaced {
            for logical in configuration.children_named("logicalmonitor") {
                for monitor in logical.children_named("monitor") {
                    let same = monitor
                        .child("monitorspec")
                        .and_then(|s| parse_spec(s).ok())
                        .is_some_and(|s| &s == spec);
                    if same {
                        carried.take_from_logical(logical);
                        carried.take_from_monitor(monitor);
                    }
                }
            }
        }
        carried
    }
}

/// The configurations of `document` for exactly the monitors `key`, in file
/// order: those a kept layout for them replaces.
fn replaced_configurations<'a>(document: &'a Document, key: &[MonitorSpec]) -> Vec<&'a Element> {
    document
        .root
        .children_named("configuration")
        .filter(|element| key_of_configuration(element).as_deref() == Some(key))
        .collect()
}

/// The monitors a kept layout is for: the enabled ones with their monitor
/// and mode, the specs of the disabled ones, and all of them sorted (the
/// configuration key).
#[allow(clippy::type_complexity)]
fn recorded_monitors<'a>(
    layout: &'a [MonitorApply],
    monitors: &'a [Monitor],
) -> Option<(
    Vec<(
        &'a MonitorApply,
        &'a Monitor,
        &'a crate::modes::Modes,
        MonitorSpec,
    )>,
    Vec<MonitorSpec>,
    Vec<MonitorSpec>,
)> {
    let mut enabled = Vec::new();
    for logical in layout {
        let monitor = logical.search_monitor(monitors)?;
        let mode = logical.mode(monitors)?;
        enabled.push((logical, monitor, mode, spec_of(monitor)));
    }
    let disabled: Vec<MonitorSpec> = monitors
        .iter()
        .filter(|monitor| {
            !enabled
                .iter()
                .any(|(_, m, _, _)| m.connector() == monitor.connector())
        })
        .map(spec_of)
        .collect();
    let mut key: Vec<MonitorSpec> = enabled.iter().map(|(_, _, _, spec)| spec.clone()).collect();
    key.extend(disabled.iter().cloned());
    key.sort();
    key.dedup();
    Some((enabled, disabled, key))
}

/// The `<configuration>` that records a kept layout, in physical layout mode
/// at the whole-number scale `scale`, indented for a child of `<monitors>`,
/// with what the `replaced` configurations carry for each monitor.
fn recorded_configuration(
    enabled: &[(&MonitorApply, &Monitor, &crate::modes::Modes, MonitorSpec)],
    disabled: &[MonitorSpec],
    scale: i32,
    replaced: &[&Element],
) -> String {
    let mut out = String::from("  <configuration>\n    <layoutmode>physical</layoutmode>\n");
    for (logical, _, mode, spec) in enabled {
        let carried = Carried::of(spec, replaced);
        let (x, y) = logical.position();
        out.push_str("    <logicalmonitor>\n");
        out.push_str(&format!("      <x>{}</x>\n", x * scale));
        out.push_str(&format!("      <y>{}</y>\n", y * scale));
        out.push_str(&format!("      <scale>{scale}</scale>\n"));
        if logical.is_primary() {
            out.push_str("      <primary>yes</primary>\n");
        }
        if let Some(presentation) = carried.presentation {
            let value = if presentation { "yes" } else { "no" };
            out.push_str(&format!("      <presentation>{value}</presentation>\n"));
        }
        // The picture sway shows, as GNOME names it.
        let sway = MonitorTransform::from_u32(logical.transform())
            .unwrap_or(MonitorTransform::Normal)
            .to_sway();
        if sway != "normal" {
            let (rotation, flipped) = gnome_transform(sway);
            let flipped = if flipped { "yes" } else { "no" };
            out.push_str(&format!(
                "      <transform>\n        <rotation>{rotation}</rotation>\n        <flipped>{flipped}</flipped>\n      </transform>\n"
            ));
        }
        out.push_str("      <monitor>\n");
        write_spec(&mut out, "        ", spec);
        out.push_str(&format!(
            "        <mode>\n          <width>{}</width>\n          <height>{}</height>\n          <rate>{:.3}</rate>\n        </mode>\n",
            mode.width(),
            mode.height(),
            mode.refresh_rate()
        ));
        // In the order GNOME writes them.
        if let Some(underscanning) = carried.underscanning {
            let value = if underscanning { "yes" } else { "no" };
            out.push_str(&format!("        <underscanning>{value}</underscanning>\n"));
        }
        if let Some(rgbrange) = carried.rgbrange {
            out.push_str(&format!("        <rgbrange>{rgbrange}</rgbrange>\n"));
        }
        if let Some(colormode) = carried.colormode {
            out.push_str(&format!("        <colormode>{colormode}</colormode>\n"));
        }
        if let Some(maxbpc) = carried.maxbpc {
            out.push_str(&format!("        <maxbpc>{maxbpc}</maxbpc>\n"));
        }
        out.push_str("      </monitor>\n    </logicalmonitor>\n");
    }
    if !disabled.is_empty() {
        out.push_str("    <disabled>\n");
        for spec in disabled {
            write_spec(&mut out, "      ", spec);
        }
        out.push_str("    </disabled>\n");
    }
    out.push_str("  </configuration>\n");
    out
}

/// `document` with every configuration for `key` removed and `configuration`
/// added at the end; everything else is kept as it is.
fn merge(document: &Document, key: &[MonitorSpec], configuration: &str) -> String {
    let source = &document.source;
    let bytes = source.as_bytes();
    let mut removed: Vec<(usize, usize)> = configurations(document)
        .into_iter()
        .filter(|c| c.key.as_deref() == Some(key))
        .map(|c| {
            // Also drop the indentation and the line break before it.
            let mut start = c.span.0;
            while start > 0 && matches!(bytes[start - 1], b' ' | b'\t') {
                start -= 1;
            }
            if start > 0 && bytes[start - 1] == b'\n' {
                start -= 1;
            }
            (start, c.span.1)
        })
        .collect();
    removed.sort();
    let (insert_at, insertion, replace_root) = match document.root_end {
        Some(end) => {
            let mut at = end;
            while at > 0 && matches!(bytes[at - 1], b' ' | b'\t') {
                at -= 1;
            }
            if at == 0 || bytes[at - 1] == b'\n' {
                (at, configuration.to_string(), None)
            } else {
                (end, format!("\n{configuration}"), None)
            }
        }
        None => {
            let span = document.root.span;
            (
                span.0,
                format!("<monitors version=\"2\">\n{configuration}</monitors>"),
                Some(span.1),
            )
        }
    };
    let mut out = String::with_capacity(source.len() + insertion.len());
    let mut at = 0;
    for (start, end) in removed {
        if start < at {
            continue;
        }
        out.push_str(&source[at..start]);
        at = end;
    }
    if insert_at >= at {
        out.push_str(&source[at..insert_at]);
        out.push_str(&insertion);
        at = replace_root.unwrap_or(insert_at);
    }
    out.push_str(&source[at..]);
    out
}

/// Replace `path` with `contents` atomically: write a new file next to it,
/// then rename it over the old one.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temporary);
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Record a kept layout in the user's monitors.xml for the X11 session, which
/// supports one whole-number scale for every monitor: only when every
/// enabled output has the same whole-number scale. The configuration replaces
/// those for the same monitors, carrying over what they recorded about each
/// monitor besides its layout; the rest of the file is kept. A file that
/// exists but can't be read as a version 2 monitors.xml is left alone, and
/// so is the file when a stores policy leaves the user's store out.
pub fn record_kept_layout(layout: &[MonitorApply], monitors: &[Monitor]) {
    let Some(first) = layout.first().map(MonitorApply::scale) else {
        return;
    };
    if layout
        .iter()
        .any(|l| (l.scale() - first).abs() > SCALE_EPSILON)
        || (first - first.round()).abs() > SCALE_EPSILON
        || first.round() < 1.0
    {
        info!(
            "Not recording the layout in {FILE_NAME}: the X11 session needs one whole-number scale"
        );
        return;
    }
    let files = Files::read();
    let Some((path, document)) = &files.user else {
        warn!("Not recording the layout in {FILE_NAME}: no home directory");
        return;
    };
    if !files.user_writable() {
        info!(
            "Not recording the layout in {}: the stores policy leaves the user's store out",
            path.display()
        );
        return;
    }
    let Some((enabled, disabled, key)) = recorded_monitors(layout, monitors) else {
        warn!("Not recording the layout in {FILE_NAME}: a monitor or mode is unknown");
        return;
    };
    let scale = first.round() as i32;
    let contents = match document {
        Ok(document) => {
            let replaced = replaced_configurations(document, &key);
            let configuration = recorded_configuration(&enabled, &disabled, scale, &replaced);
            merge(document, &key, &configuration)
        }
        Err(Unusable::Missing) => {
            let configuration = recorded_configuration(&enabled, &disabled, scale, &[]);
            format!("<monitors version=\"2\">\n{configuration}</monitors>\n")
        }
        Err(Unusable::Invalid(why)) => {
            warn!("Not recording the layout in {}: {why}", path.display());
            return;
        }
    };
    match replace_file(path, &contents) {
        Ok(()) => info!("Recorded the layout in {}", path.display()),
        Err(e) => warn!("Cannot record the layout in {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(x: i32, y: i32, width: i32, height: i32, scale: f64) -> Item {
        Item {
            x,
            y,
            width,
            height,
            scale,
        }
    }

    fn converted(mut items: Vec<Item>) -> Vec<(i32, i32)> {
        convert_physical(&mut items);
        items.iter().map(|m| (m.x, m.y)).collect()
    }

    #[test]
    fn physical_layouts_convert_step_by_step() {
        // Already valid with a scaled monitor on the right.
        assert_eq!(
            converted(vec![
                item(0, 0, 800, 600, 1.0),
                item(800, 0, 1280, 800, 2.0)
            ]),
            [(0, 0), (800, 0)]
        );
        // Horizontal line, centred.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(1280, 0, 800, 600, 1.0)
            ]),
            [(0, 100), (640, 0)]
        );
        // Vertical line, centred.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(0, 800, 800, 600, 1.0)
            ]),
            [(80, 0), (0, 400)]
        );
        // Horizontal baseline: two above, one below.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(1280, 0, 1280, 800, 1.0),
                item(320, 800, 800, 600, 1.0)
            ]),
            [(0, 400), (640, 0), (0, 800)]
        );
        // An L shape, resolved by the horizontal baseline.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(1280, 200, 800, 600, 1.0),
                item(1280, 800, 640, 480, 1.0)
            ]),
            [(0, 200), (640, 0), (0, 600)]
        );
        // Neither a line nor a baseline: one row in file order.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(1280, 300, 800, 600, 1.0),
                item(300, 800, 640, 480, 1.0)
            ]),
            [(0, 0), (640, 0), (1440, 0)]
        );
        // One scale for all: positions divided by it.
        assert_eq!(
            converted(vec![
                item(0, 0, 1280, 800, 2.0),
                item(1280, 0, 1280, 800, 2.0)
            ]),
            [(0, 0), (640, 0)]
        );
    }

    #[test]
    fn fractional_scales_snap_to_offered_ones() {
        let mode = FileMode {
            width: 1280,
            height: 800,
            rate: 60.0,
        };
        // 1280 / 1.6 = 800, but 800 / 1.6 = 500: whole, kept.
        assert_eq!(snap_scale(1.6, &mode, 1280, 800), 1.6);
        // 1280 / 1.2 is not whole: the closest offered scale is 1.25.
        assert_eq!(snap_scale(1.2, &mode, 1280, 800), 1.25);
        // A tie between 1.333 and 1.667 goes to the smaller one.
        assert_eq!(snap_scale(1.5, &mode, 1280, 800), (4.0f32 / 3.0) as f64);
    }

    const SPEC_A: &str = "<monitorspec><connector>DP-1</connector><vendor>DEL</vendor>\
        <product>DELL U2415</product><serial>7MT0167G1V0L</serial></monitorspec>";

    fn spec_a() -> MonitorSpec {
        (
            "DP-1".into(),
            "DEL".into(),
            "DELL U2415".into(),
            "7MT0167G1V0L".into(),
        )
    }

    #[test]
    fn rotations_turn_counter_clockwise() {
        let sway = |rotation: &str, flipped: &str| {
            let source = format!(
                "<logicalmonitor><transform><rotation>{rotation}</rotation>\
                 <flipped>{flipped}</flipped></transform></logicalmonitor>"
            );
            let transform = parse_transform(&parse_document(&source).unwrap().root).unwrap();
            MonitorTransform::from_u32(transform).unwrap().to_sway()
        };
        assert_eq!(sway("normal", "no"), "normal");
        assert_eq!(sway("left", "no"), "270");
        assert_eq!(sway("upside_down", "no"), "180");
        assert_eq!(sway("right", "no"), "90");
        assert_eq!(sway("normal", "yes"), "flipped");
        assert_eq!(sway("left", "yes"), "flipped-270");
        assert_eq!(sway("upside_down", "yes"), "flipped-180");
        assert_eq!(sway("right", "yes"), "flipped-90");
    }

    #[test]
    fn recorded_rotations_read_back_the_same() {
        for transform in 0..8u32 {
            let sway = MonitorTransform::from_u32(transform).unwrap().to_sway();
            let (rotation, flipped) = gnome_transform(sway);
            assert_eq!(sway_transform(rotation, flipped).as_deref(), Some(sway));
        }
        assert_eq!(gnome_transform("90"), ("right", false));
        assert_eq!(gnome_transform("flipped-270"), ("left", true));
        assert_eq!(gnome_transform("flipped"), ("normal", true));
        assert_eq!(sway_transform("sideways", false), None);
    }

    #[test]
    fn configurations_parse_with_unknown_elements_ignored() {
        let source = format!(
            "<?xml version=\"1.0\"?>\n<!-- comment -->\n<monitors version=\"2\">\n\
             <policy><stores><store>system</store></stores></policy>\n\
             <configuration><layoutmode>logical</layoutmode><logicalmonitor>\
             <x>10</x><y> 0 </y><scale>2</scale><primary>yes</primary>\
             <transform><rotation>left</rotation><flipped>yes</flipped></transform>\
             <monitor>{SPEC_A}<mode><width>2560</width><height>1440</height>\
             <rate>59.951</rate></mode><underscanning>no</underscanning><maxbpc>8</maxbpc>\
             </monitor><presentation>no</presentation></logicalmonitor></configuration>\n\
             </monitors>\n"
        );
        let document = parse_document(&source).unwrap();
        let configs = configurations(&document);
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].key, Some(vec![spec_a()]));
        let layout = configs[0].layout.as_ref().unwrap();
        assert!(!layout.physical);
        assert_eq!(layout.logical[0].x, 10);
        // "left", flipped: sway turns clockwise, so a quarter turn
        // counter-clockwise is its "flipped-270".
        let transform = MonitorTransform::from_u32(layout.logical[0].transform).unwrap();
        assert_eq!(transform.to_sway(), "flipped-270");
        assert!(layout.logical[0].primary);
        assert_eq!(layout.logical[0].mode.rate, 59.951);
    }

    #[test]
    fn broken_documents_are_refused() {
        for broken in [
            "",
            "<monitors version=\"2\">",
            "<monitors version=\"2\"></monitor>",
            "<monitors version=\"2\"/><monitors/>",
            "text<monitors version=\"2\"/>",
            "<monitors version=\"2\">&bogus;</monitors>",
        ] {
            assert!(parse_document(broken).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn invalid_configurations_say_why() {
        let config = |logical: &str| {
            let source = format!(
                "<monitors version=\"2\"><configuration>{logical}</configuration></monitors>"
            );
            let document = parse_document(&source).unwrap();
            configurations(&document).remove(0).layout
        };
        let monitor = format!(
            "<monitor>{SPEC_A}<mode><width>800</width><height>600</height><rate>60</rate></mode></monitor>"
        );
        assert!(config(&format!(
            "<logicalmonitor><x>0</x><y>0</y><primary>yes</primary>{monitor}</logicalmonitor>"
        ))
        .is_ok());
        assert!(config(&format!(
            "<logicalmonitor><y>0</y>{monitor}</logicalmonitor>"
        ))
        .is_err());
        assert!(config(&format!("<logicalmonitor><x>0</x><y>0</y><transform><rotation>sideways</rotation></transform>{monitor}</logicalmonitor>")).is_err());
        assert!(config(&format!(
            "<logicalmonitor><x>0</x><y>0</y>{monitor}{monitor}</logicalmonitor>"
        ))
        .is_err());
        assert!(config(&format!(
            "<logicalmonitor><x>0</x><y>0</y>{monitor}</logicalmonitor><disabled>{SPEC_A}</disabled>"
        ))
        .is_err());
    }

    fn files(system: &[&str], user: Option<&str>) -> Files {
        let mut files = Files {
            system: system
                .iter()
                .enumerate()
                .map(|(i, source)| {
                    (
                        PathBuf::from(format!("/sys{i}/monitors.xml")),
                        parse_document(source).unwrap(),
                    )
                })
                .collect(),
            user: user.map(|source| {
                (
                    PathBuf::from("/home/monitors.xml"),
                    Ok(parse_document(source).unwrap()),
                )
            }),
            stores: None,
        };
        files.stores = files.stores_policy();
        files
    }

    fn order(files: &Files) -> Vec<String> {
        files
            .search_order()
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect()
    }

    fn policy(stores: &str) -> String {
        format!("<monitors version=\"2\"><policy><stores>{stores}</stores></policy></monitors>")
    }

    #[test]
    fn stores_policy_orders_and_limits_the_search() {
        let plain = "<monitors version=\"2\"/>";
        let user_first = policy("<store>user</store><store>system</store>");
        let system_first = policy("<store>system</store><store>user</store>");
        // No policy: the user's file, then the system files in order.
        let f = files(&[plain, plain], Some(plain));
        assert_eq!(
            order(&f),
            [
                "/home/monitors.xml",
                "/sys0/monitors.xml",
                "/sys1/monitors.xml"
            ]
        );
        assert!(f.user_writable());
        // System first.
        let f = files(&[plain, &system_first], Some(plain));
        assert_eq!(
            order(&f),
            [
                "/sys0/monitors.xml",
                "/sys1/monitors.xml",
                "/home/monitors.xml"
            ]
        );
        assert!(f.user_writable());
        // Only one store: the other is not searched.
        let f = files(&[&policy("<store>user</store>")], Some(plain));
        assert_eq!(order(&f), ["/home/monitors.xml"]);
        assert!(f.user_writable());
        let f = files(&[&policy("<store>system</store>")], Some(plain));
        assert_eq!(order(&f), ["/sys0/monitors.xml"]);
        assert!(!f.user_writable());
        // The first policy met counts: the system files before the user's.
        let f = files(&[&user_first, &system_first], Some(&system_first));
        assert_eq!(
            order(&f),
            [
                "/home/monitors.xml",
                "/sys0/monitors.xml",
                "/sys1/monitors.xml"
            ]
        );
        let f = files(&[plain], Some(&system_first));
        assert_eq!(order(&f), ["/sys0/monitors.xml", "/home/monitors.xml"]);
        // Unknown and repeated stores are disregarded; a policy without a
        // stores list changes nothing, and still is the one that counts.
        let f = files(
            &[&policy(
                "<store>admin</store><store>system</store><store>system</store>",
            )],
            None,
        );
        assert_eq!(f.stores, Some(vec![Store::System]));
        let no_list = "<monitors version=\"2\"><policy><dbus>no</dbus></policy></monitors>";
        let f = files(&[no_list, &system_first], Some(plain));
        assert_eq!(f.stores, None);
        assert_eq!(
            order(&f),
            [
                "/home/monitors.xml",
                "/sys0/monitors.xml",
                "/sys1/monitors.xml"
            ]
        );
    }

    fn monitor_with(spec: &str, inner: &str) -> String {
        format!(
            "<monitor>{spec}<mode><width>800</width><height>600</height><rate>60</rate></mode>{inner}</monitor>"
        )
    }

    #[test]
    fn replaced_configurations_carry_their_monitor_settings() {
        const SPEC_B: &str = "<monitorspec><connector>DP-2</connector><vendor>DEL</vendor>\
            <product>DELL U2415</product><serial>7MT0167G1V0L</serial></monitorspec>";
        let first = format!(
            "<configuration><logicalmonitor><x>0</x><y>0</y><presentation>yes</presentation>{}\
             </logicalmonitor><logicalmonitor><x>800</x><y>0</y>{}</logicalmonitor></configuration>",
            monitor_with(SPEC_A, "<maxbpc>8</maxbpc><underscanning>yes</underscanning><rgbrange>full</rgbrange>"),
            monitor_with(SPEC_B, "<colormode>bt2100</colormode>")
        );
        let second = format!(
            "<configuration><logicalmonitor><x>0</x><y>0</y>{}</logicalmonitor>\
             <logicalmonitor><x>800</x><y>0</y>{}</logicalmonitor></configuration>",
            monitor_with(SPEC_A, "<maxbpc> 10 </maxbpc><rgbrange>wide</rgbrange>"),
            monitor_with(SPEC_B, "")
        );
        let source = format!("<monitors version=\"2\">{first}{second}</monitors>");
        let document = parse_document(&source).unwrap();
        let spec_b: MonitorSpec = (
            "DP-2".into(),
            "DEL".into(),
            "DELL U2415".into(),
            "7MT0167G1V0L".into(),
        );
        let mut key = vec![spec_a(), spec_b.clone()];
        key.sort();
        let replaced = replaced_configurations(&document, &key);
        assert_eq!(replaced.len(), 2);
        // The last configuration with each element gives it; a value that
        // doesn't parse is dropped, not taken from an earlier one.
        assert_eq!(
            Carried::of(&spec_a(), &replaced),
            Carried {
                underscanning: Some(true),
                rgbrange: None,
                colormode: None,
                maxbpc: Some(10),
                presentation: Some(true),
            }
        );
        // Matched by the whole identity: the same panel on DP-2 gets its own.
        assert_eq!(
            Carried::of(&spec_b, &replaced),
            Carried {
                colormode: Some("bt2100"),
                ..Carried::default()
            }
        );
        let other: MonitorSpec = (
            "DP-3".into(),
            "DEL".into(),
            "DELL U2415".into(),
            "7MT0167G1V0L".into(),
        );
        assert_eq!(Carried::of(&other, &replaced), Carried::default());
        for bad in ["-1", "8.5", "eight", "", "+8"] {
            assert_eq!(parse_maxbpc(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn values_resolve_entities_and_cdata() {
        let source = "\u{feff}<?xml version=\"1.0\"?><!-- c --><monitors version=\"2\">\
            <configuration><logicalmonitor><x>0</x><y>0</y><monitor><monitorspec>\
            <connector><![CDATA[DP-1]]></connector><vendor>D&#69;L</vendor>\
            <product>A &amp; B &lt;&gt; &quot;&apos;</product><serial>&#x31;</serial>\
            </monitorspec><mode><width>800</width><height>600</height><rate>60</rate></mode>\
            </monitor></logicalmonitor></configuration></monitors>";
        let document = parse_document(source.strip_prefix('\u{feff}').unwrap()).unwrap();
        let configs = configurations(&document);
        assert_eq!(
            configs[0].key,
            Some(vec![(
                "DP-1".into(),
                "DEL".into(),
                "A & B <> \"'".into(),
                "1".into()
            )])
        );
    }

    #[test]
    fn merging_keeps_other_configurations_as_written() {
        let other = "<configuration><!-- kept --><logicalmonitor><x>0</x><y>0</y>\
            <monitor><monitorspec><connector>DP-9</connector><vendor>X</vendor>\
            <product>Y</product><serial>Z</serial></monitorspec></monitor>\
            </logicalmonitor></configuration>";
        let old = format!(
            "<configuration><logicalmonitor><x>0</x><y>0</y><monitor>{SPEC_A}\
             </monitor></logicalmonitor></configuration>"
        );
        let source = format!("<monitors version=\"2\">\n  {other}\n  {old}\n</monitors>\n");
        let document = parse_document(&source).unwrap();
        let merged = merge(
            &document,
            &[spec_a()],
            "  <configuration>new</configuration>\n",
        );
        assert_eq!(
            merged,
            format!("<monitors version=\"2\">\n  {other}\n  <configuration>new</configuration>\n</monitors>\n")
        );
        let empty = parse_document("<monitors version=\"2\"/>\n").unwrap();
        assert_eq!(
            merge(&empty, &[spec_a()], "  <configuration/>\n"),
            "<monitors version=\"2\">\n  <configuration/>\n</monitors>\n"
        );
    }
}
