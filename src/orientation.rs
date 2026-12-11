//! Automatic rotation of the laptop panel.
//!
//! In GNOME (Mutter, and GNOME Flashback in Regolith's X11 session) the
//! laptop panel turns with the device: the display configuration claims the
//! accelerometer of iio-sensor-proxy (`net.hadess.SensorProxy` on the system
//! bus), follows its `AccelerometerOrientation`, and leaves the panel alone
//! while the rotation lock, `orientation-lock` in
//! `org.gnome.settings-daemon.peripherals.touchscreen`, is on. It also
//! publishes `PanelOrientationManaged`, so that the Displays panel offers no
//! orientation of its own for the panel.
//!
//! This module follows the sensor and the rotation lock and publishes what
//! they say as a [`State`]; [`crate::DisplayManager::watch_changes`] turns
//! the panel accordingly.

use crate::monitor::MonitorTransform;
use log::{debug, info, warn};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use zbus::export::futures_util::StreamExt;
use zbus::fdo::{DBusProxy, NameOwnerChangedStream, PropertiesProxy};
use zbus::names::{BusName, InterfaceName, OwnedUniqueName};
use zbus::CacheProperties;

const SENSOR_PROXY: &str = "net.hadess.SensorProxy";
const SENSOR_PROXY_PATH: &str = "/net/hadess/SensorProxy";
const TOUCHSCREEN_SCHEMA: &str = "org.gnome.settings-daemon.peripherals.touchscreen";
const ORIENTATION_LOCK: &str = "orientation-lock";

/// How long to wait before trying again to reach the system bus.
const SENSOR_RETRY_DELAY: Duration = Duration::from_secs(5);
/// How long to wait before following the rotation lock again when the
/// settings tool exits. The wait doubles, up to [`LOCK_RETRY_MAX_DELAY`],
/// while the tool keeps exiting within [`LOCK_RETRY_RESET`] (for example
/// when the touchscreen schema isn't installed), and starts over once it
/// ran longer.
const LOCK_RETRY_DELAY: Duration = Duration::from_secs(2);
const LOCK_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
const LOCK_RETRY_RESET: Duration = Duration::from_secs(60);
/// When the rotation lock is read a second time after `gsettings monitor`
/// starts, in case it changed before the monitor was listening.
const LOCK_RECHECK_DELAY: Duration = Duration::from_secs(1);

/// The orientation the accelerometer reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    #[default]
    Undefined,
    Normal,
    BottomUp,
    LeftUp,
    RightUp,
}

impl Orientation {
    /// The orientation iio-sensor-proxy names `name`.
    pub fn from_sensor(name: &str) -> Orientation {
        match name {
            "normal" => Orientation::Normal,
            "bottom-up" => Orientation::BottomUp,
            "left-up" => Orientation::LeftUp,
            "right-up" => Orientation::RightUp,
            _ => Orientation::Undefined,
        }
    }

    /// The transform that shows the picture upright in this orientation, as
    /// Mutter maps it (`meta_monitor_transform_from_orientation`); none for
    /// an undefined orientation.
    pub fn transform(self) -> Option<MonitorTransform> {
        match self {
            Orientation::Normal => Some(MonitorTransform::Normal),
            Orientation::LeftUp => Some(MonitorTransform::Left),
            Orientation::BottomUp => Some(MonitorTransform::Down),
            Orientation::RightUp => Some(MonitorTransform::Right),
            Orientation::Undefined => None,
        }
    }
}

/// What the accelerometer and the rotation lock say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    /// The sensor service is on the bus and has an accelerometer.
    pub has_accelerometer: bool,
    /// The orientation the sensor service reports.
    pub orientation: Orientation,
    /// The rotation lock is on.
    pub locked: bool,
}

impl State {
    /// The transform the laptop panel should be turned to now, if any: the
    /// sensor's orientation, while there is an accelerometer, the rotation
    /// lock is off and the orientation is defined.
    pub fn panel_transform(&self) -> Option<MonitorTransform> {
        if !self.has_accelerometer || self.locked {
            return None;
        }
        self.orientation.transform()
    }
}

/// Start following the accelerometer and the rotation lock, for the
/// lifetime of the daemon. Call it from within the Tokio runtime.
pub fn spawn() -> watch::Receiver<State> {
    let (sender, receiver) = watch::channel(State::default());
    let sender = Arc::new(sender);
    tokio::spawn(follow_sensor_forever(Arc::clone(&sender)));
    tokio::spawn(follow_lock_forever(sender));
    receiver
}

/// The accelerometer as the sensor service reports it, or `None` while the
/// service is not on the bus.
fn set_sensor(state: &watch::Sender<State>, sensor: Option<(bool, Orientation)>) {
    let (has_accelerometer, orientation) = sensor.unwrap_or((false, Orientation::Undefined));
    state.send_if_modified(|state| {
        let changed =
            state.has_accelerometer != has_accelerometer || state.orientation != orientation;
        state.has_accelerometer = has_accelerometer;
        state.orientation = orientation;
        changed
    });
    debug!("Accelerometer: {has_accelerometer}, orientation {orientation:?}");
}

fn set_locked(state: &watch::Sender<State>, locked: bool) {
    let changed = state.send_if_modified(|state| {
        let changed = state.locked != locked;
        state.locked = locked;
        changed
    });
    if changed {
        info!("Rotation lock {}", if locked { "on" } else { "off" });
    }
}

/// Follow the sensor service on the system bus, reconnecting when the
/// connection fails or there is no system bus yet.
async fn follow_sensor_forever(state: Arc<watch::Sender<State>>) {
    loop {
        let result = async {
            let connection = zbus::Connection::system().await?;
            follow_sensor(&connection, &state).await
        }
        .await;
        if let Err(e) = result {
            debug!("Cannot follow the accelerometer: {e}");
        }
        set_sensor(&state, None);
        tokio::time::sleep(SENSOR_RETRY_DELAY).await;
    }
}

/// Follow the sensor service through every time it comes and goes. Returns
/// when the bus connection fails.
async fn follow_sensor(
    connection: &zbus::Connection,
    state: &watch::Sender<State>,
) -> zbus::Result<()> {
    // Subscribe before looking for the service so no arrival is missed.
    let dbus = DBusProxy::builder(connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let mut owner_changes = dbus.receive_name_owner_changed().await?;
    let mut owner = dbus
        .get_name_owner(BusName::try_from(SENSOR_PROXY)?)
        .await
        .ok();
    loop {
        match owner.take() {
            Some(unique_name) => {
                owner =
                    follow_sensor_owner(connection, unique_name, &mut owner_changes, state).await?;
            }
            None => {
                set_sensor(state, None);
                owner = Some(match next_owner(&mut owner_changes).await {
                    Some(Some(unique_name)) => unique_name,
                    Some(None) => continue,
                    None => return Ok(()),
                });
            }
        }
    }
}

/// The next change of the sensor service's owner: `Some(Some(name))` when
/// `name` takes it over, `Some(None)` when it leaves the bus, `None` when the
/// connection is gone.
async fn next_owner(
    owner_changes: &mut NameOwnerChangedStream<'_>,
) -> Option<Option<OwnedUniqueName>> {
    loop {
        let signal = owner_changes.next().await?;
        let Ok(args) = signal.args() else { continue };
        if args.name().as_str() != SENSOR_PROXY {
            continue;
        }
        return Some(
            args.new_owner()
                .as_ref()
                .map(|name| OwnedUniqueName::from(name.to_owned())),
        );
    }
}

/// Claim the accelerometer of the sensor service owned by `unique_name` and
/// follow it until the service leaves the bus or changes hands. Returns the
/// new owner, if any.
async fn follow_sensor_owner(
    connection: &zbus::Connection,
    unique_name: OwnedUniqueName,
    owner_changes: &mut NameOwnerChangedStream<'_>,
    state: &watch::Sender<State>,
) -> zbus::Result<Option<OwnedUniqueName>> {
    info!("The sensor service is on the bus; claiming the accelerometer");
    let properties = PropertiesProxy::builder(connection)
        .destination(unique_name.clone())?
        .path(SENSOR_PROXY_PATH)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    // Subscribe first, then claim: iio-sensor-proxy keeps the orientation
    // up to date only for the clients that claimed the accelerometer.
    let mut property_changes = properties.receive_properties_changed().await?;
    if let Err(e) = connection
        .call_method(
            Some(unique_name.as_str()),
            SENSOR_PROXY_PATH,
            Some(SENSOR_PROXY),
            "ClaimAccelerometer",
            &(),
        )
        .await
    {
        warn!("Cannot claim the accelerometer: {e}");
    }
    let mut has_accelerometer = read_property(&properties, "HasAccelerometer")
        .await
        .and_then(|value| bool::try_from(value).ok())
        .unwrap_or(false);
    let mut orientation = read_orientation(&properties).await;
    set_sensor(state, Some((has_accelerometer, orientation)));

    loop {
        tokio::select! {
            change = property_changes.next() => {
                let Some(signal) = change else { return Ok(None) };
                let Ok(args) = signal.args() else { continue };
                if args.interface_name().as_str() != SENSOR_PROXY {
                    continue;
                }
                let changed = args.changed_properties();
                let invalidated = args.invalidated_properties();
                if let Some(value) = changed.get("HasAccelerometer") {
                    if let Ok(value) = bool::try_from(value.clone()) {
                        has_accelerometer = value;
                    }
                } else if invalidated.contains(&"HasAccelerometer") {
                    has_accelerometer = read_property(&properties, "HasAccelerometer")
                        .await
                        .and_then(|value| bool::try_from(value).ok())
                        .unwrap_or(false);
                }
                if let Some(value) = changed.get("AccelerometerOrientation") {
                    if let Ok(value) = <&str>::try_from(value) {
                        orientation = Orientation::from_sensor(value);
                    }
                } else if invalidated.contains(&"AccelerometerOrientation") {
                    orientation = read_orientation(&properties).await;
                }
                set_sensor(state, Some((has_accelerometer, orientation)));
            }
            owner = next_owner(owner_changes) => match owner {
                Some(Some(new_owner)) if new_owner == unique_name => {}
                Some(new_owner) => {
                    info!("The sensor service left the bus");
                    set_sensor(state, None);
                    return Ok(new_owner);
                }
                None => return Ok(None),
            },
        }
    }
}

async fn read_property(
    properties: &PropertiesProxy<'_>,
    name: &str,
) -> Option<zvariant::OwnedValue> {
    let interface = InterfaceName::try_from(SENSOR_PROXY).ok()?;
    match properties.get(interface, name).await {
        Ok(value) => Some(value),
        Err(e) => {
            debug!("Cannot read {name} from the sensor service: {e}");
            None
        }
    }
}

async fn read_orientation(properties: &PropertiesProxy<'_>) -> Orientation {
    read_property(properties, "AccelerometerOrientation")
        .await
        .and_then(|value| String::try_from(value).ok())
        .map_or(Orientation::Undefined, |name| {
            Orientation::from_sensor(&name)
        })
}

/// Follow the rotation lock for the lifetime of the daemon.
async fn follow_lock_forever(state: Arc<watch::Sender<State>>) {
    let mut delay = LOCK_RETRY_DELAY;
    loop {
        let started = tokio::time::Instant::now();
        if let Err(e) = follow_lock(&state).await {
            debug!("Cannot follow the rotation lock: {e}");
        }
        if started.elapsed() >= LOCK_RETRY_RESET {
            delay = LOCK_RETRY_DELAY;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(LOCK_RETRY_MAX_DELAY);
    }
}

/// Follow the rotation lock in the user's settings with the `gsettings`
/// tool, which reads them through the session's GSettings backend (dconf).
/// Returns when the tool exits.
async fn follow_lock(state: &watch::Sender<State>) -> std::io::Result<()> {
    let mut monitor = Command::new("gsettings")
        .args(["monitor", TOUCHSCREEN_SCHEMA, ORIENTATION_LOCK])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let Some(stdout) = monitor.stdout.take() else {
        return Ok(());
    };
    let mut lines = BufReader::new(stdout).lines();
    // Read the lock once the monitor runs, and once more a moment later,
    // so that a change made while the monitor was starting isn't missed.
    set_locked(state, read_lock().await?);
    let recheck = tokio::time::sleep(LOCK_RECHECK_DELAY);
    tokio::pin!(recheck);
    let mut rechecked = false;
    loop {
        tokio::select! {
            line = lines.next_line() => match line? {
                Some(line) => {
                    if let Some(locked) = parse_lock(&line) {
                        set_locked(state, locked);
                    }
                }
                None => return Ok(()),
            },
            _ = &mut recheck, if !rechecked => {
                rechecked = true;
                set_locked(state, read_lock().await?);
            }
        }
    }
}

/// Whether the rotation lock is on now, read afresh from the settings, or
/// `fallback` if they can't be read. The followed [`State::locked`] can lag:
/// a sensor report that arrives right after the lock was turned on may come
/// before the settings tool tells of the lock, so read it again before
/// turning the panel.
pub async fn lock_is_on(fallback: bool) -> bool {
    read_lock().await.unwrap_or(fallback)
}

/// The rotation lock, as `gsettings get` reads it.
async fn read_lock() -> std::io::Result<bool> {
    let output = Command::new("gsettings")
        .args(["get", TOUCHSCREEN_SCHEMA, ORIENTATION_LOCK])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    let text = String::from_utf8_lossy(&output.stdout);
    match (output.status.success(), parse_lock(&text)) {
        (true, Some(locked)) => Ok(locked),
        _ => Err(std::io::Error::other(format!(
            "cannot read {TOUCHSCREEN_SCHEMA} {ORIENTATION_LOCK}"
        ))),
    }
}

/// The value in a line of `gsettings get` ("true") or `gsettings monitor`
/// ("orientation-lock: true") output.
fn parse_lock(line: &str) -> Option<bool> {
    let value = line.trim();
    let value = match value.split_once(':') {
        Some((key, value)) if key.trim() == ORIENTATION_LOCK => value.trim(),
        Some(_) => return None,
        None => value,
    };
    match value {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientations_map_to_mutter_transforms() {
        let cases = [
            ("normal", Some(MonitorTransform::Normal)),
            ("left-up", Some(MonitorTransform::Left)),
            ("bottom-up", Some(MonitorTransform::Down)),
            ("right-up", Some(MonitorTransform::Right)),
            ("undefined", None),
            ("sideways", None),
        ];
        for (name, transform) in cases {
            assert_eq!(
                Orientation::from_sensor(name).transform(),
                transform,
                "{name}"
            );
        }
        // As sway's IPC names them.
        assert_eq!(MonitorTransform::Left.to_sway(), "270");
        assert_eq!(MonitorTransform::Right.to_sway(), "90");
    }

    #[test]
    fn the_panel_turns_only_with_an_accelerometer_and_no_lock() {
        let state = State {
            has_accelerometer: true,
            orientation: Orientation::LeftUp,
            locked: false,
        };
        assert_eq!(state.panel_transform(), Some(MonitorTransform::Left));
        let locked = State {
            locked: true,
            ..state
        };
        assert_eq!(locked.panel_transform(), None);
        let no_accelerometer = State {
            has_accelerometer: false,
            ..state
        };
        assert_eq!(no_accelerometer.panel_transform(), None);
        let undefined = State {
            orientation: Orientation::Undefined,
            ..state
        };
        assert_eq!(undefined.panel_transform(), None);
    }

    #[test]
    fn lock_lines() {
        assert_eq!(parse_lock("true\n"), Some(true));
        assert_eq!(parse_lock("false"), Some(false));
        assert_eq!(parse_lock("orientation-lock: true"), Some(true));
        assert_eq!(parse_lock("orientation-lock: false\n"), Some(false));
        assert_eq!(parse_lock("other-key: true"), None);
        assert_eq!(parse_lock("No such schema"), None);
    }
}
